//! Processes: clone/fork, exit, wait, process groups and sessions.
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::fs::FdTable;
use crate::mm::{uaccess, vm::Mm};
use crate::sync::{LazyBrRwLock, SpinLock};
use super::signal::{self, SigAction};
use super::wait::{wait_uninterruptible, wait_until, WaitQueue};
use super::*;

pub struct ProcInner {
    pub parent: Weak<Process>,
    pub children: Vec<Arc<Process>>,
    pub threads: Vec<Arc<Task>>,
    pub pgid: i32,
    pub sid: i32,
    pub exit_status: Option<i32>, // wait status once the group is dead
    pub exit_signal: u32,
    pub group_exiting: Option<i32>,
    pub creds: Creds,
    pub groups: Vec<u32>,
    pub stop_report: Option<i32>,   // pending WUNTRACED/WCONTINUED status
    pub rlimits: [(u64, u64); 16],
    pub cutime: u64,
    /// Controlling terminal (what /dev/tty opens), set by TIOCSCTTY.
    pub ctty: Option<crate::tty::Ctty>,
    pub dumpable: u8,
    pub pdeathsig: u32,
    pub subreaper: bool,
}

pub struct Process {
    pub pid: i32,
    pub inner: SpinLock<ProcInner>,
    pub child_wq: WaitQueue,
    pub sigactions: SpinLock<[SigAction; 64]>,
    pub shared_pending: AtomicU64,
    pub stopped: AtomicU32,
    pub stop_wq: WaitQueue,
    /// Parent's pid, kept beside `inner.parent` for a lock-free getppid.
    ppid: core::sync::atomic::AtomicI32,
    /// Effective uid, kept beside `inner.creds.euid` for lock-free root check in open.
    euid: AtomicU32,
    fsize_limit: AtomicU64,
    pub nice: core::sync::atomic::AtomicI32,
}

static PROCS: SpinLock<BTreeMap<i32, Weak<Process>>> = SpinLock::new(BTreeMap::new());

pub fn find_proc(pid: i32) -> Option<Arc<Process>> { PROCS.lock().get(&pid).and_then(|w| w.upgrade()) }
pub fn all_procs() -> Vec<Arc<Process>> { PROCS.lock().values().filter_map(|w| w.upgrade()).collect() }

const RLIM_INF: u64 = u64::MAX;
fn default_rlimits() -> [(u64, u64); 16] {
    let mut r = [(RLIM_INF, RLIM_INF); 16];
    r[3] = (8 << 20, RLIM_INF);  // STACK
    r[4] = (0, RLIM_INF);        // CORE
    r[6] = (63432, 63432);       // NPROC
    r[7] = (1024, 4096);         // NOFILE
    r[8] = (8 << 20, 8 << 20);   // MEMLOCK
    r[11] = (63432, 63432);      // SIGPENDING
    r[12] = (819200, 819200);    // MSGQUEUE
    r[13] = (0, 0);              // NICE
    r[14] = (0, 0);              // RTPRIO
    r
}

impl Process {
    pub fn new(pid: i32, parent: Weak<Process>, pgid: i32, sid: i32) -> Arc<Process> {
        let ppid = parent.upgrade().map(|p| p.pid).unwrap_or(0);
        let p = Arc::new(Process {
            pid, ppid: core::sync::atomic::AtomicI32::new(ppid),
            euid: AtomicU32::new(0),
            fsize_limit: AtomicU64::new(RLIM_INF),
            nice: core::sync::atomic::AtomicI32::new(0),
            inner: SpinLock::new(ProcInner {
                parent, children: Vec::new(), threads: Vec::new(), pgid, sid, exit_status: None, exit_signal: 17,
                group_exiting: None, creds: Creds::default(), groups: Vec::new(), stop_report: None,
                rlimits: default_rlimits(), cutime: 0, ctty: None, dumpable: 1, pdeathsig: 0, subreaper: false,
            }),
            child_wq: WaitQueue::new(),
            sigactions: SpinLock::new([SigAction::default(); 64]),
            shared_pending: AtomicU64::new(0),
            stopped: AtomicU32::new(0),
            stop_wq: WaitQueue::new(),
        });
        PROCS.lock().insert(pid, Arc::downgrade(&p));
        p
    }
    pub fn pgid(&self) -> i32 { self.inner.lock().pgid }
    pub fn sid(&self) -> i32 { self.inner.lock().sid }
    #[inline] pub fn ppid(&self) -> i32 { self.ppid.load(Ordering::Relaxed) }
    #[inline] pub fn euid(&self) -> u32 { self.euid.load(Ordering::Relaxed) }
    #[inline] pub fn set_euid(&self, v: u32) { self.euid.store(v, Ordering::Relaxed) }
    #[inline] pub fn fsize_limit(&self) -> u64 { self.fsize_limit.load(Ordering::Relaxed) }
    #[inline] pub fn set_fsize_limit(&self, v: u64) { self.fsize_limit.store(v, Ordering::Relaxed) }
    pub fn creds(&self) -> Creds { self.inner.lock().creds }
}
impl Drop for Process {
    fn drop(&mut self) {
        let mut p = PROCS.lock();
        if p.get(&self.pid).map(|w| w.strong_count() == 0).unwrap_or(false) { p.remove(&self.pid); }
    }
}

pub const CLONE_VM: u64 = 0x100;
pub const CLONE_FS: u64 = 0x200;
pub const CLONE_FILES: u64 = 0x400;
pub const CLONE_SIGHAND: u64 = 0x800;
pub const CLONE_PIDFD: u64 = 0x1000;
pub const CLONE_PTRACE: u64 = 0x2000;
pub const CLONE_VFORK: u64 = 0x4000;
pub const CLONE_PARENT: u64 = 0x8000;
pub const CLONE_THREAD: u64 = 0x10000;
pub const CLONE_NEWNS: u64 = 0x20000;
pub const CLONE_SYSVSEM: u64 = 0x40000;
pub const CLONE_SETTLS: u64 = 0x80000;
pub const CLONE_PARENT_SETTID: u64 = 0x100000;
pub const CLONE_CHILD_CLEARTID: u64 = 0x200000;
pub const CLONE_DETACHED: u64 = 0x400000;
pub const CLONE_CHILD_SETTID: u64 = 0x1000000;

pub struct CloneArgs { pub flags: u64, pub stack: u64, pub parent_tid: u64, pub child_tid: u64, pub tls: u64, pub exit_signal: u32 }

pub fn clone(f: &TrapFrame, a: CloneArgs) -> KResult<i32> {
    let cur = current_arc();
    let fl = a.flags;
    if fl & CLONE_THREAD != 0 && fl & CLONE_SIGHAND == 0 { return Err(EINVAL) }
    if fl & CLONE_SIGHAND != 0 && fl & CLONE_VM == 0 { return Err(EINVAL) }
    let tid = alloc_tid();
    let mm = if fl & CLONE_VM != 0 {
        let m = cur.mm();
        m.inner.enable_percpu();
        m
    } else {
        cur.mm().fork()?
    };
    let files = if fl & CLONE_FILES != 0 {
        let f = cur.files();
        f.enable_percpu();
        cur.files_shared.store(true, Ordering::Release);
        f
    } else {
        Arc::new(LazyBrRwLock::new(cur.files().read().clone()))
    };
    let fs = if fl & CLONE_FS != 0 { cur.fs.lock().clone() } else {
        let g = cur.fs.lock().clone(); let g = g.lock();
        Arc::new(SpinLock::new(FsCtx { cwd: g.cwd.clone(), cwd_path: g.cwd_path.clone(), umask: g.umask }))
    };
    let proc = if fl & CLONE_THREAD != 0 { cur.proc.clone() } else {
        let pi = cur.proc.inner.lock();
        let parent = if fl & CLONE_PARENT != 0 { pi.parent.clone() } else { Arc::downgrade(&cur.proc) };
        let (pgid, sid, creds, groups, rl, ctty, dumpable) = (pi.pgid, pi.sid, pi.creds, pi.groups.clone(), pi.rlimits, pi.ctty.clone(), pi.dumpable);
        drop(pi);
        let p = Process::new(tid, parent.clone(), pgid, sid);
        {
            let mut ni = p.inner.lock();
            ni.creds = creds; ni.groups = groups; ni.rlimits = rl; ni.exit_signal = a.exit_signal; ni.ctty = ctty; ni.dumpable = dumpable;
            p.set_euid(creds.euid);
            p.set_fsize_limit(rl[1].0);
            p.nice.store(cur.proc.nice.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        *p.sigactions.lock() = *cur.proc.sigactions.lock();
        if let Some(par) = parent.upgrade() { par.inner.lock().children.push(p.clone()); }
        p
    };
    let t = Task::new_uninit_fpu(tid, proc.clone(), mm, files, fs);
    t.cpu_affinity.store(cur.cpu_affinity.load(Ordering::Relaxed), Ordering::Relaxed);
    if fl & CLONE_FILES != 0 { t.files_shared.store(true, Ordering::Release); }
    {
        let cs = cur.sig.lock();
        let mut ns = t.sig.lock();
        ns.mask = cs.mask;
        if fl & CLONE_THREAD == 0 { ns.altstack = (0, 0, 2); } else { ns.altstack = (0, 0, 2); }
    }
    *t.comm.lock() = *cur.comm.lock();
    // user state: copy registers + FPU, child returns 0
    cur.save_user_state();
    unsafe { core::ptr::copy_nonoverlapping(cur.fpu_ptr(), t.fpu_ptr(), 1) };
    t.fs_base.store(if fl & CLONE_SETTLS != 0 { a.tls } else { cur.fs_base.load(Ordering::Relaxed) }, Ordering::Relaxed);
    t.gs_base.store(cur.gs_base.load(Ordering::Relaxed), Ordering::Relaxed);
    let mut cf = *f;
    cf.rax = 0;
    if a.stack != 0 { cf.rsp = a.stack; }
    cf.vector = 0;
    t.prime(&cf);
    if fl & CLONE_CHILD_CLEARTID != 0 { t.clear_child_tid.store(a.child_tid, Ordering::Relaxed); }
    if fl & CLONE_PARENT_SETTID != 0 { uaccess::write(a.parent_tid, &tid)?; }
    if fl & CLONE_CHILD_SETTID != 0 { t.mm().write_bytes(a.child_tid, &tid.to_ne_bytes())?; }
    let vfork = if fl & CLONE_VFORK != 0 {
        let c = Arc::new((WaitQueue::new(), AtomicU32::new(0)));
        *t.vfork_done.lock() = Some(c.clone());
        Some(c)
    } else { None };
    proc.inner.lock().threads.push(t.clone());
    sched::wake(&t);
    if let Some(c) = vfork {
        wait_uninterruptible(&[&c.0], || if c.1.load(Ordering::Acquire) != 0 { Some(()) } else { None });
    }
    Ok(tid)
}

pub fn release_vfork(t: &Task) {
    if let Some(c) = t.vfork_done.lock().take() {
        c.1.store(1, Ordering::Release);
        c.0.wake_all();
    }
}

/// Terminate the calling thread. If it is the last one, the process becomes a zombie.
pub fn exit_thread(status: i32) -> ! {
    let cur = current_arc();
    release_vfork(&cur);
    let ctid = cur.clear_child_tid.swap(0, Ordering::Relaxed);
    if ctid != 0 {
        if uaccess::write(ctid, &0u32).is_ok() { let _ = super::futex::wake(ctid, 1, u32::MAX); }
    }
    super::futex::exit_robust_list(&cur);
    let proc = cur.proc.clone();
    let last = {
        let mut pi = proc.inner.lock();
        pi.threads.retain(|t| !Arc::ptr_eq(t, &cur));
        pi.threads.is_empty()
    };
    // drop resources we can release now (reuse shared empty FdTable to avoid heap alloc on exit)
    let empty_fdt = EMPTY_FDT.try_get().cloned().unwrap_or_else(|| {
        let f = Arc::new(LazyBrRwLock::new(FdTable::new()));
        EMPTY_FDT.set(f.clone());
        f
    });
    let old_files = cur.set_files(empty_fdt);
    drop(old_files);
    if last { exit_process(&proc, status); }
    // switch to kernel page tables before dropping our mm
    let kmm = KERNEL_MM.get().clone();
    let old_mm = cur.set_mm(kmm);
    crate::mm::vm::switch_to_kernel_mm();
    drop(old_mm);
    sched::release_cpu_state(&cur);
    cur.set_state(State::Dead);
    drop(proc);
    drop(cur);
    sched::schedule();
    unreachable!("dead task scheduled");
}

pub static KERNEL_MM: crate::sync::Once<Arc<Mm>> = crate::sync::Once::new();
static EMPTY_FDT: crate::sync::Once<Arc<LazyBrRwLock<FdTable>>> = crate::sync::Once::new();

fn exit_process(proc: &Arc<Process>, status: i32) {
    crate::fs::locks::release_all_posix(proc.pid);
    let status = proc.inner.lock().group_exiting.unwrap_or(status);
    // Find nearest living subreaper ancestor, falling back to init (pid 1)
    let mut reaper = None;
    {
        let mut anc = proc.inner.lock().parent.upgrade();
        while let Some(a) = anc {
            let (is_sr, dead, next_p) = {
                let ai = a.inner.lock();
                (ai.subreaper, ai.exit_status.is_some(), ai.parent.upgrade())
            };
            if is_sr && !dead { reaper = Some(a); break }
            if a.pid == 1 { break }
            anc = next_p;
        }
    }
    let reaper = reaper.or_else(|| find_proc(1));
    let children = core::mem::take(&mut proc.inner.lock().children);
    let mut zombie_to_reaper = false;
    if let Some(reaper) = &reaper {
        if !Arc::ptr_eq(reaper, proc) {
            for c in children {
                let pds = {
                    let mut ci = c.inner.lock();
                    ci.parent = Arc::downgrade(reaper);
                    if ci.exit_status.is_some() { zombie_to_reaper = true; }
                    ci.pdeathsig
                };
                c.ppid.store(reaper.pid, Ordering::Relaxed);
                reaper.inner.lock().children.push(c.clone());
                if pds != 0 { signal::send_proc(&c, pds, None); }
            }
        }
    }
    if zombie_to_reaper { if let Some(r) = &reaper { r.child_wq.wake_all(); } }
    let (parent, sig) = {
        let mut pi = proc.inner.lock();
        pi.exit_status = Some(status);
        (pi.parent.upgrade(), pi.exit_signal)
    };
    if proc.pid == 1 {
        crate::println!("ferrite: init exited with status {:#x}", status);
        crate::power::poweroff((status >> 8) & 0xff);
    }
    if let Some(parent) = parent {
        // auto-reap if parent ignores SIGCHLD or set SA_NOCLDWAIT
        let act = parent.sigactions.lock()[(signal::SIGCHLD - 1) as usize];
        if sig == signal::SIGCHLD && (act.handler == signal::SIG_IGN || act.flags & signal::SA_NOCLDWAIT != 0) {
            parent.inner.lock().children.retain(|c| !Arc::ptr_eq(c, proc));
            PROCS.lock().remove(&proc.pid);
        } else if sig != 0 {
            let mut info = signal::SigInfo::default();
            info.signo = sig as i32;
            info.code = if status & 0x7f == 0 { 1 } else if status & 0x80 != 0 { 3 } else { 2 }; // CLD_EXITED/KILLED/DUMPED
            info.pid = proc.pid;
            info.status = if status & 0x7f == 0 { (status >> 8) & 0xff } else { status & 0x7f };
            signal::send_proc(&parent, sig, Some(info));
        }
        parent.child_wq.wake_all();
    }
}

/// Kill all threads of the group and exit (exit_group / fatal signal).
pub fn exit_group(status: i32) -> ! {
    let cur = current_arc();
    let others: Vec<Arc<Task>> = {
        let mut pi = cur.proc.inner.lock();
        if pi.group_exiting.is_none() { pi.group_exiting = Some(status); }
        pi.threads.iter().filter(|t| !Arc::ptr_eq(t, &cur)).cloned().collect()
    };
    for t in others {
        t.sig.lock().pending |= 1 << (signal::SIGKILL - 1);
        t.kick_signals();
        sched::wake(&t);
        sched::kick_task_signal(&t);
    }
    drop(cur);
    exit_thread(status)
}

pub const WNOHANG: u32 = 1;
pub const WUNTRACED: u32 = 2;
pub const WEXITED: u32 = 4;
pub const WCONTINUED: u32 = 8;
pub const WNOWAIT: u32 = 0x0100_0000;
pub const WALL: u32 = 0x4000_0000;
pub const WCLONE: u32 = 0x8000_0000;

pub enum WaitTarget { Any, Pid(i32), Pgid(i32) }

/// Returns (pid, status, child) of a waited child or 0 with WNOHANG.
pub fn wait(target: WaitTarget, options: u32) -> KResult<(i32, i32, Option<(u64, u64)>)> {
    let cur = current_arc();
    let me = cur.proc.clone();
    wait_until(&[&me.child_wq], None, || {
        let mut mi = me.inner.lock();
        let mut found_any = false;
        let mut idx = None;
        let mut report = None;
        for (i, c) in mi.children.iter().enumerate() {
            let ok = match target {
                WaitTarget::Any => true,
                WaitTarget::Pid(p) => c.pid == p,
                WaitTarget::Pgid(g) => c.pgid() == g,
            };
            if !ok { continue }
            // __WCLONE semantics: only children with exit_signal != SIGCHLD
            let es = c.inner.lock().exit_signal;
            if options & WALL == 0 && ((options & WCLONE != 0) != (es != 17)) { continue }
            found_any = true;
            let mut ci = c.inner.lock();
            if ci.exit_status.is_some() && ci.threads.is_empty() && options & WEXITED != 0 { idx = Some(i); break }
            if let Some(st) = ci.stop_report {
                let is_cont = st == 0xffff;
                if (is_cont && options & WCONTINUED != 0) || (!is_cont && options & WUNTRACED != 0) {
                    if options & WNOWAIT == 0 { ci.stop_report = None; }
                    report = Some((c.pid, st));
                    break;
                }
            }
        }
        if let Some((pid, st)) = report { return Some(Ok((pid, st, None))) }
        if let Some(i) = idx {
            let c = if options & WNOWAIT != 0 {
                mi.children[i].clone()
            } else {
                let c = mi.children.remove(i);
                PROCS.lock().remove(&c.pid);
                c
            };
            let st = c.inner.lock().exit_status.unwrap();
            let cut = c.inner.lock().cutime;
            mi.cutime += cut;
            return Some(Ok((c.pid, st, Some((cut, 0)))));
        }
        if !found_any { return Some(Err(ECHILD)) }
        if options & WNOHANG != 0 { return Some(Ok((0, 0, None))) }
        None
    })?
}

pub fn setpgid(pid: i32, pgid: i32) -> KResult<()> {
    let cur = current();
    let p = if pid == 0 { cur.proc.clone() } else { find_proc(pid).ok_or(ESRCH)? };
    let pgid = if pgid == 0 { p.pid } else { pgid };
    if pgid < 0 { return Err(EINVAL) }
    let mut pi = p.inner.lock();
    if pi.sid == p.pid { return Err(EPERM) }
    pi.pgid = pgid;
    Ok(())
}

pub fn setsid() -> KResult<i32> {
    let cur = current();
    let p = &cur.proc;
    if all_procs().iter().any(|q| q.pid != p.pid && q.pgid() == p.pid) { return Err(EPERM) }
    let mut pi = p.inner.lock();
    if pi.pgid == p.pid { return Err(EPERM) }
    pi.pgid = p.pid;
    pi.sid = p.pid;
    pi.ctty = None;
    Ok(p.pid)
}
