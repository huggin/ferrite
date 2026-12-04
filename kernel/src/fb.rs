//! Bochs VBE (`1234:1111`, QEMU `-vga std`) linear framebuffer driver -> `/dev/fb0`,
//! plus an optional kernel framebuffer boot console (`fbcon` / `console=tty0`).
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::any::Any;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, S_IFCHR};
use crate::mm::{paging, uaccess};
use crate::sync::{Once, SpinLock};

const VBE_IOPORT_INDEX: u16 = 0x01CE;
const VBE_IOPORT_DATA: u16 = 0x01CF;
const VBE_INDEX_ID: u16 = 0;
const VBE_INDEX_XRES: u16 = 1;
const VBE_INDEX_YRES: u16 = 2;
const VBE_INDEX_BPP: u16 = 3;
const VBE_INDEX_ENABLE: u16 = 4;
const VBE_INDEX_VIRT_WIDTH: u16 = 6;
const VBE_INDEX_VIRT_HEIGHT: u16 = 7;
const VBE_INDEX_X_OFFSET: u16 = 8;
const VBE_INDEX_Y_OFFSET: u16 = 9;
const VBE_ENABLED: u16 = 0x01;
const VBE_LFB_ENABLED: u16 = 0x40;

const FB_WIDTH: u32 = 1280;
const FB_HEIGHT: u32 = 800;
const FB_BPP: u32 = 32;
const FB_STRIDE: u32 = FB_WIDTH * (FB_BPP / 8);
const FB_SIZE: usize = (FB_STRIDE as usize) * (FB_HEIGHT as usize);

const FBIOGET_VSCREENINFO: u32 = 0x4600;
const FBIOPUT_VSCREENINFO: u32 = 0x4601;
const FBIOGET_FSCREENINFO: u32 = 0x4602;
const FBIOPAN_DISPLAY: u32 = 0x4606;
const FBIOBLANK: u32 = 0x4611;

#[inline]
unsafe fn outw(port: u16, val: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") val, options(nomem, nostack, preserves_flags)) };
}
#[inline]
unsafe fn inw(port: u16) -> u16 {
    let v: u16;
    unsafe { asm!("in ax, dx", out("ax") v, in("dx") port, options(nomem, nostack, preserves_flags)) };
    v
}
unsafe fn vbe_write(idx: u16, val: u16) {
    unsafe {
        outw(VBE_IOPORT_INDEX, idx);
        outw(VBE_IOPORT_DATA, val);
    }
}
unsafe fn vbe_read(idx: u16) -> u16 {
    unsafe {
        outw(VBE_IOPORT_INDEX, idx);
        inw(VBE_IOPORT_DATA)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbBitfield { offset: u32, length: u32, msb_right: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct FbVarScreeninfo {
    xres: u32, yres: u32,
    xres_virtual: u32, yres_virtual: u32,
    xoffset: u32, yoffset: u32,
    bits_per_pixel: u32, grayscale: u32,
    red: FbBitfield, green: FbBitfield, blue: FbBitfield, transp: FbBitfield,
    nonstd: u32, activate: u32, height: u32, width: u32,
    accel_flags: u32,
    pixclock: u32, left_margin: u32, right_margin: u32,
    upper_margin: u32, lower_margin: u32, hsync_len: u32, vsync_len: u32,
    sync: u32, vmode: u32, rotate: u32, colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: u64,
    smem_len: u32,
    typ: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16, ypanstep: u16, ywrapstep: u16,
    _pad: u16,
    line_length: u32,
    _pad2: u32,
    mmio_start: u64,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
    _pad3: u16,
}

struct FbState {
    phys: u64,
    size: usize,
    va: u64,
    ino: u64,
}

static FB: Once<Arc<FbState>> = Once::new();

impl Inode for FbState {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            rdev: mkdev(29, 0),
            size: self.size as u64,
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { true }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> {
        let off = idx.checked_mul(4096)?;
        if (off as usize) < self.size {
            Some((self.phys + off, true)) // PAT write-combining
        } else {
            None
        }
    }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let off = off as usize;
        if off >= self.size { return Ok(0) }
        let n = buf.len().min(self.size - off);
        let src = unsafe { core::slice::from_raw_parts((self.va + off as u64) as *const u8, n) };
        buf.put(0, src)?;
        Ok(n)
    }
    fn write_at(&self, off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        let off = off as usize;
        if off >= self.size { return Ok(0) }
        let n = src.len().min(self.size - off);
        let dst = unsafe { core::slice::from_raw_parts_mut((self.va + off as u64) as *mut u8, n) };
        let mut tmp = [0u8; 4096];
        let mut done = 0;
        while done < n {
            let c = (n - done).min(4096);
            src.get(done, &mut tmp[..c])?;
            dst[done..done + c].copy_from_slice(&tmp[..c]);
            done += c;
        }
        Ok(n)
    }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            FBIOGET_VSCREENINFO => {
                let v = FbVarScreeninfo {
                    xres: FB_WIDTH, yres: FB_HEIGHT,
                    xres_virtual: FB_WIDTH, yres_virtual: FB_HEIGHT,
                    xoffset: 0, yoffset: 0,
                    bits_per_pixel: FB_BPP, grayscale: 0,
                    red: FbBitfield { offset: 16, length: 8, msb_right: 0 },
                    green: FbBitfield { offset: 8, length: 8, msb_right: 0 },
                    blue: FbBitfield { offset: 0, length: 8, msb_right: 0 },
                    transp: FbBitfield { offset: 24, length: 8, msb_right: 0 },
                    nonstd: 0, activate: 0, height: u32::MAX, width: u32::MAX,
                    accel_flags: 0,
                    pixclock: 0, left_margin: 0, right_margin: 0,
                    upper_margin: 0, lower_margin: 0, hsync_len: 0, vsync_len: 0,
                    sync: 0, vmode: 0, rotate: 0, colorspace: 0,
                    reserved: [0; 4],
                };
                let bytes = unsafe { core::slice::from_raw_parts(&v as *const _ as *const u8, core::mem::size_of::<FbVarScreeninfo>()) };
                uaccess::copy_to_user(arg, bytes)?;
                Ok(0)
            }
            FBIOPUT_VSCREENINFO | FBIOPAN_DISPLAY | FBIOBLANK => Ok(0),
            FBIOGET_FSCREENINFO => {
                let mut id = [0u8; 16];
                id[..9].copy_from_slice(b"bochs-vbe");
                let f = FbFixScreeninfo {
                    id,
                    smem_start: self.phys,
                    smem_len: self.size as u32,
                    typ: 0,      // FB_TYPE_PACKED_PIXELS
                    type_aux: 0,
                    visual: 2,   // FB_VISUAL_TRUECOLOR
                    xpanstep: 0, ypanstep: 0, ywrapstep: 0,
                    _pad: 0,
                    line_length: FB_STRIDE,
                    _pad2: 0,
                    mmio_start: 0, mmio_len: 0, accel: 0, capabilities: 0,
                    reserved: [0; 2], _pad3: 0,
                };
                let bytes = unsafe { core::slice::from_raw_parts(&f as *const _ as *const u8, core::mem::size_of::<FbFixScreeninfo>()) };
                uaccess::copy_to_user(arg, bytes)?;
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

// ---- Kernel framebuffer console (fbcon, activated by `fbcon` or `console=tty0`) ----
const FBC_PAD_X: usize = 16;
const FBC_PAD_Y: usize = 16;
const FBC_COLS: usize = (FB_WIDTH as usize - FBC_PAD_X * 2) / 8;   // 156
const FBC_ROWS: usize = (FB_HEIGHT as usize - FBC_PAD_Y * 2) / 16; // 48
const FBC_BG: u32 = 0x0011_111b;
const FBC_FG: u32 = 0x00cd_d6f4;

static FBCON_ACTIVE: AtomicBool = AtomicBool::new(false);
static FBCON: SpinLock<Option<Box<FbCon>>> = SpinLock::new(None);

struct FbCon {
    va: u64,
    col: usize,
    row: usize,
    fg: u32,
    esc: u8, // 0=normal, 1=saw ESC, 2=in CSI
    csi_num: u32,
    cells: [[(u8, u32); FBC_COLS]; FBC_ROWS],
}

impl FbCon {
    fn new(va: u64) -> Box<Self> {
        let c = Box::new(Self {
            va, col: 0, row: 0, fg: FBC_FG, esc: 0, csi_num: 0,
            cells: [[(b' ', FBC_FG); FBC_COLS]; FBC_ROWS],
        });
        c.clear_vram();
        c
    }
    fn clear_vram(&self) {
        let px = unsafe { core::slice::from_raw_parts_mut(self.va as *mut u32, (FB_WIDTH * FB_HEIGHT) as usize) };
        px.fill(FBC_BG);
    }
    #[inline]
    fn draw_cell(&self, row: usize, col: usize, ch: u8, fg: u32) {
        let glyph = if (0x20..=0x7e).contains(&ch) {
            &crate::fb_font::FONT_8X16[(ch - 0x20) as usize]
        } else {
            &crate::fb_font::FONT_8X16[0]
        };
        let x0 = FBC_PAD_X + col * 8;
        let y0 = FBC_PAD_Y + row * 16;
        let stride = FB_WIDTH as usize;
        let base = self.va as *mut u32;
        for gy in 0..16 {
            let bits = glyph[gy];
            let dst = unsafe { base.add((y0 + gy) * stride + x0) };
            for gx in 0..8 {
                let px = if (bits & (0x80 >> gx)) != 0 { fg } else { FBC_BG };
                unsafe { dst.add(gx).write(px) };
            }
        }
    }
    fn scroll_up(&mut self) {
        for r in 0..FBC_ROWS - 1 {
            self.cells[r] = self.cells[r + 1];
        }
        self.cells[FBC_ROWS - 1] = [(b' ', FBC_FG); FBC_COLS];
        for r in 0..FBC_ROWS {
            for c in 0..FBC_COLS {
                let (ch, fg) = self.cells[r][c];
                self.draw_cell(r, c, ch, fg);
            }
        }
    }
    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < FBC_ROWS {
            self.row += 1;
        } else {
            self.scroll_up();
        }
    }
    fn apply_sgr(&mut self, code: u32) {
        self.fg = match code {
            0 => FBC_FG,
            30 => 0x0045_475a,
            31 => 0x00f3_8ba8,
            32 => 0x00a6_e3a1,
            33 => 0x00f9_e2af,
            34 => 0x0089_b4fa,
            35 => 0x00f5_c2e7,
            36 => 0x0094_e2d5,
            37 => FBC_FG,
            90..=97 => 0x0089_b4fa,
            _ => self.fg,
        };
    }
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.esc == 1 {
                self.esc = if b == b'[' { self.csi_num = 0; 2 } else { 0 };
                continue;
            }
            if self.esc == 2 {
                if b.is_ascii_digit() {
                    self.csi_num = self.csi_num.saturating_mul(10) + (b - b'0') as u32;
                } else if b == b';' {
                    self.apply_sgr(self.csi_num);
                    self.csi_num = 0;
                } else {
                    if b == b'm' { self.apply_sgr(self.csi_num); }
                    self.esc = 0;
                }
                continue;
            }
            match b {
                0x1b => { self.esc = 1; }
                b'\r' => { self.col = 0; }
                b'\n' => { self.newline(); }
                b'\t' => {
                    let next = (self.col + 8) & !7;
                    self.col = next.min(FBC_COLS - 1);
                }
                0x08 => { self.col = self.col.saturating_sub(1); }
                0x20..=0x7e => {
                    if self.col >= FBC_COLS { self.newline(); }
                    self.cells[self.row][self.col] = (b, self.fg);
                    self.draw_cell(self.row, self.col, b, self.fg);
                    self.col += 1;
                }
                _ => {}
            }
        }
    }
}

#[inline]
pub fn fbcon_active() -> bool { FBCON_ACTIVE.load(Ordering::Relaxed) }

pub fn fbcon_write(bytes: &[u8]) {
    if let Some(con) = FBCON.lock().as_mut() {
        con.write_bytes(bytes);
    }
}

fn open_fb(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if (rdev & 0xff) == 0 {
        // Userspace taking over /dev/fb0 (e.g., Wayland/wl-fb): pause kernel fbcon.
        FBCON_ACTIVE.store(false, Ordering::Release);
        Ok(FB.get().clone() as Arc<dyn Inode>)
    } else {
        Err(ENXIO)
    }
}

pub fn init(cmdline: &str) {
    let early = crate::console::take_early_log();
    let Some(dev) = crate::pci::devices().iter().find(|d| d.vendor == 0x1234 && d.device == 0x1111) else {
        return;
    };
    let bar0 = &dev.bars[0];
    if !bar0.mmio || bar0.addr == 0 || (bar0.size as usize) < FB_SIZE {
        return;
    }
    let id = unsafe { vbe_read(VBE_INDEX_ID) };
    if id < 0xB0C0 {
        return;
    }
    dev.enable();
    unsafe {
        vbe_write(VBE_INDEX_ENABLE, 0);
        vbe_write(VBE_INDEX_XRES, FB_WIDTH as u16);
        vbe_write(VBE_INDEX_YRES, FB_HEIGHT as u16);
        vbe_write(VBE_INDEX_BPP, FB_BPP as u16);
        vbe_write(VBE_INDEX_VIRT_WIDTH, FB_WIDTH as u16);
        vbe_write(VBE_INDEX_VIRT_HEIGHT, FB_HEIGHT as u16);
        vbe_write(VBE_INDEX_X_OFFSET, 0);
        vbe_write(VBE_INDEX_Y_OFFSET, 0);
        vbe_write(VBE_INDEX_ENABLE, VBE_ENABLED | VBE_LFB_ENABLED);
    }
    let va = paging::ioremap(bar0.addr, FB_SIZE as u64, true);
    let enable_con = cmdline.split(' ').any(|a| a == "fbcon" || a == "console=tty0");
    if enable_con {
        let mut con = FbCon::new(va);
        con.write_bytes(b"\x1b[36m=== Ferrite OS (Rust x86_64) - Linear Framebuffer Console ===\x1b[0m\n");
        con.write_bytes(&early);
        *FBCON.lock() = Some(con);
        FBCON_ACTIVE.store(true, Ordering::Release);
    } else {
        let px = unsafe { core::slice::from_raw_parts_mut(va as *mut u32, (FB_WIDTH * FB_HEIGHT) as usize) };
        px.fill(FBC_BG);
    }

    FB.set(Arc::new(FbState {
        phys: bar0.addr,
        size: FB_SIZE,
        va,
        ino: fs::alloc_ino(),
    }));
    fs::dev::register_chrdev(29, "fb", open_fb);
    let _ = fs::dev::mknod(b"fb0", S_IFCHR | 0o666, mkdev(29, 0));
    crate::println!("fb0: bochs-vbe {}x{}x{} at {:#x} ({} MiB)", FB_WIDTH, FB_HEIGHT, FB_BPP, bar0.addr, FB_SIZE >> 20);
}
