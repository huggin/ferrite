//! Wait queues and the sleep/wake protocol.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use crate::errno::*;
use crate::sync::SpinLock;
use super::{current_arc, sched, Task, State};

pub struct WaitQueue { q: SpinLock<VecDeque<Arc<Task>>> }

impl WaitQueue {
    pub const fn new() -> Self { Self { q: SpinLock::new(VecDeque::new()) } }
    pub fn add(&self, t: &Arc<Task>) {
        let mut q = self.q.lock();
        if !q.iter().any(|x| Arc::ptr_eq(x, t)) { q.push_back(t.clone()); }
    }
    pub fn remove(&self, t: &Arc<Task>) { self.q.lock().retain(|x| !Arc::ptr_eq(x, t)); }
    pub fn wake_all(&self) {
        let mut q = self.q.lock();
        if q.is_empty() { return }
        let v: VecDeque<Arc<Task>> = core::mem::take(&mut *q);
        drop(q);
        for t in v { sched::wake(&t); }
    }
    pub fn wake_one(&self) {
        let t = self.q.lock().pop_front();
        if let Some(t) = t { sched::wake(&t); }
    }
    pub fn is_empty(&self) -> bool { self.q.lock().is_empty() }
}

/// Sleep on `wq` until `cond` yields a value. Interruptible by signals
/// (returns ERESTARTSYS) and, if `deadline` is set, by the clock (ETIMEDOUT).
pub fn wait_until<R>(wqs: &[&WaitQueue], deadline: Option<u64>, mut cond: impl FnMut() -> Option<R>) -> KResult<R> {
    let cur = current_arc();
    let timed_out = deadline.map(|_| Arc::new(core::sync::atomic::AtomicBool::new(false)));
    let timer = deadline.map(|d| {
        let t = cur.clone();
        let flag = timed_out.clone().unwrap();
        crate::time::add_timer(d, alloc::boxed::Box::new(move || { flag.store(true, core::sync::atomic::Ordering::Release); sched::wake(&t); }))
    });
    let r = loop {
        cur.set_state(State::Sleeping);
        for w in wqs { w.add(&cur); }
        if let Some(r) = cond() { break Ok(r) }
        if cur.signal_pending() { break Err(ERESTARTSYS) }
        if timed_out.as_ref().map(|f| f.load(core::sync::atomic::Ordering::Acquire)).unwrap_or(false) { break Err(ETIMEDOUT) }
        sched::schedule();
    };
    cur.set_state(State::Running);
    for w in wqs { w.remove(&cur); }
    if let Some(k) = timer { crate::time::cancel_timer(k); }
    r
}

pub fn sleep_until(deadline: u64) -> KResult<()> {
    static NOBODY: WaitQueue = WaitQueue::new();
    match wait_until(&[&NOBODY], Some(deadline), || if crate::time::now() >= deadline { Some(()) } else { None }) {
        Ok(()) | Err(ETIMEDOUT) => Ok(()),
        Err(e) => Err(e),
    }
}
