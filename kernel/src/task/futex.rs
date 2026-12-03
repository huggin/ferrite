//! Futexes: hashed wait queues keyed by (address space, user address).
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::errno::*;
use crate::mm::{paging, uaccess};
use crate::sync::RawSpinLock;
use super::wait::wait_until;
use super::*;

struct Waiter { task: Arc<Task>, bitset: u32, woken: core::sync::atomic::AtomicBool }
static TABLE: RawSpinLock<BTreeMap<(u64, u64), Vec<Arc<Waiter>>>> = RawSpinLock::new(BTreeMap::new());
static FUTEX_WQ: WaitQueue = WaitQueue::new();

fn key(addr: u64, private: bool) -> KResult<(u64, u64)> {
    if addr & 3 != 0 { return Err(EINVAL) }
    let cur = current();
    if private { return Ok((cur.mm_pml4(), addr)) }
    // shared: physical address so different mappings meet (walk under mm.inner lock for SMP safety)
    let _ = uaccess::read::<u32>(addr)?; // fault it in
    let mm = cur.mm_ref();
    let _g = mm.inner.lock();
    let pte = paging::walk(mm.pml4, addr & !4095, false).ok_or(EFAULT)?;
    if *pte & paging::P == 0 { return Err(EFAULT) }
    Ok((0, (*pte & paging::ADDR_MASK) | (addr & 4095)))
}

pub fn wait(addr: u64, val: u32, deadline: Option<u64>, bitset: u32, private: bool) -> KResult<i64> {
    if bitset == 0 { return Err(EINVAL) }
    let k = key(addr, private)?;
    // Pre-fault `addr` outside TABLE.lock so #PF/mm.inner cannot nest under TABLE.
    let _ = uaccess::read::<u32>(addr)?;
    let w = Arc::new(Waiter { task: current_arc(), bitset, woken: core::sync::atomic::AtomicBool::new(false) });
    {
        let mut t = TABLE.lock();
        // compare while holding the table lock so a waker cannot slip in between
        let cur: u32 = uaccess::read(addr)?;
        if cur != val { return Err(EAGAIN) }
        t.entry(k).or_default().push(w.clone());
    }
    let r = wait_until(&[&FUTEX_WQ], deadline, || if w.woken.load(core::sync::atomic::Ordering::Acquire) { Some(()) } else { None });
    if r.is_err() {
        let mut t = TABLE.lock();
        if let Some(v) = t.get_mut(&k) { v.retain(|x| !Arc::ptr_eq(x, &w)); if v.is_empty() { t.remove(&k); } }
        if w.woken.load(core::sync::atomic::Ordering::Acquire) { return Ok(0) }
    }
    match r { Ok(()) => Ok(0), Err(ETIMEDOUT) => Err(ETIMEDOUT), Err(_) => Err(ERESTARTSYS) }
}

fn wake_key(k: (u64, u64), n: u32, bitset: u32) -> usize {
    let mut woken = Vec::new();
    {
        let mut t = TABLE.lock();
        if let Some(v) = t.get_mut(&k) {
            let mut i = 0;
            while i < v.len() && (woken.len() as u32) < n {
                if v[i].bitset & bitset != 0 { woken.push(v.remove(i)); } else { i += 1; }
            }
            if v.is_empty() { t.remove(&k); }
        }
    }
    for w in &woken { w.woken.store(true, core::sync::atomic::Ordering::Release); sched::wake(&w.task); }
    woken.len()
}

pub fn wake(addr: u64, n: u32, bitset: u32) -> KResult<i64> {
    let k = key(addr, true)?;
    let mut c = wake_key(k, n, bitset);
    if c == 0 { if let Ok(k2) = key(addr, false) { c = wake_key(k2, n, bitset); } }
    Ok(c as i64)
}
pub fn wake_shared(addr: u64, n: u32, bitset: u32, private: bool) -> KResult<i64> {
    Ok(wake_key(key(addr, private)?, n, bitset) as i64)
}

pub fn requeue(addr: u64, n_wake: u32, n_requeue: u32, addr2: u64, cmp: Option<u32>, private: bool) -> KResult<i64> {
    let k1 = key(addr, private)?;
    let k2 = key(addr2, private)?;
    let mut moved = Vec::new();
    {
        let t = TABLE.lock();
        if let Some(c) = cmp { let v: u32 = uaccess::read(addr)?; if v != c { return Err(EAGAIN) } }
        drop(t);
    }
    let woke = wake_key(k1, n_wake, u32::MAX);
    {
        let mut t = TABLE.lock();
        if let Some(v) = t.get_mut(&k1) {
            let n = (n_requeue as usize).min(v.len());
            moved.extend(v.drain(..n));
            if v.is_empty() { t.remove(&k1); }
        }
        let cnt = moved.len();
        if cnt > 0 { t.entry(k2).or_default().extend(moved); }
        return Ok((woke + cnt) as i64);
    }
}

pub fn wake_op(addr: u64, n: u32, addr2: u64, n2: u32, op: u32, private: bool) -> KResult<i64> {
    let opn = (op >> 28) & 7;
    let cmp = (op >> 24) & 15;
    let mut oparg = (op >> 12) & 0xfff;
    let cmparg = op & 0xfff;
    if (op >> 31) & 1 != 0 { oparg = 1 << oparg; }
    let old: u32 = loop {
        let old: u32 = uaccess::read(addr2)?;
        let new = match opn { 0 => oparg, 1 => old.wrapping_add(oparg), 2 => old | oparg, 3 => old & !oparg, 4 => old ^ oparg, _ => return Err(ENOSYS) };
        if uaccess::cmpxchg32(addr2, old, new)? == old { break old }
    };
    let mut r = wake_key(key(addr, private)?, n, u32::MAX);
    let c = match cmp { 0 => old == cmparg, 1 => old != cmparg, 2 => old < cmparg, 3 => old <= cmparg, 4 => old > cmparg, 5 => old >= cmparg, _ => false };
    if c { r += wake_key(key(addr2, private)?, n2, u32::MAX); }
    Ok(r as i64)
}

/// Walk the robust futex list at thread exit.
pub fn exit_robust_list(t: &Task) {
    let head = t.robust_list.load(core::sync::atomic::Ordering::Relaxed);
    if head == 0 { return }
    let Ok(first) = uaccess::read::<u64>(head) else { return };
    let Ok(off) = uaccess::read::<i64>(head + 8) else { return };
    let pending = uaccess::read::<u64>(head + 16).unwrap_or(0);
    let mut e = first;
    let mut n = 0;
    let handle = |entry: u64| {
        let fa = (entry as i64 + off) as u64;
        if let Ok(v) = uaccess::read::<u32>(fa) {
            if v & 0x3fff_ffff == t.tid as u32 {
                let nv = (v & 0x8000_0000) | 0x4000_0000;
                let _ = uaccess::cmpxchg32(fa, v, nv);
                if v & 0x8000_0000 != 0 { let _ = wake(fa, 1, u32::MAX); }
            }
        }
    };
    while e != head && e != 0 && n < 2048 {
        let next = uaccess::read::<u64>(e).unwrap_or(0);
        if e != pending { handle(e); }
        e = next; n += 1;
    }
    if pending != 0 { handle(pending); }
}
