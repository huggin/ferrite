//! x2APIC (local), IOAPIC (device IRQs), TSC-deadline timer.
use crate::arch::cpu::*;
use crate::mm::paging;

pub const TIMER_VEC: u8 = 240;
pub const SPURIOUS_VEC: u8 = 255;
pub const IRQ_BASE: u8 = 32;

const X2APIC_EOI: u32 = 0x80B;
const X2APIC_SVR: u32 = 0x80F;
const X2APIC_LVT_TIMER: u32 = 0x832;
const X2APIC_ID: u32 = 0x802;

static mut IOAPIC: u64 = 0;

pub fn init(ioapic_phys: u64) {
    unsafe {
        // mask the legacy 8259s
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
        let base = rdmsr(MSR_APIC_BASE);
        wrmsr(MSR_APIC_BASE, base | (1 << 11) | (1 << 10));
        wrmsr(X2APIC_SVR, 0x100 | SPURIOUS_VEC as u64);
        // TSC-deadline mode
        wrmsr(X2APIC_LVT_TIMER, (0b10 << 17) | TIMER_VEC as u64);
        IOAPIC = paging::ioremap(ioapic_phys, 0x20, false);
        let n = ((ioapic_read(1) >> 16) & 0xff) + 1;
        for i in 0..n { ioapic_write(0x10 + 2 * i, 1 << 16); }
    }
}

pub fn apic_id() -> u32 { unsafe { rdmsr(X2APIC_ID) as u32 } }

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

pub fn dispatch(vec: u8) {
    match vec {
        TIMER_VEC => { eoi(); crate::time::timer_irq(); }
        SPURIOUS_VEC => {}
        v if v == IRQ_BASE + 4 => { crate::tty::serial_irq(); eoi(); }
        _ => { eoi(); }
    }
}
