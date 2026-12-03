//! Round-robin scheduler with a single run queue (UP for now), tickless
//! preemption via the TSC-deadline timer.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::{cpu, gdt};
use crate::sync::SpinLock;
use super::{State, Task};

pub const SLICE_NS: u64 = 4_000_000;

struct RunQueue { q: VecDeque<Arc<Task>> }
static RQ: SpinLock<RunQueue> = SpinLock::new(RunQueue { q: VecDeque::new() });
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);
static mut IDLE: *const Task = core::ptr::null();
static mut PREV_DROP: *const Task = core::ptr::null();

pub fn set_need_resched() { NEED_RESCHED.store(true, Ordering::Relaxed); }
pub fn need_resched() -> bool { NEED_RESCHED.load(Ordering::Relaxed) }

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
    call finish_switch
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

/// Make a sleeping or new task runnable.
pub fn wake(t: &Arc<Task>) {
    let mut rq = RQ.lock();
    let s = t.state();
    if s == State::Sleeping || s == State::New {
        t.set_state(State::Runnable);
        rq.q.push_back(t.clone());
        let cur = super::current();
        if core::ptr::eq(cur, unsafe { IDLE }) { set_need_resched(); }
        else if rq.q.len() == 1 { crate::time::set_slice_end(crate::time::now() + SLICE_NS); }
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

pub fn schedule() {
    let irq = cpu::irq_save();
    NEED_RESCHED.store(false, Ordering::Relaxed);
    let mut rq = RQ.lock();
    let prev_ptr = gdt::percpu().current as *const Task;
    let prev = unsafe { &*prev_ptr };
    let idle = unsafe { IDLE };
    if prev.state() == State::Running && !core::ptr::eq(prev_ptr, idle) {
        prev.set_state(State::Runnable);
        unsafe { Arc::increment_strong_count(prev_ptr); rq.q.push_back(Arc::from_raw(prev_ptr)); }
    }
    let next: Arc<Task> = match rq.q.pop_front() {
        Some(n) => n,
        None => unsafe { Arc::increment_strong_count(idle); Arc::from_raw(idle) },
    };
    let more = !rq.q.is_empty();
    drop(rq);
    if !core::ptr::eq(Arc::as_ptr(&next), idle) { next.set_state(State::Running); }
    crate::time::set_slice_end(if more { crate::time::now() + SLICE_NS } else { u64::MAX });
    if core::ptr::eq(Arc::as_ptr(&next), prev_ptr) {
        drop(next); // the queue's reference; CURRENT keeps its own
        cpu::irq_restore(irq);
        return;
    }
    let next_ptr = Arc::into_raw(next);
    let n = unsafe { &*next_ptr };
    // account CPU time for prev and stamp sched-in for next
    let now_ns = crate::time::now();
    if !core::ptr::eq(prev_ptr, idle) {
        let last = prev.last_sched_in.load(Ordering::Relaxed);
        prev.utime_ns.fetch_add(now_ns.saturating_sub(last), Ordering::Relaxed);
    }
    if !core::ptr::eq(next_ptr, idle) {
        n.last_sched_in.store(now_ns, Ordering::Relaxed);
    }
    // address space
    let nmm = n.mm_pml4();
    if nmm != prev.mm_pml4() { unsafe { cpu::write_cr3(nmm | crate::mm::paging::CR3_NOFLUSH) } }
    prev.save_user_state();
    n.restore_user_state();
    gdt::set_kernel_stack(n.kstack_top());
    gdt::percpu().current = next_ptr as u64;
    unsafe {
        PREV_DROP = prev_ptr;
        switch_stack(prev.ctx_rsp.get(), *n.ctx_rsp.get());
    }
    finish_switch();
    cpu::irq_restore(irq);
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
