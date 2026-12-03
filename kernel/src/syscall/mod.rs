//! Linux x86_64 syscall dispatch.
pub mod fs;
pub mod mm;
pub mod proc;
pub mod misc;
pub mod poll;

use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::task;

pub type R = KResult<i64>;

/// Boot with `strace` on the kernel command line to log every syscall of pid > 1.
pub static STRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
#[cold]
fn trace_enter(nr: u64, a: &[u64; 6]) {
    let p = task::current().tid;
    if p > 1 { crate::println!("[{p}] {nr}({:#x}, {:#x}, {:#x}, {:#x}) ...", a[0], a[1], a[2], a[3]); }
}
#[cold]
fn trace_exit(nr: u64, r: &R) {
    let p = task::current().tid;
    if p > 1 { match r { Ok(v) => crate::println!("[{p}] {nr} = {v:#x}"), Err(e) => crate::println!("[{p}] {nr} = -{}", e.0) } }
}

#[unsafe(no_mangle)]
extern "C" fn syscall_handler(f: &mut TrapFrame) {
    crate::arch::cpu::irq_enable();
    let nr = f.rax;
    let a = [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9];
    if STRACE.load(core::sync::atomic::Ordering::Relaxed) { trace_enter(nr, &a); }
    let r = dispatch(f, nr, a);
    if STRACE.load(core::sync::atomic::Ordering::Relaxed) { trace_exit(nr, &r); }
    match r {
        Ok(v) => f.rax = v as u64,
        Err(e) => f.rax = (-(e.0 as i64)) as u64,
    }
    task::exit_to_user(f);
}

#[inline(always)]
fn dispatch(f: &mut TrapFrame, nr: u64, a: [u64; 6]) -> R {
    use fs::*; use mm::*; use proc::*; use misc::*; use poll::*;
    let i = |x: u64| x as i32;
    match nr {
        0 => sys_read(i(a[0]), a[1], a[2] as usize),
        1 => sys_write(i(a[0]), a[1], a[2] as usize),
        2 => sys_openat(crate::fs::AT_FDCWD, a[0], a[1] as u32, a[2] as u32),
        3 => sys_close(i(a[0])),
        4 => sys_fstatat(crate::fs::AT_FDCWD, a[0], a[1], 0),
        5 => sys_fstat(i(a[0]), a[1]),
        6 => sys_fstatat(crate::fs::AT_FDCWD, a[0], a[1], AT_SYMLINK_NOFOLLOW),
        7 => sys_poll(a[0], a[1] as u32, a[2] as i32 as i64),
        8 => sys_lseek(i(a[0]), a[1] as i64, a[2] as u32),
        9 => sys_mmap(a[0], a[1], a[2] as u32, a[3] as u32, i(a[4]), a[5]),
        10 => sys_mprotect(a[0], a[1], a[2] as u32),
        11 => sys_munmap(a[0], a[1]),
        12 => sys_brk(a[0]),
        13 => sys_rt_sigaction(a[0] as u32, a[1], a[2], a[3]),
        14 => sys_rt_sigprocmask(a[0] as u32, a[1], a[2], a[3]),
        15 => crate::task::signal::sigreturn(f).map(|v| v as i64),
        16 => sys_ioctl(i(a[0]), a[1] as u32, a[2]),
        17 => sys_pread(i(a[0]), a[1], a[2] as usize, a[3] as i64),
        18 => sys_pwrite(i(a[0]), a[1], a[2] as usize, a[3] as i64),
        19 => sys_readv(i(a[0]), a[1], a[2] as usize, None),
        20 => sys_writev(i(a[0]), a[1], a[2] as usize, None),
        21 => sys_faccessat(crate::fs::AT_FDCWD, a[0], a[1] as u32, 0),
        22 => sys_pipe2(a[0], 0),
        23 => sys_select(i(a[0]), a[1], a[2], a[3], a[4]),
        24 => { task::sched::schedule(); Ok(0) }
        25 => sys_mremap(a[0], a[1], a[2], a[3] as u32, a[4]),
        26 => Ok(0), // msync: tmpfs pages are the file
        27 => sys_mincore(a[0], a[1], a[2]),
        28 => sys_madvise(a[0], a[1], a[2] as u32),
        32 => sys_dup(i(a[0])),
        33 => sys_dup3(i(a[0]), i(a[1]), 0, true),
        34 => sys_pause(),
        35 => sys_nanosleep(a[0], a[1]),
        36 => sys_getitimer(i(a[0]), a[1]),
        37 => sys_alarm(a[0] as u32),
        38 => sys_setitimer(i(a[0]), a[1], a[2]),
        39 => Ok(task::current().pid() as i64),
        40 => sys_sendfile(i(a[0]), i(a[1]), a[2], a[3] as usize),
        41..=55 | 288 | 299 | 307 => crate::net::dispatch(nr, a),
        56 => sys_clone(f, a[0], a[1], a[2], a[3], a[4]),
        57 => sys_clone(f, 17, 0, 0, 0, 0),
        58 => sys_clone(f, 0x4000 | 0x100 | 17, 0, 0, 0, 0),
        59 => sys_execve(f, crate::fs::AT_FDCWD, a[0], a[1], a[2], 0),
        60 => crate::task::process::exit_thread(((a[0] & 0xff) << 8) as i32),
        61 => sys_wait4(i(a[0]), a[1], a[2] as u32, a[3]),
        62 => crate::task::signal::kill(i(a[0]), a[1] as u32).map(|_| 0),
        63 => sys_uname(a[0]),
        72 => sys_fcntl(i(a[0]), a[1] as u32, a[2]),
        73 => sys_flock(i(a[0]), a[1] as u32),
        74 | 75 => { task::current().fdt().lock().get(i(a[0]))?; Ok(0) }
        76 => sys_truncate(a[0], a[1] as i64),
        77 => sys_ftruncate(i(a[0]), a[1] as i64),
        78 => sys_getdents(i(a[0]), a[1], a[2] as usize, false),
        79 => sys_getcwd(a[0], a[1] as usize),
        80 => sys_chdir(a[0]),
        81 => sys_fchdir(i(a[0])),
        82 => sys_renameat2(crate::fs::AT_FDCWD, a[0], crate::fs::AT_FDCWD, a[1], 0),
        83 => sys_mkdirat(crate::fs::AT_FDCWD, a[0], a[1] as u32),
        84 => sys_unlinkat(crate::fs::AT_FDCWD, a[0], AT_REMOVEDIR),
        85 => sys_openat(crate::fs::AT_FDCWD, a[0], 0o1101, a[1] as u32),
        86 => sys_linkat(crate::fs::AT_FDCWD, a[0], crate::fs::AT_FDCWD, a[1], 0),
        87 => sys_unlinkat(crate::fs::AT_FDCWD, a[0], 0),
        88 => sys_symlinkat(a[0], crate::fs::AT_FDCWD, a[1]),
        89 => sys_readlinkat(crate::fs::AT_FDCWD, a[0], a[1], a[2] as usize),
        90 => sys_fchmodat(crate::fs::AT_FDCWD, a[0], a[1] as u32),
        91 => sys_fchmod(i(a[0]), a[1] as u32),
        92 => sys_fchownat(crate::fs::AT_FDCWD, a[0], a[1] as u32, a[2] as u32, 0),
        93 => sys_fchown(i(a[0]), a[1] as u32, a[2] as u32),
        94 => sys_fchownat(crate::fs::AT_FDCWD, a[0], a[1] as u32, a[2] as u32, AT_SYMLINK_NOFOLLOW),
        95 => sys_umask(a[0] as u32),
        96 => sys_gettimeofday(a[0], a[1]),
        97 => sys_prlimit(0, a[0] as u32, 0, a[1]),
        98 => sys_getrusage(i(a[0]), a[1]),
        99 => sys_sysinfo(a[0]),
        100 => sys_times(a[0]),
        102 => Ok(task::current().proc.creds().uid as i64),
        104 => Ok(task::current().proc.creds().gid as i64),
        105 => sys_setresuid(a[0] as u32, a[0] as u32, a[0] as u32),
        106 => sys_setresgid(a[0] as u32, a[0] as u32, a[0] as u32),
        107 => Ok(task::current().proc.creds().euid as i64),
        108 => Ok(task::current().proc.creds().egid as i64),
        109 => crate::task::process::setpgid(i(a[0]), i(a[1])).map(|_| 0),
        110 => Ok(task::current().proc.ppid() as i64),
        111 => Ok(task::current().proc.pgid() as i64),
        112 => crate::task::process::setsid().map(|v| v as i64),
        113 => sys_setresuid(a[0] as u32, a[1] as u32, u32::MAX),
        114 => sys_setresgid(a[0] as u32, a[1] as u32, u32::MAX),
        115 => Ok(0),
        116 => Ok(0),
        117 => sys_setresuid(a[0] as u32, a[1] as u32, a[2] as u32),
        118 => sys_getresuid(a[0], a[1], a[2]),
        119 => sys_setresgid(a[0] as u32, a[1] as u32, a[2] as u32),
        120 => sys_getresgid(a[0], a[1], a[2]),
        121 => sys_getpgid(i(a[0])),
        122 | 123 => Ok(0), // setfsuid/setfsgid
        124 => sys_getsid(i(a[0])),
        125 => sys_capget(a[0], a[1]),
        126 => Ok(0),
        127 => sys_rt_sigpending(a[0]),
        128 => sys_rt_sigtimedwait(a[0], a[1], a[2], a[3]),
        129 => sys_rt_sigqueueinfo(i(a[0]), a[1] as u32, a[2]),
        130 => sys_rt_sigsuspend(a[0], a[1]),
        131 => sys_sigaltstack(a[0], a[1]),
        132 => sys_utime(a[0], a[1]),
        133 => sys_mknodat(crate::fs::AT_FDCWD, a[0], a[1] as u32, a[2]),
        135 => Ok(0), // personality
        137 => sys_statfs(a[0], a[1]),
        138 => sys_fstatfs(i(a[0]), a[1]),
        140 => sys_getpriority(i(a[0]), i(a[1])),
        141 => sys_setpriority(i(a[0]), i(a[1]), i(a[2])),
        142..=148 => sys_sched_misc(nr, a),
        149 | 150 | 151 | 152 => Ok(0), // mlock family
        157 => sys_prctl(a[0] as u32, a[1], a[2]),
        158 => sys_arch_prctl(a[0] as u32, a[1]),
        160 => sys_prlimit(0, a[0] as u32, a[1], 0),
        161 => sys_chroot(a[0]),
        162 => Ok(0),
        165 => sys_mount(a[0], a[1], a[2], a[3], a[4]),
        166 => sys_umount(a[0], a[1] as u32),
        169 => sys_reboot(a[0] as u32, a[1] as u32, a[2] as u32),
        170 => sys_sethostname(a[0], a[1] as usize),
        171 => Ok(0),
        186 => Ok(task::current().tid as i64),
        200 => sys_tgkill(-1, i(a[0]), a[1] as u32),
        201 => sys_time(a[0]),
        202 => sys_futex(a[0], a[1] as u32, a[2] as u32, a[3], a[4], a[5] as u32),
        203 => Ok(0),
        204 => sys_sched_getaffinity(i(a[0]), a[1] as usize, a[2]),
        213 => sys_epoll_create1(0),
        217 => sys_getdents(i(a[0]), a[1], a[2] as usize, true),
        218 => { task::current().clear_child_tid.store(a[0], core::sync::atomic::Ordering::Relaxed); Ok(task::current().tid as i64) }
        219 => Err(EINTR),
        221 => Ok(0), // fadvise64
        222..=226 => sys_timer(nr, a),
        227 => sys_clock_settime(i(a[0]), a[1]),
        228 => sys_clock_gettime(i(a[0]), a[1]),
        229 => sys_clock_getres(i(a[0]), a[1]),
        230 => sys_clock_nanosleep(i(a[0]), a[1] as u32, a[2], a[3]),
        231 => crate::task::process::exit_group(((a[0] & 0xff) << 8) as i32),
        232 => sys_epoll_pwait(i(a[0]), a[1], i(a[2]), i(a[3]) as i64, 0),
        233 => sys_epoll_ctl(i(a[0]), i(a[1]), i(a[2]), a[3]),
        234 => sys_tgkill(i(a[0]), i(a[1]), a[2] as u32),
        235 => sys_utimes(crate::fs::AT_FDCWD, a[0], a[1]),
        247 => sys_waitid(a[0] as u32, i(a[1]), a[2], a[3] as u32, a[4]),
        253..=255 => Err(ENOSYS), // inotify: not supported, callers fall back
        257 => sys_openat(i(a[0]), a[1], a[2] as u32, a[3] as u32),
        258 => sys_mkdirat(i(a[0]), a[1], a[2] as u32),
        259 => sys_mknodat(i(a[0]), a[1], a[2] as u32, a[3]),
        260 => sys_fchownat(i(a[0]), a[1], a[2] as u32, a[3] as u32, a[4] as u32),
        261 => sys_utimes(i(a[0]), a[1], a[2]),
        262 => sys_fstatat(i(a[0]), a[1], a[2], a[3] as u32),
        263 => sys_unlinkat(i(a[0]), a[1], a[2] as u32),
        264 => sys_renameat2(i(a[0]), a[1], i(a[2]), a[3], 0),
        265 => sys_linkat(i(a[0]), a[1], i(a[2]), a[3], a[4] as u32),
        266 => sys_symlinkat(a[0], i(a[1]), a[2]),
        267 => sys_readlinkat(i(a[0]), a[1], a[2], a[3] as usize),
        268 => sys_fchmodat(i(a[0]), a[1], a[2] as u32),
        269 => sys_faccessat(i(a[0]), a[1], a[2] as u32, 0),
        270 => sys_pselect6(i(a[0]), a[1], a[2], a[3], a[4], a[5]),
        271 => sys_ppoll(a[0], a[1] as u32, a[2], a[3], a[4]),
        273 => { task::current().robust_list.store(a[0], core::sync::atomic::Ordering::Relaxed); Ok(0) }
        274 => sys_get_robust_list(i(a[0]), a[1], a[2]),
        275 | 276 | 278 => Err(EINVAL), // splice/tee/vmsplice
        277 => Ok(0), // sync_file_range
        280 => sys_utimensat(i(a[0]), a[1], a[2], a[3] as u32),
        281 => sys_epoll_pwait(i(a[0]), a[1], i(a[2]), i(a[3]) as i64, a[4]),
        282 | 289 => sys_signalfd4(i(a[0]), a[1], a[2] as usize, if nr == 289 { a[3] as u32 } else { 0 }),
        283 => sys_timerfd_create(i(a[0]), a[1] as u32),
        284 => sys_eventfd2(a[0] as u32, 0),
        285 => sys_fallocate(i(a[0]), a[1] as u32, a[2] as i64, a[3] as i64),
        286 => sys_timerfd_settime(i(a[0]), a[1] as u32, a[2], a[3]),
        287 => sys_timerfd_gettime(i(a[0]), a[1]),
        290 => sys_eventfd2(a[0] as u32, a[1] as u32),
        291 => sys_epoll_create1(a[0] as u32),
        292 => sys_dup3(i(a[0]), i(a[1]), a[2] as u32, false),
        293 => sys_pipe2(a[0], a[1] as u32),
        294 => Err(ENOSYS),
        295 => sys_readv(i(a[0]), a[1], a[2] as usize, Some(a[3] as i64)),
        296 => sys_writev(i(a[0]), a[1], a[2] as usize, Some(a[3] as i64)),
        297 => sys_rt_sigqueueinfo(i(a[1]), a[2] as u32, a[3]),
        302 => sys_prlimit(i(a[0]), a[1] as u32, a[2], a[3]),
        309 => sys_getcpu(a[0], a[1]),
        310 | 311 => Err(ENOSYS), // process_vm_readv/writev
        316 => sys_renameat2(i(a[0]), a[1], i(a[2]), a[3], a[4] as u32),
        318 => sys_getrandom(a[0], a[1] as usize, a[2] as u32),
        319 => sys_memfd_create(a[0], a[1] as u32),
        322 => sys_execve(f, i(a[0]), a[1], a[2], a[3], a[4] as u32),
        324 => Ok(0), // membarrier
        326 => sys_copy_file_range(i(a[0]), a[1], i(a[2]), a[3], a[4] as usize),
        327 => { if a[5] & !0x3f != 0 { Err(EOPNOTSUPP) } else { let o = a[3] as i64; sys_readv(i(a[0]), a[1], a[2] as usize, if o == -1 { None } else { Some(o) }) } }
        328 => { if a[5] & !0x3f != 0 { Err(EOPNOTSUPP) } else { let o = a[3] as i64; sys_writev(i(a[0]), a[1], a[2] as usize, if o == -1 { None } else { Some(o) }) } }
        332 => sys_statx(i(a[0]), a[1], a[2] as u32, a[3] as u32, a[4]),
        334 => Err(ENOSYS), // rseq: glibc copes
        424 => sys_pidfd_send_signal(i(a[0]), a[1] as u32),
        434 => Err(ENOSYS), // pidfd_open
        435 => sys_clone3(f, a[0], a[1] as usize),
        436 => sys_close_range(a[0] as u32, a[1] as u32, a[2] as u32),
        439 => sys_faccessat(i(a[0]), a[1], a[2] as u32, a[3] as u32),
        441 => sys_epoll_pwait2(i(a[0]), a[1], i(a[2]), a[3], a[4]),
        _ => {
            if cfg!(debug_assertions) { crate::println!("[ferrite] unimplemented syscall {} from pid {}", nr, task::current().pid()); }
            Err(ENOSYS)
        }
    }
}
