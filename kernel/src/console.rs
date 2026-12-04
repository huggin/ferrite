//! Kernel console: COM1 16550 UART (polled output).
use core::fmt::{self, Write};
use crate::arch::cpu::{inb, outb};
use crate::sync::SpinLock;

const COM1: u16 = 0x3F8;

pub fn init() {
    unsafe {
        outb(COM1 + 1, 0x00); // no interrupts yet
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1, 0x01);     // 115200
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xC7); // FIFO on, clear, 14-byte threshold
        outb(COM1 + 4, 0x0B); // DTR RTS OUT2
    }
}

#[inline]
pub fn putb(b: u8) {
    unsafe {
        while inb(COM1 + 5) & 0x20 == 0 { core::hint::spin_loop() }
        outb(COM1, b);
    }
}

/// Raw bytes, no newline translation (the tty layer does OPOST).
pub fn write_raw(buf: &[u8]) {
    let _g = LOCK.lock();
    for &b in buf { putb(b) }
    if crate::fb::fbcon_active() { crate::fb::fbcon_write(buf); }
}

pub fn rx_ready() -> bool { unsafe { inb(COM1 + 5) & 1 != 0 } }
pub fn rx_byte() -> u8 { unsafe { inb(COM1) } }
pub fn enable_rx_irq() { unsafe { outb(COM1 + 1, 0x01) } }

struct EarlyBuf { buf: [u8; 4096], len: usize, active: bool }
static LOCK: SpinLock<EarlyBuf> = SpinLock::new(EarlyBuf { buf: [0; 4096], len: 0, active: true });

/// Return early kernel boot bytes captured before `fb::init()` and stop buffering.
pub fn take_early_log() -> alloc::vec::Vec<u8> {
    let mut g = LOCK.lock();
    g.active = false;
    g.buf[..g.len].to_vec()
}

struct Con<'a>(&'a mut EarlyBuf);
impl Write for Con<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' { putb(b'\r') }
            putb(b);
        }
        if self.0.active {
            let rem = self.0.buf.len() - self.0.len;
            let n = s.len().min(rem);
            self.0.buf[self.0.len..self.0.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.0.len += n;
        }
        if crate::fb::fbcon_active() { crate::fb::fbcon_write(s.as_bytes()); }
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let mut g = LOCK.lock();
    let _ = Con(&mut g).write_fmt(args);
}
pub unsafe fn force_unlock() { unsafe { LOCK.force_unlock() } }

#[macro_export]
macro_rules! print { ($($a:tt)*) => { $crate::console::_print(format_args!($($a)*)) } }
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($a:tt)*) => { $crate::console::_print(format_args!("{}\n", format_args!($($a)*))) };
}
