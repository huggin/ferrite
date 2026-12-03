//! Round-robin scheduler with a single run queue (UP for now), tickless
//! preemption via the TSC-deadline timer.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::arch::{cpu, gdt};
use crate::sync::SpinLock;
use super::{State, Task};

pub const SLICE_NS: u64 = 4_000_000;

struct RunQueue { q: VecDeque<Arc<Task>> }
static RQ: SpinLock<RunQueue> = SpinLock::new(RunQueue { q: VecDeque::new() });
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);
static MIN_VRUNTIME: AtomicU64 = AtomicU64::new(0);
static mut IDLE: *const Task = core::ptr::null();
static mut PREV_DROP: *const Task = core::ptr::null();
/// Task currently owning live CPU FPU/SSE/AVX registers (`TIF_NEED_FPU_LOAD`).
static mut FPU_OWNER: *const Task = core::ptr::null();
/// Task currently owning live user FS_BASE and GS_BASE registers.
static mut BASE_OWNER: *const Task = core::ptr::null();

#[inline(always)] pub fn is_fpu_owner(t: &Task) -> bool { unsafe { core::ptr::eq(FPU_OWNER, t as *const Task) } }
#[inline(always)] pub fn is_base_owner(t: &Task) -> bool { unsafe { core::ptr::eq(BASE_OWNER, t as *const Task) } }
#[inline(always)] pub fn set_base_owner_noirq(t: &Task) { unsafe { BASE_OWNER = t as *const Task; } }

/// Disassociate a dying task from live CPU FPU/FS/GS ownership before drop.
pub fn release_cpu_state(t: &Task) {
    let irq = cpu::irq_save();
    let p = t as *const Task;
    unsafe {
        if core::ptr::eq(FPU_OWNER, p) { FPU_OWNER = core::ptr::null(); }
        if core::ptr::eq(BASE_OWNER, p) { BASE_OWNER = core::ptr::null(); }
    }
    cpu::irq_restore(irq);
}

/// Deferred FPU restore on return to user mode (IRQs must be disabled).
pub fn load_fpu_noirq(t: &Task) {
    let tp = t as *const Task;
    unsafe {
        let owner = FPU_OWNER;
        if !core::ptr::eq(owner, tp) {
            if !owner.is_null() {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            }
            core::arch::asm!("xrstor64 [{}]", in(reg) t.fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            FPU_OWNER = tp;
        }
    }
    t.clear_need_fpu();
}

#[cold]
#[inline(never)]
unsafe fn evict_and_claim_fpu(t: &Task, src: *const super::FpuArea) {
    let irq = cpu::irq_save();
    let tp = t as *const Task;
    unsafe {
        let owner = FPU_OWNER;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        FPU_OWNER = tp;
    }
    if t.need_fpu_load() { t.clear_need_fpu(); }
    cpu::irq_restore(irq);
}

/// Load `src` into live FPU registers and make `t` the FPU owner (saving the
/// previous owner first if another task owned the FPU).
#[inline(always)]
pub fn claim_fpu_from(t: &Task, src: *const super::FpuArea) {
    let tp = t as *const Task;
    unsafe {
        let owner = FPU_OWNER;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            evict_and_claim_fpu(t, src);
            return;
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        FPU_OWNER = tp;
        if t.need_fpu_load() { t.clear_need_fpu(); }
    }
}

/// Switch user FS_BASE/GS_BASE to `next` (IRQs disabled, `next != IDLE`).
/// Skips all work on `A -> IDLE -> A`, and skips `swapgs; wrgsbase; swapgs`
/// whenever `next.gs_base == live_gs` (true for ~99.99% of Linux tasks).
#[inline]
fn switch_bases_noirq(next: &Task) {
    let np = next as *const Task;
    unsafe {
        let owner = BASE_OWNER;
        if core::ptr::eq(owner, np) { return }
        let (next_fs, next_gs) = (next.fs_base.load(Ordering::Relaxed), next.gs_base.load(Ordering::Relaxed));
        if !owner.is_null() {
            let (live_fs, live_gs): (u64, u64);
            core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) live_fs, g = out(reg) live_gs, options(nostack, nomem));
            (*owner).fs_base.store(live_fs, Ordering::Relaxed);
            (*owner).gs_base.store(live_gs, Ordering::Relaxed);
            if next_fs != live_fs {
                core::arch::asm!("wrfsbase {f}", f = in(reg) next_fs, options(nostack, nomem));
            }
            if next_gs != live_gs {
                core::arch::asm!("swapgs", "wrgsbase {g}", "swapgs", g = in(reg) next_gs, options(nostack, nomem));
            }
        } else {
            core::arch::asm!("wrfsbase {f}", "swapgs", "wrgsbase {g}", "swapgs", f = in(reg) next_fs, g = in(reg) next_gs, options(nostack, nomem));
        }
        BASE_OWNER = np;
    }
}

#[inline] pub fn set_need_resched() { NEED_RESCHED.store(true, Ordering::Relaxed); }
#[inline] pub fn need_resched() -> bool { NEED_RESCHED.load(Ordering::Relaxed) }
#[inline] pub fn min_vruntime() -> u64 { MIN_VRUNTIME.load(Ordering::Relaxed) }

global_asm!(r#"
.text
.global switch_stack
switch_stack:
    push %rbp
    push %rbx
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rsp, (%rdi)
    mov %rsi, %rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbx
    pop %rbp
    ret
.global task_entry
task_entry:
    call finish_task_entry
    cli
    jmp trap_return
"#, options(att_syntax));
unsafe extern "C" { fn switch_stack(save: *mut u64, next: u64); pub fn task_entry(); }

pub fn init_idle(idle: Arc<Task>) {
    unsafe {
        let p = Arc::into_raw(idle);
        IDLE = p;
        Arc::increment_strong_count(p);
        gdt::percpu().current = p as u64;
    }
}

/// Make a sleeping or new task runnable, triggering wakeup preemption when
/// a sleeping task wakes with less virtual runtime than the running task
/// (matches Linux `sched_child_runs_first = 0`: newly forked `State::New`
/// tasks start at the parent's vruntime and do not preempt immediately).
pub fn wake(t: &Arc<Task>) {
    let _s = crate::prof::span(crate::prof::P::Wake);
    let mut rq = RQ.lock();
    let s = t.state();
    if s == State::Sleeping || s == State::New {
        let cur = super::current();
        if core::ptr::eq(&**t, cur) {
            // Waking the currently running task (e.g. timer/IRQ fired inside
            // wait_until's Sleeping -> cond() window): mark Running so
            // schedule() won't sleep, and never enqueue a running task on RQ.
            t.set_state(State::Running);
            return;
        }
        let cur_is_idle = core::ptr::eq(cur, unsafe { IDLE });
        let now = crate::time::now();
        let cur_vr = if cur_is_idle {
            MIN_VRUNTIME.load(Ordering::Relaxed)
        } else {
            cur.vruntime.load(Ordering::Relaxed)
                .saturating_add(now.saturating_sub(cur.last_sched_in.load(Ordering::Relaxed)))
        };
        let vr = if s == State::New {
            cur_vr
        } else {
            let floor = MIN_VRUNTIME.load(Ordering::Relaxed).saturating_sub(SLICE_NS);
            t.vruntime.load(Ordering::Relaxed).max(floor)
        };
        t.vruntime.store(vr, Ordering::Relaxed);
        t.set_state(State::Runnable);
        rq.q.push_back(t.clone());
        if cur_is_idle || (s == State::Sleeping && vr < cur_vr) {
            set_need_resched();
        } else if rq.q.len() == 1 {
            crate::time::set_slice_end(now + SLICE_NS);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn finish_switch() {
    unsafe {
        let p = PREV_DROP;
        PREV_DROP = core::ptr::null();
        if !p.is_null() { drop(Arc::from_raw(p)); }
    }
}

#[unsafe(no_mangle)]
extern "C" fn finish_task_entry() {
    finish_switch();
    let cur = super::current();
    if cur.need_fpu_load() {
        load_fpu_noirq(cur);
    }
}

pub fn schedule() {
    let t_in = crate::prof::tsc();
    let irq = cpu::irq_save();
    NEED_RESCHED.store(false, Ordering::Relaxed);
    let now_ns = crate::time::now();
    let mut rq = RQ.lock();
    let prev_ptr = gdt::percpu().current as *const Task;
    let prev = unsafe { &*prev_ptr };
    let idle = unsafe { IDLE };
    if !core::ptr::eq(prev_ptr, idle) {
        let last = prev.last_sched_in.load(Ordering::Relaxed);
        let dt = now_ns.saturating_sub(last);
        prev.utime_ns.fetch_add(dt, Ordering::Relaxed);
        prev.vruntime.fetch_add(dt, Ordering::Relaxed);
        prev.last_sched_in.store(now_ns, Ordering::Relaxed);
    }
    if prev.state() == State::Running && !core::ptr::eq(prev_ptr, idle) {
        prev.set_state(State::Runnable);
        unsafe { Arc::increment_strong_count(prev_ptr); rq.q.push_back(Arc::from_raw(prev_ptr)); }
    }
    // Pick runnable task with smallest vruntime (O(1) for the 1-2 task common case).
    let next: Arc<Task> = if rq.q.len() <= 1 {
        match rq.q.pop_front() {
            Some(n) => n,
            None => unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) },
        }
    } else {
        let mut best_idx = 0;
        let mut best_vr = rq.q[0].vruntime.load(Ordering::Relaxed);
        for i in 1..rq.q.len() {
            let vr = rq.q[i].vruntime.load(Ordering::Relaxed);
            if vr < best_vr { best_vr = vr; best_idx = i; }
        }
        rq.q.remove(best_idx).unwrap()
    };
    let more = !rq.q.is_empty();
    if !core::ptr::eq(Arc::as_ptr(&next), idle) {
        let mut mv = next.vruntime.load(Ordering::Relaxed);
        for t in rq.q.iter() { mv = mv.min(t.vruntime.load(Ordering::Relaxed)); }
        let old_mv = MIN_VRUNTIME.load(Ordering::Relaxed);
        if mv > old_mv { MIN_VRUNTIME.store(mv, Ordering::Relaxed); }
    }
    drop(rq);
    if !core::ptr::eq(Arc::as_ptr(&next), idle) { next.set_state(State::Running); }
    crate::time::set_slice_end(if more { now_ns + SLICE_NS } else { u64::MAX });
    if core::ptr::eq(Arc::as_ptr(&next), prev_ptr) {
        drop(next); // the queue's reference; CURRENT keeps its own
        cpu::irq_restore(irq);
        return;
    }
    let next_ptr = Arc::into_raw(next);
    let n = unsafe { &*next_ptr };
    if !core::ptr::eq(next_ptr, idle) {
        n.last_sched_in.store(now_ns, Ordering::Relaxed);
    }
    // address space
    let nmm = n.mm_pml4();
    if nmm != prev.mm_pml4() { unsafe { cpu::write_cr3(nmm | crate::mm::paging::CR3_NOFLUSH) } }
    if !core::ptr::eq(next_ptr, idle) {
        switch_bases_noirq(n);
        if !unsafe { core::ptr::eq(FPU_OWNER, next_ptr) } {
            n.set_need_fpu();
        }
    }
    gdt::set_kernel_stack(n.kstack_top());
    gdt::percpu().current = next_ptr as u64;
    unsafe {
        PREV_DROP = prev_ptr;
        let t = crate::prof::tsc();
        crate::prof::add(crate::prof::P::SchedPre, t - t_in);
        crate::prof::SWITCH_AT.store(t, Ordering::Relaxed);
        switch_stack(prev.ctx_rsp.get(), *n.ctx_rsp.get());
    }
    finish_switch();
    cpu::irq_restore(irq);
    if crate::prof::ON { crate::prof::add(crate::prof::P::SchedPost, crate::prof::tsc() - crate::prof::SWITCH_AT.load(Ordering::Relaxed)); }
}

/// Idle loop for the boot context.
pub fn idle_loop() -> ! {
    loop {
        if crate::inet::pending() { cpu::irq_enable(); crate::inet::softirq(); }
        cpu::irq_disable();
        if crate::inet::pending() { cpu::irq_enable(); continue }
        if RQ.lock().q.is_empty() {
            unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
        } else {
            cpu::irq_enable();
            schedule();
        }
    }
}

pub fn nr_running() -> usize { RQ.lock().q.len() }
