//! SMP scheduler on a global run queue with per-CPU idle/FPU/base/resched state,
//! `on_cpu` handoff closing the stale-stack and wake-during-sleep races, and
//! tickless per-CPU preemption slices.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::arch::{cpu, gdt, smp};
use crate::sync::SpinLock;
use super::{State, Task, ON_CPU_OFF, ON_CPU_ON, ON_CPU_WAKE_PENDING};

pub const SLICE_NS: u64 = 4_000_000;
/// Linux CFS-style wakeup preemption granularity: avoid bouncing a streaming
/// sender off the CPU on every single write; ping-pong workloads still switch
/// immediately when the waker blocks.
pub const WAKEUP_GRAN_NS: u64 = 1_000_000;

struct RunQueue { q: VecDeque<Arc<Task>> }
static RQ: SpinLock<RunQueue> = SpinLock::new(RunQueue { q: VecDeque::new() });
static MIN_VRUNTIME: AtomicU64 = AtomicU64::new(0);
/// Bitmask of CPUs currently halted (or about to halt) in `idle_loop()`.
static IDLE_CPUS: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn is_fpu_owner(t: &Task) -> bool {
    core::ptr::eq(gdt::percpu().fpu_owner as *const Task, t as *const Task)
}
#[inline(always)]
pub fn is_base_owner(t: &Task) -> bool {
    core::ptr::eq(gdt::percpu().base_owner as *const Task, t as *const Task)
}
#[inline(always)]
pub fn set_base_owner_noirq(t: &Task) {
    gdt::percpu().base_owner = t as *const Task as u64;
}

/// Disassociate a dying task from live CPU FPU/FS/GS ownership before drop.
pub fn release_cpu_state(t: &Task) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let p = t as *const Task as u64;
    if pc.fpu_owner == p { pc.fpu_owner = 0; }
    if pc.base_owner == p { pc.base_owner = 0; }
    cpu::irq_restore(irq);
}

/// Deferred FPU restore on return to user mode (IRQs must be disabled).
pub fn load_fpu_noirq(t: &Task) {
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) {
            if !owner.is_null() {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            }
            core::arch::asm!("xrstor64 [{}]", in(reg) t.fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
            pc.fpu_owner = tp as u64;
        }
    }
    t.clear_need_fpu();
}

#[cold]
#[inline(never)]
unsafe fn evict_and_claim_fpu(t: &Task, src: *const super::FpuArea) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            core::arch::asm!("xsaveopt64 [{}]", in(reg) (*owner).fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        pc.fpu_owner = tp as u64;
    }
    if t.need_fpu_load() { t.clear_need_fpu(); }
    cpu::irq_restore(irq);
}

/// Load `src` into live FPU registers and make `t` the FPU owner (saving the
/// previous owner first if another task owned the FPU).
#[inline(always)]
pub fn claim_fpu_from(t: &Task, src: *const super::FpuArea) {
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    let tp = t as *const Task;
    unsafe {
        let owner = pc.fpu_owner as *const Task;
        if !core::ptr::eq(owner, tp) && !owner.is_null() {
            cpu::irq_restore(irq);
            evict_and_claim_fpu(t, src);
            return;
        }
        core::arch::asm!("xrstor64 [{}]", in(reg) src, in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
        pc.fpu_owner = tp as u64;
        if t.need_fpu_load() { t.clear_need_fpu(); }
    }
    cpu::irq_restore(irq);
}

/// Switch user FS_BASE/GS_BASE to `next` (IRQs disabled, `next != idle`).
/// Skips all work on `A -> IDLE -> A` (UP), and skips `swapgs; wrgsbase; swapgs`
/// whenever `next.gs_base == live_gs` (true for ~99.99% of Linux tasks).
#[inline]
fn switch_bases_noirq(next: &Task) {
    let pc = gdt::percpu();
    let np = next as *const Task;
    unsafe {
        let owner = pc.base_owner as *const Task;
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
        pc.base_owner = np as u64;
    }
}

#[inline(always)] pub fn set_need_resched() { gdt::percpu().need_resched.store(true, Ordering::Relaxed); }
#[inline(always)] pub fn need_resched() -> bool { gdt::need_resched() }
#[inline(always)] pub fn min_vruntime() -> u64 { MIN_VRUNTIME.load(Ordering::Relaxed) }

/// Wake an idle remote CPU that matches `affinity` (returns true if one was kicked).
#[inline]
fn kick_idle_cpu(affinity: u64, my_cpu: u32) -> bool {
    if smp::online_cpus() <= 1 { return false }
    let mask = IDLE_CPUS.load(Ordering::Acquire) & affinity & !(1u64 << my_cpu);
    if mask != 0 {
        let target = mask.trailing_zeros() as usize;
        IDLE_CPUS.fetch_and(!(1u64 << target), Ordering::AcqRel);
        crate::irq::send_ipi(smp::apic_id_of(target), crate::irq::RESCHED_VEC);
        return true;
    }
    false
}

/// If `t` is currently running on another CPU, interrupt it with `KICK_VEC` so
/// it notices pending signals immediately instead of spinning until its slice ends.
#[inline]
pub fn kick_task_signal(t: &Task) {
    if smp::online_cpus() <= 1 { return }
    let cpu = t.running_cpu.load(Ordering::Acquire);
    if cpu >= 0 && cpu as u32 != gdt::cpu_id() {
        crate::irq::send_ipi(smp::apic_id_of(cpu as usize), crate::irq::KICK_VEC);
    }
}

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
    mov %rsp, %rdi
    call finish_task_entry
    cli
    jmp trap_return
"#, options(att_syntax));
unsafe extern "C" { fn switch_stack(save: *mut u64, next: u64); pub fn task_entry(); }

pub fn init_idle(idle: Arc<Task>) {
    unsafe {
        let pc = gdt::percpu();
        let p = Arc::into_raw(idle);
        pc.idle = p as u64;
        Arc::increment_strong_count(p);
        pc.current = p as u64;
    }
}

/// Create per-CPU idle tasks for all APs and release them into `idle_loop()`.
pub fn start_aps(
    idle_proc: Arc<super::process::Process>,
    idle_fs: Arc<SpinLock<super::FsCtx>>,
    kmm: Arc<crate::mm::vm::Mm>,
) {
    let n = smp::online_cpus() as usize;
    if n <= 1 { return }
    let empty_fdt = Arc::new(crate::sync::RawSpinLock::new(crate::fs::FdTable::new()));
    for cpu_id in 1..n {
        let ap_idle = Task::new(0, idle_proc.clone(), kmm.clone(), empty_fdt.clone(), idle_fs.clone());
        ap_idle.set_state(State::Running);
        let p = Arc::into_raw(ap_idle);
        unsafe {
            Arc::increment_strong_count(p);
            let pc = &mut *smp::percpu_of(cpu_id);
            pc.idle = p as u64;
            pc.current = p as u64;
        }
    }
    smp::release_aps();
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
        // Close the wake-during-sleep and wake-during-switch races: if `t` is
        // still executing on a CPU (in wait_until before schedule(), or mid-switch
        // before finish_switch), mark WAKE_PENDING instead of pushing to RQ.
        loop {
            let oc = t.on_cpu.load(Ordering::Acquire);
            if oc == ON_CPU_OFF { break }
            if oc == ON_CPU_WAKE_PENDING { return }
            if t.on_cpu.compare_exchange(ON_CPU_ON, ON_CPU_WAKE_PENDING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                t.set_state(State::Running);
                return;
            }
        }
        let pc = gdt::percpu();
        let cur = super::current();
        let cur_is_idle = core::ptr::eq(cur, pc.idle as *const Task);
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
        let aff = t.cpu_affinity.load(Ordering::Relaxed);
        rq.q.push_back(t.clone());
        let qlen = rq.q.len();
        let my_cpu = pc.cpu_id as u32;
        if !kick_idle_cpu(aff, my_cpu) {
            if (aff & (1u64 << my_cpu)) != 0 {
                if cur_is_idle || (s == State::Sleeping && vr.saturating_add(WAKEUP_GRAN_NS) < cur_vr) {
                    set_need_resched();
                } else if qlen == 1 {
                    crate::time::set_slice_end(now + SLICE_NS);
                }
            } else {
                let allowed = aff & smp::online_mask();
                if allowed != 0 {
                    let target = allowed.trailing_zeros() as usize;
                    crate::irq::send_ipi(smp::apic_id_of(target), crate::irq::RESCHED_VEC);
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn finish_switch() {
    let pc = gdt::percpu();
    let p = pc.prev_drop as *const Task;
    pc.prev_drop = 0;
    if p.is_null() { return }
    let prev = unsafe { Arc::from_raw(p) };
    if core::ptr::eq(p, pc.idle as *const Task) {
        drop(prev);
        return;
    }
    prev.running_cpu.store(-1, Ordering::Relaxed);
    let old = prev.on_cpu.swap(ON_CPU_OFF, Ordering::AcqRel);
    if old == ON_CPU_WAKE_PENDING {
        // A waker saw prev.on_cpu == ON after schedule() dropped RQ.lock().
        // Re-enqueue prev now that its stack/FPU/bases are safely saved.
        let mut rq = RQ.lock();
        if prev.state() == State::Running {
            let floor = MIN_VRUNTIME.load(Ordering::Relaxed).saturating_sub(SLICE_NS);
            let vr = prev.vruntime.load(Ordering::Relaxed).max(floor);
            prev.vruntime.store(vr, Ordering::Relaxed);
            prev.set_state(State::Runnable);
            let aff = prev.cpu_affinity.load(Ordering::Relaxed);
            rq.q.push_back(prev);
            let my_cpu = pc.cpu_id as u32;
            if !kick_idle_cpu(aff, my_cpu) && (aff & (1u64 << my_cpu)) != 0 {
                set_need_resched();
            }
        }
    }
    // Otherwise `prev` drops here (its Arc is either on RQ or held by a WaitQueue/caller).
}

#[unsafe(no_mangle)]
extern "C" fn finish_task_entry(f: &mut crate::arch::trap::TrapFrame) {
    finish_switch();
    // Handle any signal queued before this new thread's first user return (e.g.
    // de_thread/exit_group SIGKILL) as well as deferred FPU load.
    super::exit_to_user_fast(f, false, false);
}

pub fn schedule() {
    let t_in = crate::prof::tsc();
    let irq = cpu::irq_save();
    let pc = gdt::percpu();
    pc.need_resched.store(false, Ordering::Relaxed);
    let now_ns = crate::time::now();
    let my_cpu = pc.cpu_id as u32;
    let my_bit = 1u64 << my_cpu;
    let prev_ptr = pc.current as *const Task;
    let prev = unsafe { &*prev_ptr };
    let idle = pc.idle as *const Task;
    let prev_is_idle = core::ptr::eq(prev_ptr, idle);

    let mut prev_requeued_aff: u64 = 0;
    let mut rq = RQ.lock();
    if !prev_is_idle {
        let last = prev.last_sched_in.load(Ordering::Relaxed);
        let dt = now_ns.saturating_sub(last);
        prev.utime_ns.fetch_add(dt, Ordering::Relaxed);
        prev.vruntime.fetch_add(dt, Ordering::Relaxed);
        prev.last_sched_in.store(now_ns, Ordering::Relaxed);
        let was_woken = prev.on_cpu.swap(ON_CPU_ON, Ordering::AcqRel) == ON_CPU_WAKE_PENDING;
        let st = prev.state();
        if (was_woken || st == State::Running) && st != State::Dead {
            prev.set_state(State::Runnable);
            prev_requeued_aff = prev.cpu_affinity.load(Ordering::Relaxed);
            unsafe { Arc::increment_strong_count(prev_ptr); rq.q.push_back(Arc::from_raw(prev_ptr)); }
        }
    }

    // Pick runnable task allowed on `my_cpu` with smallest vruntime (O(1) for 1-task common case).
    let next: Arc<Task> = if rq.q.len() == 1 && (rq.q[0].cpu_affinity.load(Ordering::Relaxed) & my_bit) != 0 {
        rq.q.pop_front().unwrap()
    } else if rq.q.is_empty() {
        unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) }
    } else {
        let mut best_idx: Option<usize> = None;
        let mut best_vr = u64::MAX;
        for (i, t) in rq.q.iter().enumerate() {
            if (t.cpu_affinity.load(Ordering::Relaxed) & my_bit) == 0 { continue }
            let vr = t.vruntime.load(Ordering::Relaxed);
            if best_idx.is_none() || vr < best_vr {
                best_vr = vr;
                best_idx = Some(i);
            }
        }
        match best_idx {
            Some(i) => rq.q.remove(i).unwrap(),
            None => unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) },
        }
    };

    let next_is_idle = core::ptr::eq(Arc::as_ptr(&next), idle);
    let more = if rq.q.is_empty() {
        false
    } else if smp::online_cpus() <= 1 {
        true
    } else {
        rq.q.iter().any(|t| (t.cpu_affinity.load(Ordering::Relaxed) & my_bit) != 0)
    };
    if !next_is_idle {
        let mut mv = next.vruntime.load(Ordering::Relaxed);
        for t in rq.q.iter() { mv = mv.min(t.vruntime.load(Ordering::Relaxed)); }
        let old_mv = MIN_VRUNTIME.load(Ordering::Relaxed);
        if mv > old_mv { MIN_VRUNTIME.store(mv, Ordering::Relaxed); }
    }
    drop(rq);

    crate::time::set_slice_end(if more && !next_is_idle { now_ns + SLICE_NS } else { u64::MAX });

    if core::ptr::eq(Arc::as_ptr(&next), prev_ptr) {
        if !next_is_idle { next.set_state(State::Running); }
        drop(next); // the queue's reference; PerCpu::current keeps its own
        cpu::irq_restore(irq);
        return;
    }

    // If `prev` was pushed back to RQ and we switched to a different task (e.g.
    // after sched_setaffinity migrated `prev` away from `my_cpu`), wake an idle
    // CPU (or kick an allowed CPU) so `prev` does not stall in RQ.
    if prev_requeued_aff != 0 && smp::online_cpus() > 1 {
        if !kick_idle_cpu(prev_requeued_aff, my_cpu) && (prev_requeued_aff & my_bit) == 0 {
            let allowed = prev_requeued_aff & smp::online_mask();
            if allowed != 0 {
                let target = allowed.trailing_zeros() as usize;
                crate::irq::send_ipi(smp::apic_id_of(target), crate::irq::RESCHED_VEC);
            }
        }
    }

    // On SMP, flush `prev`'s live FPU and FS/GS bases to RAM BEFORE releasing
    // `prev.on_cpu` in `finish_switch`, so another CPU can safely resume `prev`.
    if smp::online_cpus() > 1 && !prev_is_idle && prev.state() != State::Dead {
        unsafe {
            if core::ptr::eq(pc.fpu_owner as *const Task, prev_ptr) {
                core::arch::asm!("xsaveopt64 [{}]", in(reg) prev.fpu_ptr(), in("eax") super::XCR0 as u32, in("edx") 0u32, options(nostack));
                pc.fpu_owner = 0;
            }
            if core::ptr::eq(pc.base_owner as *const Task, prev_ptr) {
                let (live_fs, live_gs): (u64, u64);
                core::arch::asm!("rdfsbase {f}", "swapgs", "rdgsbase {g}", "swapgs", f = out(reg) live_fs, g = out(reg) live_gs, options(nostack, nomem));
                prev.fs_base.store(live_fs, Ordering::Relaxed);
                prev.gs_base.store(live_gs, Ordering::Relaxed);
                pc.base_owner = 0;
            }
        }
    }

    let next_ptr = Arc::into_raw(next);
    let n = unsafe { &*next_ptr };
    if !next_is_idle {
        // Wait until the previous CPU finishes saving `n`'s stack/FPU/bases.
        while n.on_cpu.load(Ordering::Acquire) != ON_CPU_OFF {
            cpu::pause();
        }
        n.on_cpu.store(ON_CPU_ON, Ordering::Release);
        n.running_cpu.store(my_cpu as i32, Ordering::Release);
        n.set_state(State::Running);
        n.last_sched_in.store(now_ns, Ordering::Relaxed);
        crate::mm::vm::switch_mm_noirq(n.mm_ref());
        switch_bases_noirq(n);
        if !core::ptr::eq(pc.fpu_owner as *const Task, next_ptr) {
            n.set_need_fpu();
        }
    } else {
        crate::mm::vm::switch_to_kernel_mm();
    }

    gdt::set_kernel_stack(n.kstack_top());
    pc.current = next_ptr as u64;
    unsafe {
        pc.prev_drop = prev_ptr as u64;
        let t = crate::prof::tsc();
        crate::prof::add(crate::prof::P::SchedPre, t - t_in);
        crate::prof::SWITCH_AT.store(t, Ordering::Relaxed);
        switch_stack(prev.ctx_rsp.get(), *n.ctx_rsp.get());
    }
    finish_switch();
    cpu::irq_restore(irq);
    if crate::prof::ON { crate::prof::add(crate::prof::P::SchedPost, crate::prof::tsc() - crate::prof::SWITCH_AT.load(Ordering::Relaxed)); }
}

/// Idle loop for BSP and every AP.
pub fn idle_loop() -> ! {
    let my_cpu = gdt::cpu_id();
    let my_bit = 1u64 << my_cpu;
    loop {
        if my_cpu == 0 && crate::inet::pending() { cpu::irq_enable(); crate::inet::softirq(); }
        cpu::irq_disable();
        if my_cpu == 0 && crate::inet::pending() { cpu::irq_enable(); continue }
        let empty = {
            let rq = RQ.lock();
            let has = if rq.q.is_empty() {
                false
            } else if smp::online_cpus() <= 1 {
                true
            } else {
                rq.q.iter().any(|t| (t.cpu_affinity.load(Ordering::Relaxed) & my_bit) != 0)
            };
            if !has {
                IDLE_CPUS.fetch_or(my_bit, Ordering::Release);
            }
            !has
        };
        if empty {
            unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
        } else {
            IDLE_CPUS.fetch_and(!my_bit, Ordering::AcqRel);
            cpu::irq_enable();
            schedule();
        }
    }
}

pub fn nr_running() -> usize { RQ.lock().q.len() }
