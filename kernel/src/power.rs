//! Power off / reboot. Under QEMU, isa-debug-exit carries the status out.
use crate::arch::cpu;
pub fn poweroff(code: i32) -> ! {
    cpu::irq_disable();
    unsafe {
        // isa-debug-exit (QEMU): exit status = (code << 1) | 1
        cpu::outl(0xf4, code as u32);
        // ACPI PM1a (QEMU q35 / piix4)
        cpu::outw(0x604, 0x2000);
        cpu::outw(0xB004, 0x2000);
    }
    loop { cpu::halt() }
}
pub fn reboot() -> ! {
    unsafe { cpu::outb(0xcf9, 0x06); cpu::outb(0x64, 0xfe); }
    loop { cpu::halt() }
}
