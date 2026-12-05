//! Kernel console: COM1 16550 UART (probed safely for bare metal), early boot
//! log capture for `fbcon`, port 0x80 POST checkpoints, and a warm-reset
//! persistent RAM log ring at physical 0x80000 (512 KiB..576 KiB).
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::cpu::{inb, outb};
use crate::sync::SpinLock;

const COM1: u16 = 0x3F8;
static COM1_PRESENT: AtomicBool = AtomicBool::new(true);

/// Write a POST checkpoint byte to I/O port 0x80 (useful on bare-metal motherboards).
#[inline]
pub fn port80(code: u8) {
    unsafe { outb(0x80, code); }
}

pub fn init() {
    unsafe {
        // Probe 16550 scratch register (0x3FF) so missing/disabled UARTs on bare metal never hang.
        outb(COM1 + 7, 0xA5);
        let probe = inb(COM1 + 7);
        let lsr = inb(COM1 + 5);
        if probe != 0xA5 || lsr == 0xFF {
            COM1_PRESENT.store(false, Ordering::Relaxed);
            return;
        }
        outb(COM1 + 1, 0x00); // no interrupts yet
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1, 0x01);     // 115200
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8N1
        outb(COM1 + 2, 0xC7); // FIFO on, clear, 14-byte threshold
        outb(COM1 + 4, 0x0B); // DTR RTS OUT2
    }
    COM1_PRESENT.store(true, Ordering::Relaxed);
}

#[inline]
pub fn putb(b: u8) {
    if !COM1_PRESENT.load(Ordering::Relaxed) { return }
    unsafe {
        let mut spins = 0u32;
        while inb(COM1 + 5) & 0x20 == 0 {
            spins += 1;
            if spins > 8192 { return }
            core::hint::spin_loop();
        }
        outb(COM1, b);
    }
}

// ---- Warm-reset persistent RAM log ring (physical 0x80000, 64 KiB) ----
// Sits in conventional RAM (< 0x9E000 EBDA, > 0x8000 AP trampoline), reserved by bootinfo.
const RING_PA: u64 = 0x0008_0000;
const RING_MAGIC: u64 = 0x4645_5252_4954_4532; // "FERRITE2"
const RING_DATA_LEN: usize = 65536 - 24;

#[repr(C)]
struct RamLogRing {
    magic: u64,
    write_pos: u32,
    total_len: u32,
    panicked: u32,
    _pad: u32,
    data: [u8; RING_DATA_LEN],
}

static RING_READY: AtomicBool = AtomicBool::new(false);

fn ring_ptr() -> *mut RamLogRing {
    crate::mm::p2v(RING_PA) as *mut RamLogRing
}

/// Inspect the warm-reset RAM log ring: if a previous boot panicked, return the
/// trailing bytes to display on `fbcon`, then reset the ring for this boot.
pub fn init_ram_ring() -> alloc::vec::Vec<u8> {
    let mut prev = alloc::vec::Vec::new();
    unsafe {
        let r = &mut *ring_ptr();
        if r.magic == RING_MAGIC && r.panicked != 0 && r.total_len > 0 {
            let valid = (r.total_len as usize).min(RING_DATA_LEN);
            let show = valid.min(2048);
            let end = (r.write_pos as usize) % RING_DATA_LEN;
            let start = (end + RING_DATA_LEN - show) % RING_DATA_LEN;
            prev.reserve(show);
            for i in 0..show {
                prev.push(r.data[(start + i) % RING_DATA_LEN]);
            }
        }
        r.magic = RING_MAGIC;
        r.write_pos = 0;
        r.total_len = 0;
        r.panicked = 0;
    }
    RING_READY.store(true, Ordering::Release);
    prev
}

fn ring_append(bytes: &[u8]) {
    if !RING_READY.load(Ordering::Acquire) { return }
    unsafe {
        let r = &mut *ring_ptr();
        let mut pos = (r.write_pos as usize) % RING_DATA_LEN;
        for &b in bytes {
            r.data[pos] = b;
            pos += 1;
            if pos == RING_DATA_LEN { pos = 0; }
        }
        r.write_pos = pos as u32;
        r.total_len = r.total_len.saturating_add(bytes.len() as u32);
    }
}

pub fn mark_ram_ring_panic() {
    if !RING_READY.load(Ordering::Acquire) { return }
    unsafe { (*ring_ptr()).panicked = 1; }
}

/// Snapshot the kernel log ring for `/proc/kmsg` and boot telemetry dumps.
pub fn kmsg_snapshot() -> alloc::vec::Vec<u8> {
    if !RING_READY.load(Ordering::Acquire) { return alloc::vec::Vec::new(); }
    let _g = LOCK.lock();
    let mut out = alloc::vec::Vec::new();
    unsafe {
        let r = &*ring_ptr();
        if r.magic != RING_MAGIC || r.total_len == 0 { return out; }
        let valid = (r.total_len as usize).min(RING_DATA_LEN);
        let end = (r.write_pos as usize) % RING_DATA_LEN;
        let start = (end + RING_DATA_LEN - valid) % RING_DATA_LEN;
        out.reserve(valid);
        for i in 0..valid {
            out.push(r.data[(start + i) % RING_DATA_LEN]);
        }
    }
    out
}

/// Raw bytes, no newline translation (the tty layer does OPOST).
pub fn write_raw(buf: &[u8]) {
    let _g = LOCK.lock();
    for &b in buf { putb(b) }
    if crate::fb::fbcon_active() { crate::fb::fbcon_write(buf); }
}

pub fn rx_ready() -> bool {
    COM1_PRESENT.load(Ordering::Relaxed) && unsafe { inb(COM1 + 5) & 1 != 0 }
}
pub fn rx_byte() -> u8 { unsafe { inb(COM1) } }
pub fn enable_rx_irq() {
    if COM1_PRESENT.load(Ordering::Relaxed) {
        unsafe { outb(COM1 + 1, 0x01) }
    }
}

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
        let fb_on = crate::fb::fbcon_active();
        let mut start = 0usize;
        let bytes = s.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                putb(b'\r');
                putb(b'\n');
                if self.0.active {
                    let chunk = &bytes[start..i];
                    let rem = self.0.buf.len() - self.0.len;
                    let n = chunk.len().min(rem);
                    self.0.buf[self.0.len..self.0.len + n].copy_from_slice(&chunk[..n]);
                    self.0.len += n;
                    if self.0.len + 2 <= self.0.buf.len() {
                        self.0.buf[self.0.len] = b'\r';
                        self.0.buf[self.0.len + 1] = b'\n';
                        self.0.len += 2;
                    }
                }
                if fb_on {
                    crate::fb::fbcon_write(&bytes[start..i]);
                    crate::fb::fbcon_write(b"\r\n");
                }
                start = i + 1;
            } else {
                putb(b);
            }
        }
        if start < bytes.len() {
            let tail = &bytes[start..];
            if self.0.active {
                let rem = self.0.buf.len() - self.0.len;
                let n = tail.len().min(rem);
                self.0.buf[self.0.len..self.0.len + n].copy_from_slice(&tail[..n]);
                self.0.len += n;
            }
            if fb_on { crate::fb::fbcon_write(tail); }
        }
        ring_append(bytes);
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
