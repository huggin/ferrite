//! x2APIC (local), IOAPIC (device IRQs), TSC-deadline timer.
use crate::arch::cpu::*;
use crate::mm::paging;

pub const TIMER_VEC: u8 = 240;
pub const RESCHED_VEC: u8 = 241;
pub const KICK_VEC: u8 = 242;
pub const TLB_SHOOTDOWN_VEC: u8 = 243;
pub const SPURIOUS_VEC: u8 = 255;
pub const IRQ_BASE: u8 = 32;

const X2APIC_EOI: u32 = 0x80B;
const X2APIC_SVR: u32 = 0x80F;
const X2APIC_ICR: u32 = 0x830;
const X2APIC_LVT_TIMER: u32 = 0x832;
const X2APIC_ID: u32 = 0x802;

static mut IOAPIC: u64 = 0;

/// Local x2APIC setup shared by BSP and every AP (two-step xAPIC->x2APIC enable per Intel SDM).
pub fn init_local() {
    unsafe {
        let mut base = rdmsr(MSR_APIC_BASE);
        if base & (1 << 11) == 0 {
            base |= 1 << 11;
            wrmsr(MSR_APIC_BASE, base);
        }
        if base & (1 << 10) == 0 {
            base |= 1 << 10;
            wrmsr(MSR_APIC_BASE, base);
        }
        wrmsr(0x828, 0); // clear ESR
        wrmsr(X2APIC_SVR, 0x100 | SPURIOUS_VEC as u64);
        // TSC-deadline mode (deadline = 0 disarms the timer until programmed)
        wrmsr(X2APIC_LVT_TIMER, (0b10 << 17) | TIMER_VEC as u64);
        wrmsr(MSR_TSC_DEADLINE, 0);
    }
}

pub fn init(ioapic_phys: u64) {
    unsafe {
        // mask the legacy 8259s
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
        init_local();
        IOAPIC = paging::ioremap(ioapic_phys, 0x20, false);
        let n = ((ioapic_read(1) >> 16) & 0xff) + 1;
        for i in 0..n { ioapic_write(0x10 + 2 * i, 1 << 16); }
    }
}

pub fn apic_id() -> u32 { unsafe { rdmsr(X2APIC_ID) as u32 } }

/// Send an INIT IPI (assert) to `apic_id` via x2APIC ICR.
pub fn send_init_ipi(apic_id: u32) {
    unsafe { wrmsr(X2APIC_ICR, ((apic_id as u64) << 32) | (0b101 << 8) | (1 << 14)) }
}
/// Send a Startup IPI (SIPI) to `apic_id` starting at physical page `page << 12`.
pub fn send_sipi(apic_id: u32, page: u8) {
    unsafe { wrmsr(X2APIC_ICR, ((apic_id as u64) << 32) | (0b110 << 8) | (1 << 14) | page as u64) }
}
/// Send a fixed-delivery IPI of `vec` to `apic_id`.
#[inline]
pub fn send_ipi(apic_id: u32, vec: u8) {
    unsafe { wrmsr(X2APIC_ICR, ((apic_id as u64) << 32) | (1 << 14) | vec as u64) }
}
/// Send an NMI to all other CPUs (used by panic to freeze the system).
pub fn send_nmi_others() {
    // Shorthand 0b11 = all excluding self, delivery mode 0b100 = NMI, level = assert
    unsafe { wrmsr(X2APIC_ICR, (0b11 << 18) | (0b100 << 8) | (1 << 14)) }
}

unsafe fn ioapic_read(reg: u32) -> u32 {
    unsafe {
        core::ptr::write_volatile(IOAPIC as *mut u32, reg);
        core::ptr::read_volatile((IOAPIC + 0x10) as *const u32)
    }
}
unsafe fn ioapic_write(reg: u32, v: u32) {
    unsafe {
        core::ptr::write_volatile(IOAPIC as *mut u32, reg);
        core::ptr::write_volatile((IOAPIC + 0x10) as *mut u32, v);
    }
}

/// Route a legacy GSI (edge, active high) to vector IRQ_BASE+gsi on CPU 0.
pub fn route(gsi: u32) {
    unsafe {
        let dest = apic_id() as u64;
        let lo = (IRQ_BASE as u32 + gsi) as u64;
        ioapic_write(0x10 + 2 * gsi + 1, (dest << 24) as u32);
        ioapic_write(0x10 + 2 * gsi, lo as u32);
    }
}

#[inline]
pub fn eoi() { unsafe { wrmsr(X2APIC_EOI, 0) } }

pub fn set_deadline(tsc: u64) { unsafe { wrmsr(MSR_TSC_DEADLINE, tsc) } }

/// MSI/MSI-X vectors: 56..=127 (32..=55 belong to the IOAPIC's 24 GSIs).
pub const MSI_FIRST: u8 = 56;
pub const MSI_COUNT: usize = 72;
static MSI: [core::sync::atomic::AtomicUsize; MSI_COUNT] = [const { core::sync::atomic::AtomicUsize::new(0) }; MSI_COUNT];

/// Claim a free MSI vector that calls `handler` (in interrupt context, before EOI).
pub fn alloc_msi(handler: fn()) -> Option<u8> {
    use core::sync::atomic::Ordering;
    for (i, h) in MSI.iter().enumerate() {
        if h.compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Relaxed).is_ok() { return Some(MSI_FIRST + i as u8) }
    }
    None
}

/// Release a previously allocated MSI vector.
pub fn free_msi(vec: u8) {
    if vec >= MSI_FIRST && ((vec - MSI_FIRST) as usize) < MSI_COUNT {
        MSI[(vec - MSI_FIRST) as usize].store(0, core::sync::atomic::Ordering::Release);
    }
}

/// Address/data pair that delivers `vec` to this CPU (edge, fixed delivery).
pub fn msi_message(vec: u8) -> (u64, u32) { (0xFEE0_0000 | ((apic_id() as u64 & 0xff) << 12), vec as u32) }

/// Address/data pair that delivers `vec` to a specific logical `cpu_id`
/// (for SMP Stage 6 MSI-X interrupt affinity: GPU RM / multi-queue NIC).
pub fn msi_message_cpu(vec: u8, cpu_id: usize) -> (u64, u32) {
    let dest = crate::arch::smp::apic_id_of(cpu_id) as u64;
    (0xFEE0_0000 | ((dest & 0xff) << 12), vec as u32)
}

/// Mask all IOAPIC entries, legacy 8259 PICs, and disarm the local APIC timer
/// right before `kexec` enters a new kernel image.
pub fn quiesce_all() {
    unsafe {
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
        wrmsr(MSR_TSC_DEADLINE, 0);
        wrmsr(X2APIC_LVT_TIMER, (1 << 16) | TIMER_VEC as u64);
        if IOAPIC != 0 {
            let n = ((ioapic_read(1) >> 16) & 0xff) + 1;
            for i in 0..n { ioapic_write(0x10 + 2 * i, 1 << 16); }
        }
    }
}

pub fn dispatch(vec: u8) {
    match vec {
        v if v >= MSI_FIRST && (v as usize) < MSI_FIRST as usize + MSI_COUNT => {
            let h = MSI[(v - MSI_FIRST) as usize].load(core::sync::atomic::Ordering::Acquire);
            if h != 0 { (unsafe { core::mem::transmute::<usize, fn()>(h) })(); }
            eoi();
        }
        TIMER_VEC => { eoi(); crate::time::timer_irq(); }
        RESCHED_VEC => { eoi(); crate::task::sched::set_need_resched(); }
        KICK_VEC => { eoi(); }
        TLB_SHOOTDOWN_VEC => { crate::mm::vm::tlb_shootdown_ipi(); eoi(); }
        SPURIOUS_VEC => {}
        v if v == IRQ_BASE + 4 => { crate::tty::serial_irq(); eoi(); }
        _ => { eoi(); }
    }
}
