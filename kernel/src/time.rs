//! Time: invariant TSC clocksource, CMOS wall clock at boot, tickless timers.
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::arch::cpu::{self, rdtsc};
use crate::sync::SpinLock;

static TSC_KHZ: AtomicU64 = AtomicU64::new(0);
static TSC0: AtomicU64 = AtomicU64::new(0);
static MULT: AtomicU64 = AtomicU64::new(0); // ns = (tsc * MULT) >> 32
static BOOT_EPOCH_NS: AtomicU64 = AtomicU64::new(0);
static REALTIME_ADJ: AtomicU64 = AtomicU64::new(0); // added on settimeofday (wrapping)

pub fn tsc_khz() -> u64 { TSC_KHZ.load(Ordering::Relaxed) }

fn calibrate() -> u64 {
    // 1. hypervisor timing leaf (KVM/QEMU with invtsc)
    let (max_hv, ..) = cpu::cpuid(0x4000_0000, 0);
    let (_, _, c1, _) = cpu::cpuid(1, 0);
    if c1 & (1 << 31) != 0 && max_hv >= 0x4000_0010 {
        let (khz, ..) = cpu::cpuid(0x4000_0010, 0);
        if khz != 0 { return khz as u64; }
    }
    // 2. CPUID 0x15 crystal ratio (Raptor Lake: 38.4 MHz crystal)
    let (max, ..) = cpu::cpuid(0, 0);
    if max >= 0x15 {
        let (den, num, hz, _) = cpu::cpuid(0x15, 0);
        if den != 0 && num != 0 && hz != 0 { return hz as u64 * num as u64 / den as u64 / 1000; }
        if den != 0 && num != 0 && max >= 0x16 {
            let (base_mhz, ..) = cpu::cpuid(0x16, 0);
            if base_mhz != 0 { return base_mhz as u64 * 1000; }
        }
    }
    // 3. PIT channel 2, 10 ms
    unsafe {
        let p61 = cpu::inb(0x61);
        cpu::outb(0x61, (p61 & !2) | 1);
        cpu::outb(0x43, 0b1011_0000);
        let count: u16 = 11932;
        cpu::outb(0x42, count as u8);
        cpu::outb(0x42, (count >> 8) as u8);
        let t0 = rdtsc();
        while cpu::inb(0x61) & 0x20 == 0 {}
        let t1 = rdtsc();
        cpu::outb(0x61, p61);
        (t1 - t0) / 10
    }
}

fn cmos(reg: u8) -> u8 { unsafe { cpu::outb(0x70, reg); cpu::inb(0x71) } }
fn read_rtc() -> u64 {
    while cmos(0x0a) & 0x80 != 0 {}
    let b = cmos(0x0b);
    let bcd = |v: u8| if b & 4 == 0 { (v & 0xf) + (v >> 4) * 10 } else { v };
    let s = bcd(cmos(0)) as u64;
    let m = bcd(cmos(2)) as u64;
    let h = bcd(cmos(4) & 0x7f) as u64;
    let d = bcd(cmos(7)) as u64;
    let mo = bcd(cmos(8)) as u64;
    let y = bcd(cmos(9)) as u64 + 2000;
    // days from civil (Howard Hinnant)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2 / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + h * 3600 + m * 60 + s
}

pub fn init() {
    let khz = calibrate();
    TSC_KHZ.store(khz, Ordering::Relaxed);
    MULT.store(((1_000_000u128 << 32) / khz as u128) as u64, Ordering::Relaxed);
    TSC0.store(rdtsc(), Ordering::Relaxed);
    BOOT_EPOCH_NS.store(read_rtc() * 1_000_000_000, Ordering::Relaxed);
}

#[inline]
pub fn tsc_to_ns(t: u64) -> u64 { ((t as u128 * MULT.load(Ordering::Relaxed) as u128) >> 32) as u64 }
#[inline]
pub fn ns_to_tsc(ns: u64) -> u64 { (ns as u128 * tsc_khz() as u128 / 1_000_000) as u64 }
/// Nanoseconds since boot.
#[inline]
pub fn now() -> u64 { tsc_to_ns(rdtsc() - TSC0.load(Ordering::Relaxed)) }
pub fn realtime() -> u64 {
    BOOT_EPOCH_NS.load(Ordering::Relaxed).wrapping_add(REALTIME_ADJ.load(Ordering::Relaxed)).wrapping_add(now())
}
pub fn set_realtime(ns: u64) {
    REALTIME_ADJ.store(ns.wrapping_sub(BOOT_EPOCH_NS.load(Ordering::Relaxed)).wrapping_sub(now()), Ordering::Relaxed);
    crate::vdso::update();
}
pub fn tsc0() -> u64 { TSC0.load(Ordering::Relaxed) }
pub fn mult() -> u64 { MULT.load(Ordering::Relaxed) }
pub fn boot_epoch_ns() -> u64 { BOOT_EPOCH_NS.load(Ordering::Relaxed).wrapping_add(REALTIME_ADJ.load(Ordering::Relaxed)) }

// ---- timers ----

pub type TimerKey = (u64, u64);
struct Timers { map: BTreeMap<TimerKey, Box<dyn FnOnce() + Send>>, seq: u64, slice_end: u64, armed: u64, net: u64 }
static TIMERS: SpinLock<Timers> = SpinLock::new(Timers { map: BTreeMap::new(), seq: 0, slice_end: u64::MAX, armed: u64::MAX, net: u64::MAX });

pub fn add_timer(deadline_ns: u64, f: Box<dyn FnOnce() + Send>) -> TimerKey {
    let mut t = TIMERS.lock();
    t.seq += 1;
    let k = (deadline_ns, t.seq);
    t.map.insert(k, f);
    reprogram(&mut t);
    k
}
pub fn cancel_timer(k: TimerKey) -> bool { TIMERS.lock().map.remove(&k).is_some() }

/// The network stack's next timer (one persistent deadline, u64::MAX = none).
pub fn set_net_deadline(ns: u64) {
    let mut t = TIMERS.lock();
    t.net = ns;
    reprogram(&mut t);
}

static SLICE_END_HINT: AtomicU64 = AtomicU64::new(u64::MAX);

/// Preemption slice: request a tick at `ns` (u64::MAX = none).
#[inline]
pub fn set_slice_end(ns: u64) {
    if ns == u64::MAX && SLICE_END_HINT.load(Ordering::Relaxed) == u64::MAX { return }
    SLICE_END_HINT.store(ns, Ordering::Relaxed);
    let mut t = TIMERS.lock();
    t.slice_end = ns;
    reprogram(&mut t);
}

/// Program the TSC deadline only when an earlier expiry is needed. A later
/// or absent deadline leaves the armed one in place: the resulting early
/// interrupt is harmless and far cheaper than an MSR write (a VM exit under
/// KVM) on every context switch.
fn reprogram(t: &mut Timers) {
    let next = t.map.keys().next().map(|k| k.0).unwrap_or(u64::MAX).min(t.slice_end).min(t.net);
    if next >= t.armed { return }
    t.armed = next;
    let tsc = TSC0.load(Ordering::Relaxed) + ns_to_tsc(next);
    crate::irq::set_deadline(tsc.max(1));
}

pub fn timer_irq() {
    let now = now();
    crate::vdso::tick(now);
    TIMERS.lock().armed = u64::MAX;
    loop {
        let f = {
            let mut t = TIMERS.lock();
            match t.map.first_key_value() {
                Some((k, _)) if k.0 <= now => { let k = *k; t.map.remove(&k) }
                _ => None,
            }
        };
        match f { Some(f) => f(), None => break }
    }
    let mut t = TIMERS.lock();
    if t.net <= now { t.net = u64::MAX; crate::inet::wake(); }
    if t.slice_end <= now {
        t.slice_end = u64::MAX;
        SLICE_END_HINT.store(u64::MAX, Ordering::Relaxed);
        crate::task::sched::set_need_resched();
    }
    reprogram(&mut t);
}
