//! poll/select/epoll, eventfd, timerfd, signalfd.
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::*;
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::{current, current_arc, wait::{wait_until, WaitQueue}};
use super::fs::file;
use super::R;

/// Woken whenever a signal is sent (signalfd readiness).
pub static SIGNAL_WQ: WaitQueue = WaitQueue::new();
static NEVER: WaitQueue = WaitQueue::new();

fn timeout_deadline(ms: i64) -> Option<u64> { if ms < 0 { None } else { Some(crate::time::now() + ms as u64 * 1_000_000) } }
fn ts_deadline(addr: u64) -> KResult<Option<u64>> {
    if addr == 0 { return Ok(None) }
    let t: [i64; 2] = uaccess::read(addr)?;
    if t[0] < 0 || t[1] < 0 || t[1] >= 1_000_000_000 { return Err(EINVAL) }
    Ok(Some(crate::time::now().saturating_add(t[0] as u64 * 1_000_000_000 + t[1] as u64)))
}

/// Core wait: returns per-entry revents once any is ready, the deadline passes, or a signal arrives.
fn wait_ready(files: &[Option<Arc<File>>], events: &[u32], deadline: Option<u64>) -> KResult<Vec<u32>> {
    let mut wqs: Vec<&WaitQueue> = Vec::new();
    for f in files.iter().flatten() { if let Some(q) = f.inode.wait_queue() { wqs.push(q); } }
    if wqs.is_empty() { wqs.push(&NEVER); }
    let check = || {
        let mut any = false;
        let r: Vec<u32> = files.iter().zip(events).map(|(f, &ev)| match f {
            None => POLLNVAL,
            Some(f) => { let m = f.inode.poll(f) & (ev | POLLERR | POLLHUP | POLLNVAL); if m != 0 { any = true; } m }
        }).collect();
        (any, r)
    };
    let (any, r) = check();
    if any { return Ok(r) }
    if current().signal_pending() { return Err(ERESTARTNOHAND) }
    if deadline.map(|d| d <= crate::time::now()).unwrap_or(false) { return Ok(r) }
    match wait_until(&wqs, deadline, || { let (a, r) = check(); if a { Some(r) } else { None } }) {
        Ok(r) => Ok(r),
        Err(ETIMEDOUT) => Ok(check().1),
        Err(_) => Err(ERESTARTNOHAND),
    }
}

fn do_poll(fds: u64, n: u32, deadline: Option<u64>) -> R {
    if n > 65536 { return Err(EINVAL) }
    let mut ents: Vec<(i32, u16, u16)> = Vec::with_capacity(n as usize);
    for i in 0..n as u64 { let e: [u8; 8] = uaccess::read(fds + i * 8)?; ents.push((i32::from_ne_bytes(e[0..4].try_into().unwrap()), u16::from_ne_bytes(e[4..6].try_into().unwrap()), 0)); }
    let files: Vec<Option<Arc<File>>> = ents.iter().map(|e| if e.0 < 0 { None } else { file(e.0).ok() }).collect();
    let events: Vec<u32> = ents.iter().map(|e| e.1 as u32).collect();
    // negative fds are ignored (revents 0), not POLLNVAL
    let r = wait_ready(&files, &events, deadline)?;
    let mut cnt = 0;
    for (i, e) in ents.iter().enumerate() {
        let rev = if e.0 < 0 { 0 } else { r[i] } as u16;
        if rev != 0 { cnt += 1; }
        uaccess::write(fds + i as u64 * 8 + 6, &rev)?;
    }
    Ok(cnt)
}

pub fn sys_poll(fds: u64, n: u32, ms: i64) -> R { do_poll(fds, n, timeout_deadline(ms)) }

fn with_sigmask<T>(mask: u64, f: impl FnOnce() -> KResult<T>) -> KResult<T> {
    let cur = current();
    if mask == 0 { return f() }
    let m: u64 = uaccess::read(mask)?;
    let old = { let mut g = cur.sig.lock(); let o = g.mask; g.mask = m & !crate::task::signal::UNBLOCKABLE; o };
    cur.kick_signals();
    let r = f();
    let mut g = cur.sig.lock();
    if matches!(r, Err(ERESTARTNOHAND) | Err(EINTR)) { g.saved_mask = Some(old); } else { g.mask = old; }
    r
}

pub fn sys_ppoll(fds: u64, n: u32, tmo: u64, mask: u64, _sz: u64) -> R {
    let d = ts_deadline(tmo)?;
    with_sigmask(mask, || do_poll(fds, n, d))
}

fn do_select(n: i32, rd: u64, wr: u64, ex: u64, deadline: Option<u64>) -> R {
    if n < 0 || n > 1024 { return Err(EINVAL) }
    let words = (n as usize).div_ceil(64);
    let load = |a: u64| -> KResult<Vec<u64>> { let mut v = alloc::vec![0u64; words]; if a != 0 { for i in 0..words { v[i] = uaccess::read(a + i as u64 * 8)?; } } Ok(v) };
    let (r, w, e) = (load(rd)?, load(wr)?, load(ex)?);
    let mut fds = Vec::new(); let mut files = Vec::new(); let mut evs = Vec::new();
    for fd in 0..n as usize {
        let (bi, bb) = (fd / 64, 1u64 << (fd % 64));
        let mut ev = 0;
        if r[bi] & bb != 0 { ev |= POLLIN | POLLHUP; }
        if w[bi] & bb != 0 { ev |= POLLOUT; }
        if e[bi] & bb != 0 { ev |= POLLPRI; }
        if ev == 0 { continue }
        let f = file(fd as i32).map_err(|_| EBADF)?;
        fds.push(fd); files.push(Some(f)); evs.push(ev);
    }
    let res = wait_ready(&files, &evs, deadline)?;
    let (mut ro, mut wo, mut eo) = (alloc::vec![0u64; words], alloc::vec![0u64; words], alloc::vec![0u64; words]);
    let mut cnt = 0;
    for (i, &fd) in fds.iter().enumerate() {
        let (bi, bb) = (fd / 64, 1u64 << (fd % 64));
        let m = res[i];
        if r[bi] & bb != 0 && m & (POLLIN | POLLHUP | POLLERR) != 0 { ro[bi] |= bb; cnt += 1; }
        if w[bi] & bb != 0 && m & (POLLOUT | POLLERR) != 0 { wo[bi] |= bb; cnt += 1; }
        if e[bi] & bb != 0 && m & POLLPRI != 0 { eo[bi] |= bb; cnt += 1; }
    }
    let store = |a: u64, v: &Vec<u64>| -> KResult<()> { if a != 0 { for i in 0..words { uaccess::write(a + i as u64 * 8, &v[i])?; } } Ok(()) };
    store(rd, &ro)?; store(wr, &wo)?; store(ex, &eo)?;
    Ok(cnt)
}

pub fn sys_select(n: i32, rd: u64, wr: u64, ex: u64, tv: u64) -> R {
    let d = if tv == 0 { None } else { let t: [i64; 2] = uaccess::read(tv)?; if t[0] < 0 || t[1] < 0 { return Err(EINVAL) } Some(crate::time::now() + t[0] as u64 * 1_000_000_000 + t[1] as u64 * 1000) };
    let r = do_select(n, rd, wr, ex, d);
    if let (Some(d), true) = (d, tv != 0) { let left = d.saturating_sub(crate::time::now()); let _ = uaccess::write(tv, &[(left / 1_000_000_000) as i64, ((left % 1_000_000_000) / 1000) as i64]); }
    r
}
pub fn sys_pselect6(n: i32, rd: u64, wr: u64, ex: u64, tmo: u64, sig: u64) -> R {
    let d = ts_deadline(tmo)?;
    let mask = if sig != 0 { let s: [u64; 2] = uaccess::read(sig)?; s[0] } else { 0 };
    with_sigmask(mask, || do_select(n, rd, wr, ex, d))
}

// ---------------- epoll ----------------

/// An epoll registration. It holds the file weakly, like Linux: closing the
/// last descriptor of a watched file closes it and drops the registration.
struct Interest { file: alloc::sync::Weak<File>, events: u32, data: u64, disabled: bool, seen: u64 }
const EPOLLET: u32 = 1 << 31;
pub struct Epoll { items: SpinLock<BTreeMap<i32, Interest>>, wq: WaitQueue, ino: u64 }
impl Inode for Epoll {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &File) -> u32 {
        let items = self.items.lock();
        for it in items.values() {
            if it.disabled { continue }
            if let Some(f) = it.file.upgrade() { if f.inode.poll(&f) & it.events != 0 { return POLLIN } }
        }
        0
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}

pub fn sys_epoll_create1(flags: u32) -> R {
    if flags & !O_CLOEXEC != 0 { return Err(EINVAL) }
    let e = Arc::new(Epoll { items: SpinLock::new(BTreeMap::new()), wq: WaitQueue::new(), ino: alloc_ino() });
    let f = File::new(e, O_RDWR, b"anon_inode:[eventpoll]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

fn epoll_of(fd: i32) -> KResult<Arc<File>> {
    let f = file(fd)?;
    if f.inode.as_any().downcast_ref::<Epoll>().is_none() { return Err(EINVAL) }
    Ok(f)
}

/// Check if adding `target` into `root_ino` would form a cycle or exceed Linux's max nesting depth (5).
fn epoll_would_loop(root_ino: u64, target: &Epoll, depth: u32) -> bool {
    if target.ino == root_ino || depth >= 5 { return true }
    let children: Vec<Arc<File>> = target.items.lock().values().filter_map(|it| it.file.upgrade()).collect();
    for f in children {
        if let Some(sub) = f.inode.as_any().downcast_ref::<Epoll>() {
            if epoll_would_loop(root_ino, sub, depth + 1) { return true }
        }
    }
    false
}

pub fn sys_epoll_ctl(epfd: i32, op: i32, fd: i32, ev: u64) -> R {
    let ef = epoll_of(epfd)?;
    let ep = ef.inode.as_any().downcast_ref::<Epoll>().unwrap();
    let target = file(fd)?;
    if fd == epfd || Arc::ptr_eq(&ef.inode, &target.inode) { return Err(EINVAL) }
    if target.inode.mode() & S_IFMT == S_IFREG || target.inode.is_dir() { return Err(EPERM) }
    if op == 1 {
        if let Some(sub) = target.inode.as_any().downcast_ref::<Epoll>() {
            if epoll_would_loop(ep.ino, sub, 1) { return Err(ELOOP) }
        }
    }
    let mut items = ep.items.lock();
    items.retain(|_, it| it.file.strong_count() > 0);
    match op {
        1 | 3 => {
            let e: [u8; 12] = uaccess::read(ev)?;
            let events = u32::from_ne_bytes(e[0..4].try_into().unwrap());
            let data = u64::from_ne_bytes(e[4..12].try_into().unwrap());
            if op == 1 && items.contains_key(&fd) { return Err(EEXIST) }
            if op == 3 && !items.contains_key(&fd) { return Err(ENOENT) }
            let seen = target.inode.wait_queue().map(|w| w.generation().wrapping_sub(1)).unwrap_or(0);
            items.insert(fd, Interest { file: Arc::downgrade(&target), events: events | POLLERR | POLLHUP, data, disabled: false, seen });
        }
        2 => { items.remove(&fd).ok_or(ENOENT)?; }
        _ => return Err(EINVAL),
    }
    drop(items);
    ep.wq.wake_all();
    Ok(0)
}

pub fn sys_epoll_pwait(epfd: i32, evs: u64, max: i32, ms: i64, mask: u64) -> R {
    epoll_wait_deadline(epfd, evs, max, timeout_deadline(ms), mask)
}
pub fn sys_epoll_pwait2(epfd: i32, evs: u64, max: i32, tmo: u64, mask: u64) -> R {
    let d = ts_deadline(tmo)?;
    epoll_wait_deadline(epfd, evs, max, d, mask)
}

fn epoll_wait_deadline(epfd: i32, evs: u64, max: i32, deadline: Option<u64>, mask: u64) -> R {
    if max <= 0 { return Err(EINVAL) }
    let ef = epoll_of(epfd)?;
    let ep = ef.inode.as_any().downcast_ref::<Epoll>().unwrap();
    const EPOLLONESHOT: u32 = 1 << 30;
    let collect = || -> Vec<(u32, u64)> {
        let mut items = ep.items.lock();
        let mut out = Vec::new();
        items.retain(|_, it| it.file.strong_count() > 0);
        for it in items.values_mut().rev() {
            if it.disabled { continue }
            let Some(f) = it.file.upgrade() else { continue };
            let r = f.inode.poll(&f) & it.events;
            if r == 0 { continue }
            if it.events & EPOLLET != 0 {
                // edge-triggered: only if the file's queue was woken since we last reported it
                let g = f.inode.wait_queue().map(|w| w.generation()).unwrap_or(it.seen.wrapping_add(1));
                if g == it.seen { continue }
                it.seen = g;
            }
            out.push((r, it.data));
            if it.events & EPOLLONESHOT != 0 { it.disabled = true; }
            if out.len() >= max as usize { break }
        }
        out
    };
    // wait on the inodes' queues without keeping the files open
    let wqs_owned: Vec<Arc<dyn Inode>> = ep.items.lock().values().filter_map(|i| i.file.upgrade().map(|f| f.inode.clone())).collect();
    let mut wqs: Vec<&WaitQueue> = wqs_owned.iter().filter_map(|i| i.wait_queue()).collect();
    wqs.push(&ep.wq);
    let ready = with_sigmask(mask, || {
        let ready = collect();
        if !ready.is_empty() { return Ok(ready) }
        if current().signal_pending() { return Err(EINTR) }
        if deadline.map(|d| d <= crate::time::now()).unwrap_or(false) { return Ok(ready) }
        match wait_until(&wqs, deadline, || { let v = collect(); if v.is_empty() { None } else { Some(v) } }) {
            Ok(v) => Ok(v), Err(ETIMEDOUT) => Ok(Vec::new()), Err(_) => Err(EINTR),
        }
    })?;
    for (i, (r, d)) in ready.iter().enumerate() {
        let mut b = [0u8; 12];
        b[0..4].copy_from_slice(&r.to_ne_bytes());
        b[4..12].copy_from_slice(&d.to_ne_bytes());
        uaccess::copy_to_user(evs + i as u64 * 12, &b)?;
    }
    Ok(ready.len() as i64)
}

// ---------------- eventfd ----------------

pub struct EventFd { count: SpinLock<u64>, sem: bool, wq: WaitQueue, ino: u64 }
impl Inode for EventFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 8 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let v = wait_until(&[&self.wq], None, || {
            let mut c = self.count.lock();
            if *c > 0 { let v = if self.sem { 1 } else { *c }; *c -= v; Some(Ok(v)) } else if nb { Some(Err(EAGAIN)) } else { None }
        })??;
        self.wq.wake_all();
        buf.put(0, &v.to_ne_bytes())?;
        Ok(8)
    }
    fn write_at(&self, _o: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> {
        if src.len() < 8 { return Err(EINVAL) }
        let mut b = [0u8; 8]; src.get(0, &mut b)?;
        let v = u64::from_ne_bytes(b);
        if v == u64::MAX { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        wait_until(&[&self.wq], None, || {
            let mut c = self.count.lock();
            if u64::MAX - 1 - *c >= v { *c += v; Some(Ok(())) } else if nb { Some(Err(EAGAIN)) } else { None }
        })??;
        self.wq.wake_all();
        Ok(8)
    }
    fn poll(&self, _f: &File) -> u32 {
        let c = *self.count.lock();
        (if c > 0 { POLLIN | POLLRDNORM } else { 0 }) | (if c < u64::MAX - 1 { POLLOUT | POLLWRNORM } else { 0 })
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}
pub fn sys_eventfd2(init: u32, flags: u32) -> R {
    if flags & !(O_NONBLOCK | O_CLOEXEC | 1) != 0 { return Err(EINVAL) }
    let e = Arc::new(EventFd { count: SpinLock::new(init as u64), sem: flags & 1 != 0, wq: WaitQueue::new(), ino: alloc_ino() });
    let f = File::new(e, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[eventfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}

// ---------------- timerfd ----------------

pub struct TimerFd { st: SpinLock<TfState>, wq: Arc<WaitQueue>, ino: u64, epoch: AtomicU64 }
struct TfState { expirations: u64, deadline: u64, interval: u64, key: Option<crate::time::TimerKey> }
impl TimerFd {
    fn arm(self: &Arc<Self>, deadline: u64) {
        let me = Arc::downgrade(self);
        let epoch = self.epoch.load(Ordering::Relaxed);
        let k = crate::time::add_timer(deadline, alloc::boxed::Box::new(move || {
            let Some(t) = me.upgrade() else { return };
            if t.epoch.load(Ordering::Relaxed) != epoch { return }
            let rearm = {
                let mut s = t.st.lock();
                s.expirations += 1;
                if s.interval > 0 { s.deadline += s.interval; Some(s.deadline) } else { s.deadline = 0; None }
            };
            t.wq.wake_all();
            if let Some(d) = rearm { t.arm(d); }
        }));
        self.st.lock().key = Some(k);
    }
}
impl Inode for TimerFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 8 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let v = wait_until(&[&*self.wq], None, || {
            let mut s = self.st.lock();
            if s.expirations > 0 { let v = s.expirations; s.expirations = 0; Some(Ok(v)) } else if nb { Some(Err(EAGAIN)) } else { None }
        })??;
        buf.put(0, &v.to_ne_bytes())?;
        Ok(8)
    }
    fn poll(&self, _f: &File) -> u32 { if self.st.lock().expirations > 0 { POLLIN | POLLRDNORM } else { 0 } }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}
static TIMERFDS: SpinLock<BTreeMap<u64, Arc<TimerFd>>> = SpinLock::new(BTreeMap::new());
pub fn sys_timerfd_create(clk: i32, flags: u32) -> R {
    if clk != 0 && clk != 1 && clk != 7 { return Err(EINVAL) }
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 { return Err(EINVAL) }
    let t = Arc::new(TimerFd { st: SpinLock::new(TfState { expirations: 0, deadline: 0, interval: 0, key: None }), wq: Arc::new(WaitQueue::new()), ino: alloc_ino(), epoch: AtomicU64::new(0) });
    TIMERFDS.lock().insert(t.ino, t.clone());
    let f = File::new(t, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[timerfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}
fn timerfd_of(fd: i32) -> KResult<Arc<TimerFd>> {
    let f = file(fd)?;
    let ino = f.inode.as_any().downcast_ref::<TimerFd>().ok_or(EINVAL)?.ino;
    TIMERFDS.lock().get(&ino).cloned().ok_or(EINVAL)
}
pub fn sys_timerfd_settime(fd: i32, flags: u32, new: u64, old: u64) -> R {
    if flags & !3 != 0 { return Err(EINVAL) }
    let t = timerfd_of(fd)?;
    let v: [i64; 4] = uaccess::read(new)?;
    if v[0] < 0 || v[1] < 0 || v[1] >= 1_000_000_000 || v[2] < 0 || v[3] < 0 || v[3] >= 1_000_000_000 {
        return Err(EINVAL);
    }
    if old != 0 { sys_timerfd_gettime(fd, old)?; }
    let interval = (v[0] as u64).saturating_mul(1_000_000_000).saturating_add(v[1] as u64);
    let value = (v[2] as u64).saturating_mul(1_000_000_000).saturating_add(v[3] as u64);
    t.epoch.fetch_add(1, Ordering::Relaxed);
    {
        let mut s = t.st.lock();
        if let Some(k) = s.key.take() { crate::time::cancel_timer(k); }
        s.expirations = 0;
        s.interval = interval;
        s.deadline = 0;
    }
    if value != 0 {
        let d = if flags & 1 != 0 { value.saturating_sub(crate::time::realtime() * 0) } else { crate::time::now() + value };
        t.st.lock().deadline = d;
        t.arm(d);
    }
    Ok(0)
}
pub fn sys_timerfd_gettime(fd: i32, cur: u64) -> R {
    let t = timerfd_of(fd)?;
    let s = t.st.lock();
    let left = if s.deadline == 0 { 0 } else { s.deadline.saturating_sub(crate::time::now()) };
    let v = [(s.interval / 1_000_000_000) as i64, (s.interval % 1_000_000_000) as i64, (left / 1_000_000_000) as i64, (left % 1_000_000_000) as i64];
    drop(s);
    uaccess::write(cur, &v)?;
    Ok(0)
}

// ---------------- signalfd ----------------

pub struct SignalFd { mask: SpinLock<u64>, ino: u64 }
impl Inode for SignalFd {
    fn stat(&self) -> Stat { Stat { dev: 11, ino: self.ino, mode: 0o600, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        if buf.len() < 128 { return Err(EINVAL) }
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let cur = current_arc();
        let mask = *self.mask.lock();
        let si = wait_until(&[&SIGNAL_WQ], None, || {
            let mut g = cur.sig.lock();
            let shared = cur.proc.shared_pending.load(Ordering::Acquire);
            let ready = (g.pending | shared) & mask;
            if ready == 0 { return if nb { Some(Err(EAGAIN)) } else { None } }
            let sig = ready.trailing_zeros() + 1;
            let si = if sig >= 32 {
                if let Some(idx) = g.rt_queue.iter().position(|(x, _)| *x == sig) {
                    let (_, info) = g.rt_queue.remove(idx);
                    if !g.rt_queue.iter().any(|(x, _)| *x == sig) {
                        if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                    }
                    info
                } else {
                    if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                    g.info[(sig - 1) as usize]
                }
            } else {
                if g.pending & (1 << (sig - 1)) != 0 { g.pending &= !(1 << (sig - 1)); } else { cur.proc.shared_pending.fetch_and(!(1 << (sig - 1)), Ordering::AcqRel); }
                g.info[(sig - 1) as usize]
            };
            Some(Ok(si))
        })??;
        let mut b = [0u8; 128];
        b[0..4].copy_from_slice(&(si.signo as u32).to_ne_bytes());
        b[4..8].copy_from_slice(&si.errno.to_ne_bytes());
        b[8..12].copy_from_slice(&si.code.to_ne_bytes());
        b[12..16].copy_from_slice(&(si.pid as u32).to_ne_bytes());
        b[16..20].copy_from_slice(&si.uid.to_ne_bytes());
        b[40..44].copy_from_slice(&si.status.to_ne_bytes());
        b[44..48].copy_from_slice(&(si.value as i32).to_ne_bytes());
        b[48..56].copy_from_slice(&si.value.to_ne_bytes());
        buf.put(0, &b)?;
        Ok(128)
    }
    fn poll(&self, _f: &File) -> u32 {
        let cur = current();
        let p = cur.sig.lock().pending | cur.proc.shared_pending.load(Ordering::Acquire);
        if p & *self.mask.lock() != 0 { POLLIN | POLLRDNORM } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&SIGNAL_WQ) }
    fn as_any(&self) -> &dyn Any { self }
}
pub fn sys_signalfd4(fd: i32, mask: u64, size: usize, flags: u32) -> R {
    if size != 8 || flags & !(O_NONBLOCK | O_CLOEXEC) != 0 { return Err(EINVAL) }
    let m: u64 = uaccess::read::<u64>(mask)? & !crate::task::signal::UNBLOCKABLE;
    if fd != -1 {
        let f = file(fd)?;
        let s = f.inode.as_any().downcast_ref::<SignalFd>().ok_or(EINVAL)?;
        *s.mask.lock() = m;
        return Ok(fd as i64);
    }
    let s = Arc::new(SignalFd { mask: SpinLock::new(m), ino: alloc_ino() });
    let f = File::new(s, O_RDWR | (flags & O_NONBLOCK), b"anon_inode:[signalfd]".to_vec())?;
    Ok(current().fdt().lock().alloc(f, flags & O_CLOEXEC != 0)? as i64)
}
