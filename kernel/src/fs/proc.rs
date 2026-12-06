//! procfs: generated on read.
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::task::{self, process};
use super::*;

const PROC_MAGIC: u64 = 0x9fa0;

pub type Gen = Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync>;

pub struct ProcFile { ino: u64, mode: u32, generate: Gen }
impl ProcFile {
    pub fn new(mode: u32, generate: Gen) -> Arc<dyn Inode> { Arc::new(ProcFile { ino: alloc_ino(), mode, generate }) }
}
impl Inode for ProcFile {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | self.mode, nlink: 1, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = (self.generate)()?;
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> { Ok(src.len()) }
    fn truncate(&self, _l: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

pub struct ProcLink { ino: u64, generate: Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync> }
impl Inode for ProcLink {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFLNK | 0o777, nlink: 1, blksize: 1024, ..Default::default() } }
    fn readlink(&self) -> KResult<Vec<u8>> { (self.generate)() }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}
fn link(generate: Box<dyn Fn() -> KResult<Vec<u8>> + Send + Sync>) -> Arc<dyn Inode> { Arc::new(ProcLink { ino: alloc_ino(), generate }) }

/// Writable `/proc/<pid>/comm`.
struct ProcComm { ino: u64, pid: i32 }
impl Inode for ProcComm {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o644, nlink: 1, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let t = proc_task(self.pid).ok_or(ESRCH)?;
        let c = *t.comm.lock();
        let n = c.iter().position(|&b| b == 0).unwrap_or(16);
        let mut v = c[..n].to_vec();
        v.push(b'\n');
        if off >= v.len() as u64 { return Ok(0) }
        let k = buf.len().min(v.len() - off as usize);
        buf.put(0, &v[off as usize..off as usize + k])?;
        Ok(k)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let t = proc_task(self.pid).ok_or(ESRCH)?;
        let n = src.len().min(64);
        let mut tmp = [0u8; 64];
        src.get(0, &mut tmp[..n])?;
        let end = tmp[..n].iter().position(|&b| b == b'\n' || b == 0).unwrap_or(n).min(15);
        let mut c = [0u8; 16];
        c[..end].copy_from_slice(&tmp[..end]);
        *t.comm.lock() = c;
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> { Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Writable `/proc/prof`: read cycle-counter table, write anything to reset.
struct ProfFile { ino: u64 }
impl Inode for ProfFile {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 1024, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let data = crate::prof::format_table().into_bytes();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        buf.put(0, &data[off as usize..off as usize + n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        crate::prof::reset();
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> {
        crate::prof::reset();
        Ok(())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Writable `/proc/pgo`: read LLVM raw profile (`.profraw`), write anything to reset counters.
struct PgoFile {
    ino: u64,
    cached: crate::sync::SpinLock<Option<Vec<u8>>>,
}
impl Inode for PgoFile {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFREG | 0o666, nlink: 1, blksize: 4096, ..Default::default() } }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let mut guard = self.cached.lock();
        if off == 0 || guard.is_none() {
            *guard = Some(crate::pgo::snapshot());
        }
        let data = guard.as_ref().unwrap();
        if off >= data.len() as u64 { return Ok(0) }
        let n = buf.len().min(data.len() - off as usize);
        let chunk = data[off as usize..off as usize + n].to_vec();
        drop(guard);
        buf.put(0, &chunk)?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        *self.cached.lock() = None;
        crate::pgo::reset();
        Ok(src.len())
    }
    fn truncate(&self, _l: u64) -> KResult<()> {
        *self.cached.lock() = None;
        crate::pgo::reset();
        Ok(())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// Top-level entries drivers add (Linux's proc_mkdir("driver/...")).
static EXTRA: crate::sync::SpinLock<Vec<(&'static str, Arc<dyn Inode>)>> = crate::sync::SpinLock::new(Vec::new());
pub fn register_root_entry(name: &'static str, node: Arc<dyn Inode>) { EXTRA.lock().push((name, node)); }

/// A directory whose entries are computed.
pub struct ProcDir { ino: u64, kind: DirKind, parent: Option<Arc<dyn Inode>> }
#[derive(Clone)]
enum DirKind { Root, Pid(i32), Fd(i32), FdInfo(i32), Task(i32), Sys(&'static [&'static str]) }

impl ProcDir {
    fn names(&self) -> Vec<Vec<u8>> {
        match &self.kind {
            DirKind::Root => {
                let mut v: Vec<Vec<u8>> = ["self", "thread-self", "meminfo", "cpuinfo", "uptime", "loadavg", "mounts", "filesystems", "version", "stat", "sys", "cmdline", "devices", "modules", "kmsg", "prof", "pgo"]
                    .iter().map(|s| s.as_bytes().to_vec()).collect();
                for e in EXTRA.lock().iter() { v.push(e.0.as_bytes().to_vec()); }
                for p in process::all_procs() { v.push(format!("{}", p.pid).into_bytes()); }
                v
            }
            DirKind::Pid(_) => ["stat", "status", "cmdline", "comm", "exe", "cwd", "root", "fd", "fdinfo", "maps", "environ", "statm", "mounts", "task", "cgroup", "limits", "oom_score_adj"]
                .iter().map(|s| s.as_bytes().to_vec()).collect(),
            DirKind::Fd(pid) | DirKind::FdInfo(pid) => {
                let Some(t) = proc_task(*pid) else { return Vec::new() };
                let f = t.files();
                let tab = f.lock();
                tab.fds.iter().enumerate().filter(|(_, e)| e.is_some()).map(|(i, _)| format!("{}", i).into_bytes()).collect()
            }
            DirKind::Task(pid) => {
                let Some(p) = process::find_proc(*pid) else { return Vec::new() };
                p.inner.lock().threads.iter().map(|t| format!("{}", t.tid).into_bytes()).collect()
            }
            DirKind::Sys(list) => list.iter().map(|s| s.as_bytes().to_vec()).collect(),
        }
    }
    fn me(&self) -> Arc<dyn Inode> { Arc::new(ProcDir { ino: self.ino, kind: self.kind.clone(), parent: self.parent.clone() }) }
}

fn proc_task(pid: i32) -> Option<Arc<task::Task>> {
    let p = process::find_proc(pid)?;
    let t = p.inner.lock().threads.first().cloned();
    t.or_else(|| task::find_task(pid))
}

fn dir(kind: DirKind, parent: Arc<dyn Inode>) -> Arc<dyn Inode> { Arc::new(ProcDir { ino: alloc_ino(), kind, parent: Some(parent) }) }

impl Inode for ProcDir {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFDIR | 0o555, nlink: 2, blksize: 1024, ..Default::default() } }
    fn parent(&self) -> Option<Arc<dyn Inode>> { self.parent.clone() }
    fn create(&self, _name: &[u8], _mode: u32, _rdev: u64) -> KResult<Arc<dyn Inode>> { Err(ENOENT) }
    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        let me = self.me();
        let s = core::str::from_utf8(name).map_err(|_| ENOENT)?;
        match &self.kind {
            DirKind::Root => {
                if let Ok(pid) = s.parse::<i32>() {
                    if process::find_proc(pid).is_some() || task::find_task(pid).is_some() { return Ok(dir(DirKind::Pid(pid), me)) }
                    return Err(ENOENT);
                }
                Ok(match s {
                    "self" => link(Box::new(|| Ok(format!("{}", task::current().pid()).into_bytes()))),
                    "thread-self" => link(Box::new(|| { let c = task::current(); Ok(format!("{}/task/{}", c.pid(), c.tid).into_bytes()) })),
                    "meminfo" => ProcFile::new(0o444, Box::new(meminfo)),
                    "cpuinfo" => ProcFile::new(0o444, Box::new(cpuinfo)),
                    "uptime" => ProcFile::new(0o444, Box::new(|| { let t = crate::time::now(); Ok(format!("{}.{:02} {}.{:02}\n", t / 1_000_000_000, (t / 10_000_000) % 100, t / 1_000_000_000, (t / 10_000_000) % 100).into_bytes()) })),
                    "loadavg" => ProcFile::new(0o444, Box::new(|| Ok(format!("0.00 0.00 0.00 {}/{} {}\n", task::sched::nr_running() + 1, task::all_tids().len(), task::all_tids().last().copied().unwrap_or(1)).into_bytes()))),
                    "mounts" => ProcFile::new(0o444, Box::new(|| Ok(super::mounts_text()))),
                    "filesystems" => ProcFile::new(0o444, Box::new(|| Ok(b"nodev\ttmpfs\nnodev\tproc\nnodev\tdevtmpfs\nnodev\tsysfs\nnodev\tpipefs\n".to_vec()))),
                    "version" => ProcFile::new(0o444, Box::new(|| Ok(format!("Linux version {} (ferrite) #1 SMP PREEMPT_DYNAMIC\n", crate::syscall::misc::RELEASE).into_bytes()))),
                    "cmdline" => ProcFile::new(0o444, Box::new(|| { let mut v = crate::cmdline().as_bytes().to_vec(); v.push(b'\n'); Ok(v) })),
                    "stat" => ProcFile::new(0o444, Box::new(|| {
                        let t = crate::time::now() / 10_000_000;
                        let n = crate::arch::smp::online_cpus();
                        let mut s = format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n", t * n as u64, t * n as u64);
                        for c in 0..n {
                            s.push_str(&format!("cpu{} {} 0 0 {} 0 0 0 0 0 0\n", c, t, t));
                        }
                        s.push_str(&format!("intr 0\nctxt 0\nbtime {}\nprocesses {}\nprocs_running {}\nprocs_blocked 0\n",
                            crate::time::boot_epoch_ns() / 1_000_000_000, task::all_tids().len(), task::sched::nr_running() + 1));
                        Ok(s.into_bytes())
                    })),
                    "devices" => ProcFile::new(0o444, Box::new(|| Ok(format!("Character devices:\n  1 mem\n  4 /dev/vc/0\n  4 tty\n  4 ttyS\n  5 /dev/tty\n  5 /dev/console\n{}\nBlock devices:\n", super::dev::chrdev_lines()).into_bytes()))),
                    "modules" => ProcFile::new(0o444, Box::new(|| Ok(Vec::new()))),
                    "kmsg" => ProcFile::new(0o400, Box::new(|| Ok(crate::console::kmsg_snapshot()))),
                    "prof" => Arc::new(ProfFile { ino: alloc_ino() }),
                    "pgo" => Arc::new(PgoFile { ino: alloc_ino(), cached: crate::sync::SpinLock::new(None) }),
                    "sys" => dir(DirKind::Sys(&["kernel", "vm", "fs", "net"]), me),
                    _ => return EXTRA.lock().iter().find(|e| e.0 == s).map(|e| e.1.clone()).ok_or(ENOENT),
                })
            }
            DirKind::Pid(pid) => {
                let pid = *pid;
                let t = proc_task(pid).ok_or(ENOENT)?;
                Ok(match s {
                    "stat" => ProcFile::new(0o444, Box::new(move || pid_stat(pid))),
                    "status" => ProcFile::new(0o444, Box::new(move || pid_status(pid))),
                    "statm" => ProcFile::new(0o444, Box::new(move || {
                        let t = proc_task(pid).ok_or(ESRCH)?;
                        let (vs, rss) = t.mm().mem_stats();
                        let rss = rss.max(1);
                        let vs = vs.max(rss);
                        Ok(format!("{} {} 0 0 0 0 0\n", vs, rss).into_bytes())
                    })),
                    "cmdline" => ProcFile::new(0o444, Box::new(move || { let t = proc_task(pid).ok_or(ESRCH)?; let mm = t.mm(); let (a, b) = mm.inner.read().arg; Ok(mm.read_bytes(a, (b - a) as usize)) })),
                    "environ" => ProcFile::new(0o400, Box::new(move || { let t = proc_task(pid).ok_or(ESRCH)?; let mm = t.mm(); let (a, b) = mm.inner.read().env; Ok(mm.read_bytes(a, (b - a) as usize)) })),
                    "comm" => Arc::new(ProcComm { ino: alloc_ino(), pid }),
                    "exe" => link(Box::new(move || { let t = proc_task(pid).ok_or(ESRCH)?; let p = t.mm().inner.read().exe_path.clone(); Ok(p) })),
                    "cwd" => link(Box::new(move || { let t = proc_task(pid).ok_or(ESRCH)?; Ok(t.cwd().1) })),
                    "root" => link(Box::new(|| Ok(b"/".to_vec()))),
                    "fd" => dir(DirKind::Fd(pid), me),
                    "fdinfo" => dir(DirKind::FdInfo(pid), me),
                    "task" => dir(DirKind::Task(pid), me),
                    "maps" => ProcFile::new(0o444, Box::new(move || maps(pid))),
                    "mounts" => ProcFile::new(0o444, Box::new(|| Ok(super::mounts_text()))),
                    "cgroup" => ProcFile::new(0o444, Box::new(|| Ok(b"0::/\n".to_vec()))),
                    "oom_score_adj" => ProcFile::new(0o644, Box::new(|| Ok(b"0\n".to_vec()))),
                    "limits" => ProcFile::new(0o444, Box::new(|| Ok(b"Limit                     Soft Limit           Hard Limit           Units     \nMax open files            1024                 1048576              files     \n".to_vec()))),
                    _ => { let _ = t; return Err(ENOENT) }
                })
            }
            DirKind::Fd(pid) => {
                let fd: i32 = s.parse().map_err(|_| ENOENT)?;
                let t = proc_task(*pid).ok_or(ENOENT)?;
                let file = t.files().lock().get(fd).map_err(|_| ENOENT)?;
                Ok(Arc::new(FdLink { ino: alloc_ino(), file }))
            }
            DirKind::FdInfo(pid) => {
                let fd: i32 = s.parse().map_err(|_| ENOENT)?;
                let pid = *pid;
                let t = proc_task(pid).ok_or(ENOENT)?;
                t.files().lock().get(fd).map_err(|_| ENOENT)?;
                Ok(ProcFile::new(0o400, Box::new(move || {
                    let t = proc_task(pid).ok_or(ENOENT)?;
                    let f = t.files().lock().get(fd).map_err(|_| ENOENT)?;
                    let pos = *f.pos.lock();
                    let fl = f.flags() | 0o100000;
                    let ino = f.inode.stat().ino;
                    Ok(format!("pos:\t{}\nflags:\t0{:o}\nmnt_id:\t0\nino:\t{}\n", pos, fl, ino).into_bytes())
                })))
            }
            DirKind::Task(pid) => {
                let tid: i32 = s.parse().map_err(|_| ENOENT)?;
                let t = task::find_task(tid).ok_or(ENOENT)?;
                if t.proc.pid != *pid { return Err(ENOENT) }
                Ok(dir(DirKind::Pid(tid), me))
            }
            DirKind::Sys(list) => {
                if !list.iter().any(|x| x.as_bytes() == name) { return Err(ENOENT) }
                Ok(match s {
                    "kernel" => dir(DirKind::Sys(&["hostname", "ostype", "osrelease", "pid_max", "random", "ngroups_max", "cap_last_cap", "overflowuid", "overflowgid"]), me),
                    "vm" => dir(DirKind::Sys(&["overcommit_memory", "max_map_count", "mmap_min_addr"]), me),
                    "fs" => dir(DirKind::Sys(&["file-max", "nr_open", "pipe-max-size", "inotify"]), me),
                    "inotify" => dir(DirKind::Sys(&["max_user_watches", "max_user_instances", "max_queued_events"]), me),
                    "net" => dir(DirKind::Sys(&[]), me),
                    "random" => dir(DirKind::Sys(&["boot_id", "uuid", "entropy_avail"]), me),
                    "hostname" => ProcFile::new(0o644, Box::new(|| { let mut v = crate::syscall::misc::hostname(); v.push(b'\n'); Ok(v) })),
                    "ostype" => ProcFile::new(0o444, Box::new(|| Ok(b"Linux\n".to_vec()))),
                    "osrelease" => ProcFile::new(0o444, Box::new(|| Ok(format!("{}\n", crate::syscall::misc::RELEASE).into_bytes()))),
                    "pid_max" => ProcFile::new(0o644, Box::new(|| Ok(b"4194304\n".to_vec()))),
                    "ngroups_max" => ProcFile::new(0o444, Box::new(|| Ok(b"65536\n".to_vec()))),
                    "cap_last_cap" => ProcFile::new(0o444, Box::new(|| Ok(b"40\n".to_vec()))),
                    "overflowuid" | "overflowgid" => ProcFile::new(0o444, Box::new(|| Ok(b"65534\n".to_vec()))),
                    "overcommit_memory" => ProcFile::new(0o644, Box::new(|| Ok(b"0\n".to_vec()))),
                    "max_map_count" => ProcFile::new(0o644, Box::new(|| Ok(b"1048576\n".to_vec()))),
                    "mmap_min_addr" => ProcFile::new(0o644, Box::new(|| Ok(b"65536\n".to_vec()))),
                    "file-max" => ProcFile::new(0o644, Box::new(|| Ok(b"9223372036854775807\n".to_vec()))),
                    "nr_open" => ProcFile::new(0o644, Box::new(|| Ok(b"1073741816\n".to_vec()))),
                    "pipe-max-size" => ProcFile::new(0o644, Box::new(|| Ok(b"1048576\n".to_vec()))),
                    "max_user_watches" => ProcFile::new(0o644, Box::new(|| Ok(b"524288\n".to_vec()))),
                    "max_user_instances" => ProcFile::new(0o644, Box::new(|| Ok(b"1024\n".to_vec()))),
                    "max_queued_events" => ProcFile::new(0o644, Box::new(|| Ok(b"16384\n".to_vec()))),
                    "boot_id" | "uuid" => ProcFile::new(0o444, Box::new(|| {
                        let mut r = [0u8; 16]; crate::random::fill(&mut r);
                        Ok(format!("{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-a{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\n", r[0], r[1], r[2], r[3], r[4], r[5], r[6] & 15, r[7], r[8] & 15, r[9], r[10], r[11], r[12], r[13], r[14], r[15]).into_bytes())
                    })),
                    "entropy_avail" => ProcFile::new(0o444, Box::new(|| Ok(b"256\n".to_vec()))),
                    _ => return Err(ENOENT),
                })
            }
        }
    }
    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if pos == 0 { return Ok(Some((DirEntry { ino: self.ino, typ: DT_DIR, name: b".".to_vec() }, 1))) }
        if pos == 1 { return Ok(Some((DirEntry { ino: self.ino, typ: DT_DIR, name: b"..".to_vec() }, 2))) }
        let names = self.names();
        match names.get((pos - 2) as usize) {
            Some(n) => {
                let typ = match self.lookup(n) { Ok(i) => dt_of(i.mode()), Err(_) => DT_UNKNOWN };
                Ok(Some((DirEntry { ino: alloc_ino(), typ, name: n.clone() }, pos + 1)))
            }
            None => Ok(None),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

/// /proc/pid/fd/N: a magic link that opens the same file description.
pub struct FdLink { ino: u64, pub file: Arc<File> }
impl Inode for FdLink {
    fn stat(&self) -> Stat { Stat { dev: 3, ino: self.ino, mode: S_IFLNK | 0o700, nlink: 1, blksize: 1024, ..Default::default() } }
    fn readlink(&self) -> KResult<Vec<u8>> {
        let f = &self.file;
        if !f.path.is_empty() { return Ok(f.path.to_vec()) }
        let st = f.inode.stat();
        Ok(match st.mode & S_IFMT { S_IFIFO => format!("pipe:[{}]", st.ino), S_IFSOCK => format!("socket:[{}]", st.ino), _ => format!("anon_inode:[{}]", st.ino) }.into_bytes())
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { PROC_MAGIC }
}

pub fn new_root() -> Arc<dyn Inode> { Arc::new(ProcDir { ino: 1, kind: DirKind::Root, parent: None }) }

fn meminfo() -> KResult<Vec<u8>> {
    let (total, free) = crate::mm::frame::stats();
    let (t, f) = (total * 4, free * 4);
    Ok(format!("MemTotal:       {:8} kB\nMemFree:        {:8} kB\nMemAvailable:   {:8} kB\nBuffers:               0 kB\nCached:                0 kB\nSwapCached:            0 kB\nActive:                0 kB\nInactive:              0 kB\nShmem:                 0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n", t, f, f).into_bytes())
}

fn cpuinfo() -> KResult<Vec<u8>> {
    let mut brand = [0u8; 48];
    for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
        let (a, b, c, d) = crate::arch::cpu::cpuid(*leaf, 0);
        for (j, r) in [a, b, c, d].iter().enumerate() { brand[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&r.to_le_bytes()); }
    }
    let n = brand.iter().position(|&b| b == 0).unwrap_or(48);
    let name = core::str::from_utf8(&brand[..n]).unwrap_or("").trim();
    let mhz = crate::time::tsc_khz() / 1000;
    let ncpus = crate::arch::smp::online_cpus().max(1);
    let mut out = String::new();
    for c in 0..ncpus {
        out.push_str(&format!(
            "processor\t: {}\nvendor_id\t: GenuineIntel\nmodel name\t: {}\ncpu MHz\t\t: {}.000\ncache size\t: 30720 KB\nphysical id\t: 0\nsiblings\t: {}\ncore id\t\t: {}\ncpu cores\t: {}\nflags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx pdpe1gb rdtscp lm constant_tsc rep_good nopl xtopology nonstop_tsc cpuid tsc_known_freq pni pclmulqdq ssse3 fma cx16 pcid sse4_1 sse4_2 x2apic movbe popcnt tsc_deadline_timer aes xsave avx f16c rdrand hypervisor lahf_lm abm 3dnowprefetch fsgsbase bmi1 avx2 smep bmi2 erms invpcid rdseed adx smap clflushopt clwb sha_ni xsaveopt xsavec xgetbv1 xsaves umip gfni vaes vpclmulqdq rdpid movdiri movdir64b fsrm serialize\nbogomips\t: {}.00\nclflush size\t: 64\ncache_alignment\t: 64\naddress sizes\t: 46 bits physical, 48 bits virtual\n\n",
            c, name, mhz, ncpus, c, ncpus, mhz * 2
        ));
    }
    Ok(out.into_bytes())
}

fn state_char(t: &task::Task) -> char {
    match t.state() { task::State::Running | task::State::Runnable | task::State::New => 'R', task::State::Sleeping => 'S', task::State::Stopped => 'T', task::State::Dead => 'Z' }
}

fn pid_stat(pid: i32) -> KResult<Vec<u8>> {
    let p = process::find_proc(pid).ok_or(ESRCH)?;
    let t = proc_task(pid);
    let comm = t.as_ref().map(|t| { let c = *t.comm.lock(); let n = c.iter().position(|&b| b == 0).unwrap_or(16); String::from_utf8_lossy(&c[..n]).into_owned() }).unwrap_or_default();
    let st = match &t { Some(t) => state_char(t), None => 'Z' };
    let (ppid, pgid, sid) = (p.ppid(), p.pgid(), p.sid());
    let start = t.as_ref().map(|t| t.start_time / 10_000_000).unwrap_or(0);
    let nthreads = p.inner.lock().threads.len().max(1);
    Ok(format!("{} ({}) {} {} {} {} 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 {} 0 {} 0 0 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        pid, comm, st, ppid, pgid, sid, nthreads, start).into_bytes())
}

fn pid_status(pid: i32) -> KResult<Vec<u8>> {
    let p = process::find_proc(pid).ok_or(ESRCH)?;
    let t = proc_task(pid);
    let comm = t.as_ref().map(|t| { let c = *t.comm.lock(); let n = c.iter().position(|&b| b == 0).unwrap_or(16); String::from_utf8_lossy(&c[..n]).into_owned() }).unwrap_or_default();
    let st = match &t { Some(t) => match state_char(t) { 'R' => "R (running)", 'S' => "S (sleeping)", 'T' => "T (stopped)", _ => "Z (zombie)" }, None => "Z (zombie)" };
    let c = p.creds();
    let (mask, pend) = t.as_ref().map(|t| { let s = t.sig.lock(); (s.mask, s.pending) }).unwrap_or((0, 0));
    let (vsize_kb, rss_kb) = t.as_ref().map(|t| { let (v, r) = t.mm().mem_stats(); (v * 4, r * 4) }).unwrap_or((0, 0));
    let (mut sig_ign, mut sig_cgt) = (0u64, 0u64);
    {
        let acts = p.sigactions.lock();
        for i in 0..64 {
            if acts[i].handler == crate::task::signal::SIG_IGN { sig_ign |= 1u64 << i; }
            else if acts[i].handler > 1 { sig_cgt |= 1u64 << i; }
        }
    }
    let (nthreads, groups_str) = {
        let pi = p.inner.lock();
        let gs: Vec<String> = pi.groups.iter().map(|g| format!("{}", g)).collect();
        (pi.threads.len().max(1), gs.join(" "))
    };
    Ok(format!("Name:\t{}\nUmask:\t0022\nState:\t{}\nTgid:\t{}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t0\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nFDSize:\t64\nGroups:\t{}\nVmSize:\t{:8} kB\nVmRSS:\t{:8} kB\nThreads:\t{}\nSigPnd:\t{:016x}\nShdPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t{:016x}\nSigCgt:\t{:016x}\nCapInh:\t0000000000000000\nCapPrm:\t000001ffffffffff\nCapEff:\t000001ffffffffff\nCapBnd:\t000001ffffffffff\nCpus_allowed:\t1\nCpus_allowed_list:\t0\nvoluntary_ctxt_switches:\t0\nnonvoluntary_ctxt_switches:\t0\n",
        comm, st, pid, pid, p.ppid(), c.uid, c.euid, c.suid, c.euid, c.gid, c.egid, c.sgid, c.egid, groups_str, vsize_kb, rss_kb, nthreads, pend,
        p.shared_pending.load(core::sync::atomic::Ordering::Relaxed), mask, sig_ign, sig_cgt).into_bytes())
}

fn maps(pid: i32) -> KResult<Vec<u8>> {
    let t = proc_task(pid).ok_or(ESRCH)?;
    let mm = t.mm();
    let inner = mm.inner.read();
    let mut s = String::new();
    for v in inner.vmas.values() {
        let r = if v.prot & 1 != 0 { 'r' } else { '-' };
        let w = if v.prot & 2 != 0 { 'w' } else { '-' };
        let x = if v.prot & 4 != 0 { 'x' } else { '-' };
        let p = if v.flags & 1 != 0 { 's' } else { 'p' };
        let (ino, name) = match (&v.file, v.name) {
            (Some(f), _) => (f.stat().ino, if v.pgoff == 0 || true { String::from_utf8_lossy(&inner.exe_path).into_owned() } else { String::new() }),
            (None, crate::mm::vm::VmaName::Heap) => (0, "[heap]".into()),
            (None, crate::mm::vm::VmaName::Stack) => (0, "[stack]".into()),
            (None, crate::mm::vm::VmaName::Vdso) => (0, "[vdso]".into()),
            (None, crate::mm::vm::VmaName::Vvar) => (0, "[vvar]".into()),
            _ => (0, String::new()),
        };
        let line = format!("{:08x}-{:08x} {}{}{}{} {:08x} 00:00 {}", v.start, v.end, r, w, x, p, v.pgoff * 4096, ino);
        if name.is_empty() { s.push_str(&line); s.push('\n'); } else { s.push_str(&format!("{:<73}{}\n", line, name)); }
    }
    Ok(s.into_bytes())
}
