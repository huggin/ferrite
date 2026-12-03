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
    coarse_ns: u64,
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
    unsafe { core::arch::asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
fn read() -> (u64, u64) {
    let v = vvar();
    loop {
        let s = unsafe { core::ptr::read_volatile(&v.seq) };
        if s & 1 != 0 { core::hint::spin_loop(); continue }
        compiler_fence(Ordering::Acquire);
        let tsc = rdtsc();
        let tsc0 = unsafe { core::ptr::read_volatile(&v.tsc0) };
        let mult = unsafe { core::ptr::read_volatile(&v.mult) };
        let rt = unsafe { core::ptr::read_volatile(&v.rt_offset) };
        compiler_fence(Ordering::Acquire);
        if unsafe { core::ptr::read_volatile(&v.seq) } == s {
            let ns = ((tsc.wrapping_sub(tsc0) as u128 * mult as u128) >> 32) as u64;
            return (ns, rt);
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

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_clock_gettime(clk: i32, ts: *mut Timespec) -> i32 {
    let ns = match clk {
        1 | 4 | 6 | 7 => read().0,                  // MONOTONIC, MONOTONIC_RAW, MONOTONIC_COARSE, BOOTTIME
        0 | 5 => { let (n, rt) = read(); rt.wrapping_add(n) } // REALTIME, REALTIME_COARSE
        _ => return (unsafe { syscall2(228, clk as u64, ts as u64) }) as i32,
    };
    unsafe { *ts = Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 } };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_gettimeofday(tv: *mut Timeval, tz: *mut u64) -> i32 {
    if !tv.is_null() {
        let (n, rt) = read();
        let ns = rt.wrapping_add(n);
        unsafe { *tv = Timeval { sec: (ns / 1_000_000_000) as i64, usec: ((ns % 1_000_000_000) / 1000) as i64 } };
    }
    if !tz.is_null() { unsafe { *tz = 0 }; }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vdso_time(t: *mut i64) -> i64 {
    let (n, rt) = read();
    let s = (rt.wrapping_add(n) / 1_000_000_000) as i64;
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
