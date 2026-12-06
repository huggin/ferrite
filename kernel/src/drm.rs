//! DRM/KMS on the firmware framebuffer (`/dev/dri/card0`, char major 226),
//! what Linux's `simpledrm` offers: one CRTC, primary plane, encoder and
//! connector with the boot mode, dumb buffers, PRIME export/import, the legacy
//! modeset/page-flip ioctls and flip-complete events at 60 Hz. A flip copies
//! the buffer into the framebuffer. Compositors (wlroots, Smithay) drive it
//! like any KMS device; a GPU driver's display engine can later take its place.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, Stat, POLLIN, POLLRDNORM, S_IFCHR, S_IFREG};
use crate::mm::{frame, page_ptr, uaccess};
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};

const MAJOR: u64 = 226;
// object ids
const PLANE: u32 = 31;
const CRTC: u32 = 32;
const ENCODER: u32 = 33;
const CONNECTOR: u32 = 34;
const OBJ_CRTC: u32 = 0xcccc_cccc;
const OBJ_CONNECTOR: u32 = 0xc0c0_c0c0;
const OBJ_ENCODER: u32 = 0xe0e0_e0e0;
const OBJ_PLANE: u32 = 0xeeee_eeee;
// properties: (id, name, flags, enum names or range)
const P_TYPE: u32 = 1;
const P_DPMS: u32 = 2;
const P_EDID: u32 = 3;
const P_LINK: u32 = 4;
const P_NONDESKTOP: u32 = 5;
const RANGE: u32 = 1 << 1;
const IMMUTABLE: u32 = 1 << 2;
const ENUM: u32 = 1 << 3;
const BLOB: u32 = 1 << 4;
struct Prop { id: u32, name: &'static str, flags: u32, enums: &'static [&'static str] }
const PROPS: [Prop; 5] = [
    Prop { id: P_TYPE, name: "type", flags: ENUM | IMMUTABLE, enums: &["Overlay", "Primary", "Cursor"] },
    Prop { id: P_DPMS, name: "DPMS", flags: ENUM, enums: &["On", "Standby", "Suspend", "Off"] },
    Prop { id: P_EDID, name: "EDID", flags: BLOB | IMMUTABLE, enums: &[] },
    Prop { id: P_LINK, name: "link-status", flags: ENUM, enums: &["Good", "Bad"] },
    Prop { id: P_NONDESKTOP, name: "non-desktop", flags: RANGE | IMMUTABLE, enums: &[] },
];
const XR24: u32 = 0x3432_5258;
const AR24: u32 = 0x3432_5241;
const FRAME_NS: u64 = 16_666_667; // 60 Hz

/// A dumb buffer: zeroed pages, mapped by user space and copied out on flip.
struct Bo { pages: Vec<usize>, size: usize, id: u64 }
impl Bo {
    fn new(size: usize) -> KResult<Arc<Bo>> {
        let mut pages = Vec::with_capacity(size.div_ceil(4096));
        for _ in 0..size.div_ceil(4096) {
            match frame::alloc_zeroed() { Some(p) => pages.push(p), None => { pages.into_iter().for_each(frame::put); return Err(ENOMEM) } }
        }
        static ID: AtomicU64 = AtomicU64::new(1);
        Ok(Arc::new(Bo { pages, size, id: ID.fetch_add(1, Ordering::Relaxed) }))
    }
    fn page(&self, idx: u64) -> KResult<usize> {
        let p = *self.pages.get(idx as usize).ok_or(EFAULT)?;
        frame::get(p);
        Ok(p)
    }
    /// Copy `len` bytes at byte offset `off` (may cross pages) to `dst`.
    unsafe fn copy_out(&self, mut off: usize, dst: *mut u8, len: usize) {
        let mut done = 0;
        while done < len {
            let (pg, po) = (off / 4096, off % 4096);
            let n = (4096 - po).min(len - done);
            unsafe { core::ptr::copy_nonoverlapping(page_ptr(self.pages[pg]).add(po), dst.add(done), n) };
            done += n;
            off += n;
        }
    }
}
impl Drop for Bo {
    fn drop(&mut self) { self.pages.iter().for_each(|&p| frame::put(p)) }
}

struct Fb { id: u32, bo: Arc<Bo>, w: u32, h: u32, pitch: u32, offset: u32, owner: u64 }

struct Kms {
    fbs: BTreeMap<u32, Arc<Fb>>,
    next_fb: u32,
    scanout: Option<Arc<Fb>>,
    active: bool,
    flip_pending: bool,
    dpms: u64,
    blobs: BTreeMap<u32, Vec<u8>>,
    next_blob: u32,
    magics: BTreeMap<u32, u64>, // magic -> file ino
}
struct Dev { w: u32, h: u32, master: AtomicU64, kms: SpinLock<Kms> }
static DEV: crate::sync::Once<Dev> = crate::sync::Once::new();

/// Flip-complete events of one open file; the vblank timer holds it weakly.
struct EventQ { q: SpinLock<VecDeque<[u8; 32]>>, wq: WaitQueue }

struct DrmFile {
    ino: u64,
    handles: SpinLock<BTreeMap<u32, Arc<Bo>>>,
    next_handle: AtomicU32,
    ev: Arc<EventQ>,
}

fn dev() -> &'static Dev { DEV.get() }

fn mode_info(w: u32, h: u32) -> [u8; 68] {
    let mut m = [0u8; 68];
    let clock = (w as u64 * h as u64 * 60 / 1000) as u32;
    put32(&mut m, 0, clock);
    for (i, v) in [w, w, w, w, 0, h, h, h, h, 0].iter().enumerate() {
        m[4 + i * 2..6 + i * 2].copy_from_slice(&(*v as u16).to_ne_bytes());
    }
    put32(&mut m, 24, 60);
    put32(&mut m, 32, (1 << 3) | (1 << 6)); // PREFERRED | DRIVER
    let name = format!("{}x{}", w, h);
    m[36..36 + name.len().min(31)].copy_from_slice(&name.as_bytes()[..name.len().min(31)]);
    m
}

fn g32(b: &[u8], o: usize) -> u32 { u32::from_ne_bytes(b[o..o + 4].try_into().unwrap()) }
fn g64(b: &[u8], o: usize) -> u64 { u64::from_ne_bytes(b[o..o + 8].try_into().unwrap()) }
fn put32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_ne_bytes()) }
fn put64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_ne_bytes()) }

/// Copy an id list to user space if the caller made room; always report the count.
fn put_ids(b: &mut [u8], ptr_off: usize, count_off: usize, ids: &[u32]) -> KResult<()> {
    if g32(b, count_off) as usize >= ids.len() && !ids.is_empty() {
        let bytes: Vec<u8> = ids.iter().flat_map(|v| v.to_ne_bytes()).collect();
        uaccess::copy_to_user(g64(b, ptr_off), &bytes)?;
    }
    put32(b, count_off, ids.len() as u32);
    Ok(())
}

fn obj_props(obj: u32) -> KResult<Vec<(u32, u64)>> {
    let k = dev().kms.lock();
    Ok(match obj {
        PLANE => alloc::vec![(P_TYPE, 1)],
        CONNECTOR => alloc::vec![(P_DPMS, k.dpms), (P_EDID, 0), (P_LINK, 0), (P_NONDESKTOP, 0)],
        CRTC | ENCODER => Vec::new(),
        _ => return Err(ENOENT),
    })
}

/// Copy `fb` into the framebuffer (the whole visible rectangle).
fn present(fb: &Fb) {
    let Some((va, sw, sh, stride)) = crate::fb::scanout() else { return };
    let (w, h) = (fb.w.min(sw) as usize, fb.h.min(sh) as usize);
    for y in 0..h {
        // add_fb checked that every row lies inside the buffer
        unsafe { fb.bo.copy_out(fb.offset as usize + y * fb.pitch as usize, (va + (y * stride as usize) as u64) as *mut u8, w * 4) };
    }
}

impl DrmFile {
    fn is_master(&self) -> bool { dev().master.load(Ordering::Acquire) == self.ino }
    fn bo(&self, h: u32) -> KResult<Arc<Bo>> { self.handles.lock().get(&h).cloned().ok_or(ENOENT) }
    fn add_handle(&self, bo: Arc<Bo>) -> u32 {
        let mut hs = self.handles.lock();
        if let Some((&h, _)) = hs.iter().find(|(_, b)| Arc::ptr_eq(b, &bo)) { return h }
        let h = self.next_handle.fetch_add(1, Ordering::Relaxed);
        hs.insert(h, bo);
        h
    }
    fn add_fb(&self, w: u32, h: u32, format: u32, handle: u32, pitch: u32, offset: u32) -> KResult<u32> {
        if format != XR24 && format != AR24 { return Err(EINVAL) }
        let bo = self.bo(handle)?;
        let (w64, h64, pitch64) = (w as u64, h as u64, pitch as u64);
        if w == 0 || h == 0 || w > 8192 || h > 8192 || pitch64 < w64 * 4 || offset as u64 + pitch64 * (h64 - 1) + w64 * 4 > bo.size as u64 { return Err(EINVAL) }
        let mut k = dev().kms.lock();
        k.next_fb += 1;
        let id = k.next_fb;
        k.fbs.insert(id, Arc::new(Fb { id, bo, w, h, pitch, offset, owner: self.ino }));
        Ok(id)
    }
    fn rm_fb(&self, id: u32) -> KResult<()> {
        let mut k = dev().kms.lock();
        match k.fbs.get(&id) { Some(f) if f.owner == self.ino => {}, Some(_) => return Err(EPERM), None => return Err(ENOENT) }
        k.fbs.remove(&id);
        Ok(())
    }
    /// Queue a flip-complete event for the next 60 Hz tick.
    fn queue_flip_event(&self, user_data: u64) {
        let now = crate::time::now();
        let at = (now / FRAME_NS + 1) * FRAME_NS;
        let q = Arc::downgrade(&self.ev);
        crate::time::add_timer(at, alloc::boxed::Box::new(move || {
            dev().kms.lock().flip_pending = false;
            let Some(q) = Weak::upgrade(&q) else { return };
            let mut e = [0u8; 32];
            put32(&mut e, 0, 2); // DRM_EVENT_FLIP_COMPLETE
            put32(&mut e, 4, 32);
            put64(&mut e, 8, user_data);
            put32(&mut e, 16, (at / 1_000_000_000) as u32);
            put32(&mut e, 20, ((at % 1_000_000_000) / 1000) as u32);
            put32(&mut e, 24, (at / FRAME_NS) as u32);
            put32(&mut e, 28, CRTC);
            q.q.lock().push_back(e);
            q.wq.wake_all();
        }));
    }

    fn mode_ioctl(&self, f: &File, nr: u32, b: &mut [u8]) -> KResult<i64> {
        let d = dev();
        match nr {
            0xA0 => { // GETRESOURCES
                let fbs: Vec<u32> = d.kms.lock().fbs.values().filter(|x| x.owner == self.ino).map(|x| x.id).collect();
                put_ids(b, 0, 32, &fbs)?;
                put_ids(b, 8, 36, &[CRTC])?;
                put_ids(b, 16, 40, &[CONNECTOR])?;
                put_ids(b, 24, 44, &[ENCODER])?;
                for (o, v) in [(48, 1), (52, 8192), (56, 1), (60, 8192)] { put32(b, o, v) }
            }
            0xA1 => { // GETCRTC
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let k = d.kms.lock();
                put32(b, 16, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                put32(b, 20, 0); put32(b, 24, 0); put32(b, 28, 0);
                put32(b, 32, k.active as u32);
                b[36..104].copy_from_slice(&if k.active { mode_info(d.w, d.h) } else { [0; 68] });
            }
            0xA2 => { // SETCRTC
                if !self.is_master() { return Err(EACCES) }
                if g32(b, 12) != CRTC { return Err(ENOENT) }
                let fb_id = g32(b, 16);
                if g32(b, 32) == 0 {
                    let mut k = d.kms.lock();
                    k.active = false;
                    k.scanout = None;
                    return Ok(0);
                }
                let mode = &b[36..104];
                if u16::from_ne_bytes([mode[4], mode[5]]) as u32 != d.w || u16::from_ne_bytes([mode[14], mode[15]]) as u32 != d.h { return Err(EINVAL) }
                let fb = {
                    let mut k = d.kms.lock();
                    let fb = if fb_id == u32::MAX { k.scanout.clone().ok_or(EINVAL)? } else { k.fbs.get(&fb_id).cloned().ok_or(ENOENT)? };
                    k.scanout = Some(fb.clone());
                    k.active = true;
                    fb
                };
                crate::fb::fbcon_set_text(false);
                present(&fb);
            }
            0xA3 | 0xBB => { // CURSOR / CURSOR2: no cursor plane; "off" and moves are no-ops
                if g32(b, 4) != CRTC { return Err(ENOENT) }
                if g32(b, 0) & 1 != 0 && g32(b, 24) != 0 { return Err(ENXIO) }
            }
            0xA6 => { // GETENCODER
                if g32(b, 0) != ENCODER { return Err(ENOENT) }
                put32(b, 4, 0); // DRM_MODE_ENCODER_NONE
                put32(b, 8, if d.kms.lock().active { CRTC } else { 0 });
                put32(b, 12, 1);
                put32(b, 16, 0);
            }
            0xA7 => { // GETCONNECTOR
                if g32(b, 48) != CONNECTOR { return Err(ENOENT) }
                put_ids(b, 0, 40, &[ENCODER])?;
                if g32(b, 32) >= 1 { uaccess::copy_to_user(g64(b, 8), &mode_info(d.w, d.h))?; }
                put32(b, 32, 1);
                let props = obj_props(CONNECTOR)?;
                if g32(b, 36) as usize >= props.len() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 16), &ids)?;
                    uaccess::copy_to_user(g64(b, 24), &vals)?;
                }
                put32(b, 36, props.len() as u32);
                put32(b, 44, ENCODER);
                put32(b, 52, 0); // DRM_MODE_CONNECTOR_Unknown, as simpledrm
                put32(b, 56, 1);
                put32(b, 60, 1); // connected
                put32(b, 64, 0); put32(b, 68, 0);
                put32(b, 72, 1); // subpixel unknown
            }
            0xAA => { // GETPROPERTY
                let p = PROPS.iter().find(|p| p.id == g32(b, 16)).ok_or(ENOENT)?;
                put32(b, 20, p.flags);
                b[24..56].fill(0);
                b[24..24 + p.name.len()].copy_from_slice(p.name.as_bytes());
                let values: Vec<u64> = if p.flags & RANGE != 0 { alloc::vec![0, 1] } else { (0..p.enums.len() as u64).collect() };
                if g32(b, 56) as usize >= values.len() && !values.is_empty() {
                    let v: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &v)?;
                }
                if p.flags & ENUM != 0 && g32(b, 60) as usize >= p.enums.len() {
                    let mut v = alloc::vec![0u8; 40 * p.enums.len()];
                    for (i, e) in p.enums.iter().enumerate() {
                        put64(&mut v, i * 40, i as u64);
                        v[i * 40 + 8..i * 40 + 8 + e.len()].copy_from_slice(e.as_bytes());
                    }
                    uaccess::copy_to_user(g64(b, 8), &v)?;
                }
                put32(b, 56, values.len() as u32);
                put32(b, 60, if p.flags & ENUM != 0 { p.enums.len() as u32 } else { 0 });
            }
            0xAB | 0xBA => { // SETPROPERTY (connector) / OBJ_SETPROPERTY
                let (val, prop, obj) = (g64(b, 0), g32(b, 8), g32(b, 12)); // same layout up to obj_type
                if !self.is_master() { return Err(EACCES) }
                if obj != CONNECTOR || prop != P_DPMS || val > 3 { return Err(EINVAL) }
                d.kms.lock().dpms = val;
            }
            0xAC => { // GETPROPBLOB
                let k = d.kms.lock();
                let blob = k.blobs.get(&g32(b, 0)).ok_or(ENOENT)?.clone();
                drop(k);
                if g32(b, 4) as usize >= blob.len() { uaccess::copy_to_user(g64(b, 8), &blob)?; }
                put32(b, 4, blob.len() as u32);
            }
            0xAD => { // GETFB
                let fb = d.kms.lock().fbs.get(&g32(b, 0)).cloned().ok_or(ENOENT)?;
                for (o, v) in [(4, fb.w), (8, fb.h), (12, fb.pitch), (16, 32), (20, 24), (24, 0)] { put32(b, o, v) }
            }
            0xAE => { // ADDFB
                let fmt = match (g32(b, 16), g32(b, 20)) { (32, 24) => XR24, (32, 32) => AR24, _ => return Err(EINVAL) };
                let id = self.add_fb(g32(b, 4), g32(b, 8), fmt, g32(b, 24), g32(b, 12), 0)?;
                put32(b, 0, id);
            }
            0xAF => self.rm_fb(g32(b, 0))?, // RMFB
            0xD0 => self.rm_fb(g32(b, 0))?, // CLOSEFB
            0xB0 => { // PAGE_FLIP
                if !self.is_master() { return Err(EACCES) }
                let (crtc, fb_id, flags, user_data) = (g32(b, 0), g32(b, 4), g32(b, 8), g64(b, 16));
                if crtc != CRTC { return Err(ENOENT) }
                if flags & !1 != 0 { return Err(EINVAL) }
                let fb = {
                    let mut k = d.kms.lock();
                    if !k.active { return Err(EINVAL) }
                    if k.flip_pending { return Err(EBUSY) }
                    let fb = k.fbs.get(&fb_id).cloned().ok_or(ENOENT)?;
                    k.scanout = Some(fb.clone());
                    k.flip_pending = flags & 1 != 0;
                    fb
                };
                present(&fb);
                if flags & 1 != 0 { self.queue_flip_event(user_data) }
            }
            0xB1 => { // DIRTYFB
                let k = d.kms.lock();
                let fb = k.scanout.clone().filter(|s| s.id == g32(b, 0) && k.active);
                drop(k);
                if let Some(fb) = fb { present(&fb) }
            }
            0xB2 => { // CREATE_DUMB
                let (h, w, bpp) = (g32(b, 0), g32(b, 4), g32(b, 8));
                if w == 0 || h == 0 || w > 8192 || h > 8192 || bpp == 0 || bpp > 32 { return Err(EINVAL) }
                let pitch = (w * bpp.div_ceil(8)).next_multiple_of(64);
                let size = (pitch as usize * h as usize).next_multiple_of(4096);
                let handle = self.add_handle(Bo::new(size)?);
                put32(b, 16, handle);
                put32(b, 20, pitch);
                put64(b, 24, size as u64);
            }
            0xB3 => { put64(b, 8, self.bo(g32(b, 0))?.id << 32) } // MAP_DUMB: a fake mmap offset
            0xB4 | 0x09 => { self.handles.lock().remove(&g32(b, 0)).ok_or(EINVAL)?; } // DESTROY_DUMB / GEM_CLOSE
            0xB5 => put_ids(b, 0, 8, &[PLANE])?, // GETPLANERESOURCES
            0xB6 => { // GETPLANE
                if g32(b, 0) != PLANE { return Err(ENOENT) }
                let k = d.kms.lock();
                put32(b, 4, if k.active { CRTC } else { 0 });
                put32(b, 8, k.scanout.as_ref().filter(|_| k.active).map(|x| x.id).unwrap_or(0));
                drop(k);
                put32(b, 12, 1);
                put32(b, 16, 0);
                put_ids(b, 24, 20, &[XR24, AR24])?;
            }
            0xB8 => { // ADDFB2
                if g32(b, 16) & 2 != 0 && g64(b, 72) != 0 { return Err(EINVAL) } // modifiers: LINEAR only
                if g32(b, 24) != 0 { return Err(EINVAL) } // single plane
                let id = self.add_fb(g32(b, 4), g32(b, 8), g32(b, 12), g32(b, 20), g32(b, 36), g32(b, 52))?;
                put32(b, 0, id);
            }
            0xB9 => { // OBJ_GETPROPERTIES
                let (obj, ty) = (g32(b, 20), g32(b, 24));
                let want = match obj { PLANE => OBJ_PLANE, CRTC => OBJ_CRTC, CONNECTOR => OBJ_CONNECTOR, ENCODER => OBJ_ENCODER, _ => return Err(ENOENT) };
                if ty != 0 && ty != want { return Err(ENOENT) }
                let props = obj_props(obj)?;
                if g32(b, 16) as usize >= props.len() && !props.is_empty() {
                    let ids: Vec<u8> = props.iter().flat_map(|p| p.0.to_ne_bytes()).collect();
                    let vals: Vec<u8> = props.iter().flat_map(|p| p.1.to_ne_bytes()).collect();
                    uaccess::copy_to_user(g64(b, 0), &ids)?;
                    uaccess::copy_to_user(g64(b, 8), &vals)?;
                }
                put32(b, 16, props.len() as u32);
            }
            0xBD => { // CREATEPROPBLOB
                let len = g32(b, 8) as usize;
                if len == 0 || len > 65536 { return Err(EINVAL) }
                let mut data = alloc::vec![0u8; len];
                uaccess::copy_from_user(&mut data, g64(b, 0))?;
                let mut k = d.kms.lock();
                k.next_blob += 1;
                let id = k.next_blob;
                k.blobs.insert(id, data);
                put32(b, 12, id);
            }
            0xBE => { d.kms.lock().blobs.remove(&g32(b, 0)).ok_or(ENOENT)?; } // DESTROYPROPBLOB
            _ => { let _ = f; return Err(EINVAL) }
        }
        Ok(0)
    }
}

impl Drop for DrmFile {
    fn drop(&mut self) {
        let d = dev();
        let was_master = d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).is_ok();
        let mut k = d.kms.lock();
        k.fbs.retain(|_, f| f.owner != self.ino);
        k.magics.retain(|_, &mut ino| ino != self.ino);
        let shown = k.scanout.as_ref().is_some_and(|f| f.owner == self.ino);
        if was_master || shown {
            // the compositor is gone: the text console takes the screen back
            k.scanout = None;
            k.active = false;
            k.flip_pending = false;
            drop(k);
            crate::fb::fbcon_set_text(true);
        }
    }
}

/// A PRIME export of a dumb buffer (a dma-buf file).
struct DmaBuf { bo: Arc<Bo>, ino: u64 }
impl Inode for DmaBuf {
    fn stat(&self) -> Stat { Stat { dev: 12, ino: self.ino, mode: S_IFREG | 0o600, nlink: 1, size: self.bo.size as u64, blksize: 4096, ..Default::default() } }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.bo.page(idx) }
    fn as_any(&self) -> &dyn Any { self }
}

/// One mmap of a dumb buffer at its fake offset.
struct BoMap { bo: Arc<Bo>, base: u64, ino: u64 }
impl Inode for BoMap {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(MAJOR, 0), blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.bo.page(idx.checked_sub(self.base).ok_or(EFAULT)?) }
    fn as_any(&self) -> &dyn Any { self }
}

impl Inode for DrmFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(MAJOR, 0), blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        if buf.len() < 32 { return Err(EINVAL) }
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let evs: Vec<[u8; 32]> = wait_until(&[&self.ev.wq], None, || {
            let mut q = self.ev.q.lock();
            if q.is_empty() { return if nonblock { Some(Err(EAGAIN)) } else { None } }
            let n = (buf.len() / 32).min(q.len());
            Some(Ok(q.drain(..n).collect()))
        })??;
        for (i, e) in evs.iter().enumerate() { buf.put(i * 32, e)?; }
        Ok(evs.len() * 32)
    }
    fn poll(&self, _f: &File) -> u32 { if self.ev.q.lock().is_empty() { 0 } else { POLLIN | POLLRDNORM } }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.ev.wq) }
    fn mmap_object(&self, off: u64, len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let bo = self.handles.lock().values().find(|b| b.id == off >> 32).cloned();
        Some(match bo {
            // the BO's fake offset is id << 32: its page 0 is mmap page (id << 20)
            Some(bo) if (off & 0xffff_ffff) + len <= bo.size as u64 => Ok(Arc::new(BoMap { base: bo.id << 20, bo, ino: self.ino }) as Arc<dyn Inode>),
            _ => Err(EINVAL),
        })
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(ENXIO) }
    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if (cmd >> 8) & 0xff != b'd' as u32 { return Err(ENOTTY) }
        let (nr, size, dir) = (cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize, cmd >> 30);
        let mut b = [0u8; 128];
        let size = size.min(b.len());
        if dir & 1 != 0 { uaccess::copy_from_user(&mut b[..size], arg)?; }
        let d = dev();
        let r = match nr {
            0x00 => { // VERSION
                put32(&mut b, 0, 1);
                for (lo, po, s) in [(16, 24, "simpledrm"), (32, 40, "20260101"), (48, 56, "Ferrite firmware framebuffer")] {
                    let n = (g64(&b, lo) as usize).min(s.len());
                    if n > 0 && g64(&b, po) != 0 { uaccess::copy_to_user(g64(&b, po), &s.as_bytes()[..n])?; }
                    put64(&mut b, lo, s.len() as u64);
                }
                Ok(0)
            }
            0x01 => { put64(&mut b, 0, 0); Ok(0) } // GET_UNIQUE: no bus id
            0x02 => { // GET_MAGIC
                let mut k = d.kms.lock();
                let m = k.magics.iter().find(|(_, i)| **i == self.ino).map(|(&m, _)| m).unwrap_or_else(|| {
                    let m = k.magics.keys().next_back().copied().unwrap_or(0) + 1;
                    k.magics.insert(m, self.ino);
                    m
                });
                put32(&mut b, 0, m);
                Ok(0)
            }
            0x11 => { // AUTH_MAGIC
                if !self.is_master() { return Err(EACCES) }
                let m = g32(&b, 0);
                if m == 0 || !d.kms.lock().magics.contains_key(&m) { return Err(EINVAL) }
                Ok(0)
            }
            0x0c => { // GET_CAP
                let v = match g64(&b, 0) {
                    1 => 1,           // DUMB_BUFFER
                    3 => 24,          // DUMB_PREFERRED_DEPTH
                    4 => 0,           // DUMB_PREFER_SHADOW
                    5 => 3,           // PRIME: import | export
                    6 => 1,           // TIMESTAMP_MONOTONIC
                    7 | 0x10 | 0x11 | 0x13 | 0x14 | 0x15 => 0,
                    8 | 9 => 64,      // CURSOR_WIDTH/HEIGHT
                    0x12 => 1,        // CRTC_IN_VBLANK_EVENT
                    _ => return Err(EINVAL),
                };
                put64(&mut b, 8, v);
                Ok(0)
            }
            0x0d => match g64(&b, 0) { 1 | 2 => Ok(0), 3 => Err(EOPNOTSUPP), _ => Err(EINVAL) }, // SET_CLIENT_CAP
            0x1e => d.master.compare_exchange(0, self.ino, Ordering::AcqRel, Ordering::Acquire).map(|_| 0).or_else(|m| if m == self.ino { Ok(0) } else { Err(EBUSY) }),
            0x1f => d.master.compare_exchange(self.ino, 0, Ordering::AcqRel, Ordering::Acquire).map(|_| 0).map_err(|_| EINVAL),
            0x2d => { // PRIME_HANDLE_TO_FD
                let bo = self.bo(g32(&b, 0))?;
                let flags = g32(&b, 4);
                let file = File::new(Arc::new(DmaBuf { bo, ino: fs::alloc_ino() }), fs::O_RDWR, b"anon_inode:dmabuf".to_vec())?;
                let fd = crate::task::current().fdt().lock().alloc(file, flags & fs::O_CLOEXEC != 0)?;
                put32(&mut b, 8, fd as u32);
                Ok(0)
            }
            0x2e => { // PRIME_FD_TO_HANDLE
                let file = crate::syscall::fs::file(g32(&b, 8) as i32)?;
                let bo = file.inode.as_any().downcast_ref::<DmaBuf>().ok_or(EINVAL)?.bo.clone();
                put32(&mut b, 0, self.add_handle(bo));
                Ok(0)
            }
            _ => self.mode_ioctl(f, nr, &mut b),
        };
        r?;
        if dir & 2 != 0 { uaccess::copy_to_user(arg, &b[..size])?; }
        Ok(0)
    }
    fn as_any(&self) -> &dyn Any { self }
}

fn open_card(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff != 0 || DEV.try_get().is_none() { return Err(ENXIO) }
    let f = DrmFile {
        ino: fs::alloc_ino(),
        handles: SpinLock::new(BTreeMap::new()),
        next_handle: AtomicU32::new(1),
        ev: Arc::new(EventQ { q: SpinLock::new(VecDeque::new()), wq: WaitQueue::new() }),
    };
    // as on Linux, the first opener of a device without a master becomes it
    let _ = dev().master.compare_exchange(0, f.ino, Ordering::AcqRel, Ordering::Acquire);
    Ok(Arc::new(f))
}

/// Register card0 over the firmware framebuffer: /dev/dri/card0 and its sysfs
/// entries (/sys/class/drm/card0, /sys/dev/char/226:0), under the boot VGA
/// PCI device when there is one, the way libdrm and libudev look for them.
pub fn init() {
    let Some((_, w, h, _)) = crate::fb::scanout() else { return };
    DEV.set(Dev {
        w, h,
        master: AtomicU64::new(0),
        kms: SpinLock::new(Kms {
            fbs: BTreeMap::new(), next_fb: 100, scanout: None, active: false, flip_pending: false, dpms: 0,
            blobs: BTreeMap::new(), next_blob: 200, magics: BTreeMap::new(),
        }),
    });
    fs::dev::register_chrdev(MAJOR, "drm", open_card);
    let _ = fs::dev::mknod(b"dri/card0", S_IFCHR | 0o666, mkdev(MAJOR, 0));
    let parent = match crate::pci::boot_vga() { Some(n) => format!("devices/pci0000:00/{n}"), None => "devices/platform/simple-framebuffer.0".into() };
    let card = crate::sysfs::mkdirs(&format!("{parent}/drm/card0"));
    crate::sysfs::put_file(&card, b"dev", b"226:0\n");
    crate::sysfs::put_file(&card, b"uevent", b"MAJOR=226\nMINOR=0\nDEVNAME=dri/card0\nDEVTYPE=drm_minor\n");
    let _ = card.symlink(b"subsystem", b"../../../../../class/drm");
    let pname = parent.rsplit('/').next().unwrap_or("");
    let _ = card.symlink(b"device", format!("../../../{pname}").as_bytes());
    let _ = crate::sysfs::mkdirs("class/drm").symlink(b"card0", format!("../../{parent}/drm/card0").as_bytes());
    let _ = crate::sysfs::mkdirs("dev/char").symlink(b"226:0", format!("../../{parent}/drm/card0").as_bytes());
    crate::println!("drm: /dev/dri/card0 -> simpledrm {}x{} on {}", w, h, pname);
}
