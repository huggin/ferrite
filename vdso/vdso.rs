//! ferrite vDSO: time calls served from a shared read-only page (vvar),
//! mapped one page below the vDSO image. Built as a tiny no_std shared object.
#![no_std]
#![allow(non_upper_case_globals)]

use core::sync::atomic::{compiler_fence, Ordering};

/// Layout shared with the kernel (kernel/src/vdso.rs).
#[repr(C)]
pub struct VVar {
    seq: u32,
    _pad: u32,
    tsc0: u64,
    mult: u64,      // ns = ((tsc - tsc0) * mult) >> 32
    rt_offset: u64, // realtime = rt_offset + monotonic
    base_sec: u64,  // cached floor(monotonic / 1e9) for division-free fast path
}

#[inline(always)]
fn vvar() -> &'static VVar {
    // PC-relative address of the image start (no GOT, no relocations)
    let base: usize;
    unsafe { core::arch::asm!("lea {}, [rip + __ehdr_start]", out(reg) base, options(nomem, nostack, pure)) };
    unsafe { &*((base - 4096) as *const VVar) }
}

#[inline(always)]
fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("rdtscp", out("eax") lo, out("edx") hi, out("ecx") _, options(nomem, nostack)) };
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn read_mono() -> u64 {
    let v = vvar();
    // tsc0 and mult are boot-time constants; no seqlock needed for monotonic clocks.
    let tsc = rdtsc();
    let tsc0 = v.tsc0;
    let mult = v.mult;
    ((tsc.wrapping_sub(tsc0) as u128 * mult as u128) >> 32) as u64
}

#[inline(always)]
fn read_rt() -> u64 {
    let v = vvar();
    loop {
        let s = unsafe { core::ptr::read_volatile(&v.seq) };
        if s & 1 != 0 { core::hint::spin_loop(); continue }
        compiler_fence(Ordering::Acquire);
        let tsc = rdtsc();
        let rt = unsafe { core::ptr::read_volatile(&v.rt_offset) };
        compiler_fence(Ordering::Acquire);
        if unsafe { core::ptr::read_volatile(&v.seq) } == s {
            let ns = ((tsc.wrapping_sub(v.tsc0) as u128 * v.mult as u128) >> 32) as u64;
            return rt.wrapping_add(ns);
        }
    }
}

#[inline(always)]
unsafe fn syscall2(n: u64, a: u64, b: u64) -> i64 {
    let r: i64;
    unsafe { core::arch::asm!("syscall", inlateout("rax") n as i64 => r, in("rdi") a, in("rsi") b, lateout("rcx") _, lateout("r11") _, options(nostack)) };
    r
}

#[repr(C)]
pub struct Timespec { sec: i64, nsec: i64 }
#[repr(C)]
pub struct Timeval { sec: i64, usec: i64 }

#[cold]
#[inline(never)]
unsafe fn clock_gettime_slow(clk: i32, ts: *mut Timespec) -> i32 {
    let ns = if clk == 1 || clk == 4 || clk == 6 || clk == 7 {
        read_mono()
    } else if clk == 0 || clk == 5 {
        read_rt()
    } else {
        return (unsafe { syscall2(228, clk as u64, ts as u64) }) as i32;
    };
    let sec = ns / 1_000_000_000;
    let nsec = ns - sec * 1_000_000_000;
    unsafe { *ts = Timespec { sec: sec as i64, nsec: nsec as i64 } };
    0
}

#[cold]
#[inline(never)]
unsafe fn store_div(ns: u64, ts: *mut Timespec) -> i32 {
    let s = ns / 1_000_000_000;
    unsafe { *ts = Timespec { sec: s as i64, nsec: (ns - s * 1_000_000_000) as i64 } };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_clock_gettime(clk: i32, ts: *mut Timespec) -> i32 {
    if clk != 1 {
        return unsafe { clock_gettime_slow(clk, ts) };
    }
    let tsc = rdtsc();
    let v = vvar();
    let sec = unsafe { core::ptr::read_volatile(&v.base_sec) };
    let base_ns = sec.wrapping_mul(1_000_000_000);
    let ns = ((tsc.wrapping_sub(v.tsc0) as u128 * v.mult as u128) >> 32) as u64;
    let rem = ns.wrapping_sub(base_ns);
    if rem < 1_000_000_000 {
        unsafe { *ts = Timespec { sec: sec as i64, nsec: rem as i64 } };
        return 0;
    }
    unsafe { store_div(ns, ts) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_gettimeofday(tv: *mut Timeval, tz: *mut u64) -> i32 {
    if !tv.is_null() {
        let ns = read_rt();
        let sec = ns / 1_000_000_000;
        let nsec = ns - sec * 1_000_000_000;
        unsafe { *tv = Timeval { sec: sec as i64, usec: (nsec / 1000) as i64 } };
    }
    if !tz.is_null() { unsafe { *tz = 0 }; }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_time(t: *mut i64) -> i64 {
    let s = (read_rt() / 1_000_000_000) as i64;
    if !t.is_null() { unsafe { *t = s }; }
    s
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_getcpu(cpu: *mut u32, node: *mut u32) -> i32 {
    // RDPID returns TSC_AUX, which the kernel sets to the CPU number
    let id: u64;
    unsafe { core::arch::asm!("rdpid {}", out(reg) id, options(nomem, nostack)) };
    if !cpu.is_null() { unsafe { *cpu = (id & 0xfff) as u32 }; }
    if !node.is_null() { unsafe { *node = 0 }; }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_clock_getres(clk: i32, ts: *mut Timespec) -> i32 {
    match clk {
        0 | 1 | 4 | 7 => { if !ts.is_null() { unsafe { *ts = Timespec { sec: 0, nsec: 1 } }; } 0 }
        _ => (unsafe { syscall2(229, clk as u64, ts as u64) }) as i32,
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! { loop {} }
