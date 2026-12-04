//! PCM substreams: the runtime behind /dev/snd/pcmC<c>D<d>{p,c}.
//!
//! A port of the parts of Linux's pcm_native.c and pcm_lib.c that user space
//! can observe: the state machine (OPEN, SETUP, PREPARED, RUNNING, XRUN,
//! DRAINING, PAUSED), hw/sw params, the DMA ring buffer, the hardware and
//! application pointers with their boundary wrap, start/stop thresholds,
//! avail_min wakeups, blocking and non-blocking transfers, poll, SYNC_PTR,
//! STATUS, DRAIN and the data mmap.
//!
//! Drivers implement `Backend`. The runtime owns the ring buffer (physically
//! contiguous pages, handed to the driver at hw_params) and asks the driver
//! for the hardware position with `pointer()`; the driver calls
//! `Substream::period_elapsed` from its interrupt handler whenever the
//! position may have moved by a period. That fits both devices that report
//! position by completing period-sized transfers (virtio-sound) and devices
//! that expose a DMA position register (Intel HDA's LPIB).
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::errno::*;
use crate::fs::{alloc_ino, File, Inode, Stat, S_IFCHR, POLLERR, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM};
use crate::mm::{frame, p2v, uaccess};
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};
use super::params::{self, Constraints, Hw, HwParams, HW_PARAMS_SIZE};
use super::{Mutex, PLAYBACK, CAPTURE};

pub const PCM_VERSION: u32 = 0x00020012;

// SNDRV_PCM_STATE_*
pub const OPEN: u32 = 0;
pub const SETUP: u32 = 1;
pub const PREPARED: u32 = 2;
pub const RUNNING: u32 = 3;
pub const XRUN: u32 = 4;
pub const DRAINING: u32 = 5;
pub const PAUSED: u32 = 6;
pub const SUSPENDED: u32 = 7;
pub const DISCONNECTED: u32 = 8;
const STATE_NAMES: [&str; 9] = ["OPEN", "SETUP", "PREPARED", "RUNNING", "XRUN", "DRAINING", "PAUSED", "SUSPENDED", "DISCONNECTED"];

// ioctls (x86_64 numbers from <sound/asound.h>)
const IOCTL_PVERSION: u32 = 0x80044100;
const IOCTL_INFO: u32 = 0x81204101;
const IOCTL_TSTAMP: u32 = 0x40044102;
const IOCTL_TTSTAMP: u32 = 0x40044103;
const IOCTL_USER_PVERSION: u32 = 0x40044104;
const IOCTL_HW_REFINE: u32 = 0xc2604110;
const IOCTL_HW_PARAMS: u32 = 0xc2604111;
const IOCTL_HW_FREE: u32 = 0x4112;
const IOCTL_SW_PARAMS: u32 = 0xc0884113;
const IOCTL_STATUS: u32 = 0x80984120;
const IOCTL_DELAY: u32 = 0x80084121;
const IOCTL_HWSYNC: u32 = 0x4122;
const IOCTL_SYNC_PTR: u32 = 0xc0884123;
const IOCTL_STATUS_EXT: u32 = 0xc0984124;
const IOCTL_CHANNEL_INFO: u32 = 0x80184132;
const IOCTL_PREPARE: u32 = 0x4140;
const IOCTL_RESET: u32 = 0x4141;
const IOCTL_START: u32 = 0x4142;
const IOCTL_DROP: u32 = 0x4143;
const IOCTL_DRAIN: u32 = 0x4144;
const IOCTL_PAUSE: u32 = 0x40044145;
const IOCTL_REWIND: u32 = 0x40084146;
const IOCTL_RESUME: u32 = 0x4147;
const IOCTL_XRUN: u32 = 0x4148;
const IOCTL_FORWARD: u32 = 0x40084149;
const IOCTL_WRITEI_FRAMES: u32 = 0x40184150;
const IOCTL_READI_FRAMES: u32 = 0x80184151;
const IOCTL_WRITEN_FRAMES: u32 = 0x40184152;
const IOCTL_READN_FRAMES: u32 = 0x80184153;
const IOCTL_LINK: u32 = 0x40044160;
const IOCTL_UNLINK: u32 = 0x4161;

const SYNC_PTR_HWSYNC: u32 = 1;
const SYNC_PTR_APPL: u32 = 2;
const SYNC_PTR_AVAIL_MIN: u32 = 4;
const TSTAMP_ENABLE: i32 = 1;
const TSTAMP_TYPE_GETTIMEOFDAY: u32 = 0;
/// mmap offsets of the status and control records: refused (ENXIO), so
/// alsa-lib falls back to SYNC_PTR for every pointer update.
pub const MMAP_OFFSET_STATUS: u64 = 0x8000_0000;

/// A driver's trigger commands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger { Start, Stop, PausePush, PauseRelease }

/// What hw_params settled on, plus the ring buffer the device works on.
#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub format: u32,
    pub channels: u32,
    pub rate: u32,
    pub periods: u32,
    pub period_bytes: usize,
    pub buffer_bytes: usize,
    pub frame_bytes: usize,
    /// physical address of the (physically contiguous) ring buffer
    pub buf_pa: u64,
}

/// The interface between the PCM core and a sound driver, one per stream
/// (Linux's snd_pcm_hardware + snd_pcm_ops).
///
/// Process-context calls (everything except `pointer` and `delay`) are
/// serialised per substream and run without the runtime's spinlock held, so
/// they may wait for the device. `pointer` and `delay` run under the
/// spinlock, possibly in interrupt context, and must not block.
pub trait Backend: Send + Sync {
    /// Capabilities: formats, rates, channels, buffer/period limits, info flags.
    fn hw(&self) -> Hw;
    /// Extra constraints added at open (snd_pcm_hw_constraint_* from ops->open).
    fn constrain(&self, _c: &mut Constraints) {}
    /// The largest ring buffer the driver can use (substream->buffer_bytes_max).
    fn buffer_bytes_max(&self) -> u32 { u32::MAX }
    /// true: `trigger` may sleep, so it is never called from interrupt
    /// context; a stop found there (xrun, end of drain) is issued from the next
    /// process-context call. false: `trigger(Stop)` is safe in interrupt
    /// context (register writes on HDA, a request queued without waiting on
    /// virtio) and stops happen at once. Start, pause and release always run
    /// in process context.
    fn nonatomic(&self) -> bool { true }
    fn open(&self) -> KResult<()> { Ok(()) }
    fn hw_params(&self, s: &Setup) -> KResult<()>;
    fn hw_free(&self) -> KResult<()> { Ok(()) }
    fn prepare(&self) -> KResult<()>;
    fn trigger(&self, t: Trigger) -> KResult<()>;
    /// Wait until a stopped stream has really stopped (snd_pcm_sync_stop).
    fn sync_stop(&self) {}
    /// Hardware position in frames inside the ring buffer: the next frame the
    /// device will read (playback) or write (capture).
    fn pointer(&self) -> usize;
    /// Extra delay in frames beyond the ring (FIFOs, host buffering).
    fn delay(&self) -> usize { 0 }
}

/// Fixed facts about a substream (snd_pcm_info).
pub struct Meta {
    pub card: u32,
    pub device: u32,
    pub stream: usize,
    pub id: String,
    pub name: String,
    pub subname: String,
    pub dev_class: u32,
    pub dev_subclass: u32,
}

/// The ring buffer: physically contiguous pages, each with its own
/// reference so user mappings keep pages alive after hw_free.
struct Ring { pfn: usize, npages: usize, bytes: usize }
impl Ring {
    fn alloc(bytes: usize) -> Option<Ring> {
        let npages = bytes.div_ceil(4096).max(1);
        let order = npages.next_power_of_two().trailing_zeros() as usize;
        let pfn = frame::alloc_pages(order)?;
        frame::zero_pages(pfn, 1 << order);
        for i in 1..(1usize << order) { frame::meta(pfn + i).refcount.store(1, Ordering::Relaxed); }
        for i in npages..(1usize << order) { frame::put(pfn + i); }
        Some(Ring { pfn, npages, bytes })
    }
    fn va(&self) -> u64 { p2v((self.pfn as u64) << 12) }
    fn pa(&self) -> u64 { (self.pfn as u64) << 12 }
    fn bytes_mut(&self, off: usize, len: usize) -> &mut [u8] {
        debug_assert!(off + len <= self.npages * 4096);
        unsafe { core::slice::from_raw_parts_mut((self.va() + off as u64) as *mut u8, len) }
    }
}
impl Drop for Ring {
    fn drop(&mut self) { for i in 0..self.npages { frame::put(self.pfn + i) } }
}

/// snd_pcm_runtime
struct Rt {
    state: u32,
    suspended_state: u32,
    // hw_params
    access: u32, format: u32, subformat: u32, channels: u32, rate: u32,
    period_size: u64, periods: u32, buffer_size: u64, info: u32, rate_num: u32, rate_den: u32,
    frame_bits: u32, min_align: u64, no_period_wakeup: bool,
    // sw_params
    tstamp_mode: i32, tstamp_type: u32, period_step: u32, avail_min: u64, start_threshold: u64, stop_threshold: u64,
    silence_threshold: u64, silence_size: u64, boundary: u64,
    // pointers
    hw_ptr: u64, appl_ptr: u64, hw_ptr_base: u64, hw_ptr_interrupt: u64, hw_ptr_wrap: u64,
    hw_ptr_ns: u64, hw_ptr_buffer_ns: u64,
    silence_start: u64, silence_filled: u64,
    avail_max: u64, overrange: u64, twake: u64, delay: u64,
    trigger_ns: u64, tstamp_ns: u64, audio_tstamp_ns: u64,
    /// a stop was decided (xrun, drain end, drop) that the driver has not been told about yet
    stop_pending: bool,
    ring: Option<Ring>,
    user_pversion: u32,
    owner_pid: i32,
}
impl Rt {
    const fn new() -> Rt {
        Rt { state: OPEN, suspended_state: 0, access: 0, format: 0, subformat: 0, channels: 0, rate: 0, period_size: 0, periods: 0,
            buffer_size: 0, info: 0, rate_num: 0, rate_den: 0, frame_bits: 0, min_align: 1, no_period_wakeup: false,
            tstamp_mode: 0, tstamp_type: 0, period_step: 1, avail_min: 1, start_threshold: 1, stop_threshold: 0, silence_threshold: 0,
            silence_size: 0, boundary: 0, hw_ptr: 0, appl_ptr: 0, hw_ptr_base: 0, hw_ptr_interrupt: 0, hw_ptr_wrap: 0, hw_ptr_ns: 0,
            hw_ptr_buffer_ns: 0, silence_start: 0, silence_filled: 0, avail_max: 0, overrange: 0, twake: 0, delay: 0, trigger_ns: 0,
            tstamp_ns: 0, audio_tstamp_ns: 0, stop_pending: false, ring: None, user_pversion: 0, owner_pid: 0 }
    }
    fn frame_bytes(&self) -> usize { (self.frame_bits / 8) as usize }
}

pub struct Substream {
    pub meta: Meta,
    pub backend: Arc<dyn Backend>,
    hw: Hw,
    constrs: Constraints,
    st: SpinLock<Rt>,
    op: Mutex,
    /// woken on every pointer update and state change (Linux's sleep and tsleep)
    wq: WaitQueue,
    opened: AtomicBool,
}

fn playback(s: usize) -> bool { s == PLAYBACK }

impl Substream {
    pub fn new(meta: Meta, backend: Arc<dyn Backend>) -> Arc<Substream> {
        let hw = backend.hw();
        let mut constrs = Constraints::init();
        backend.constrain(&mut constrs);
        constrs.complete(&hw, backend.buffer_bytes_max());
        Arc::new(Substream { meta, backend, hw, constrs, st: SpinLock::new(Rt::new()), op: Mutex::new(), wq: WaitQueue::new(), opened: AtomicBool::new(false) })
    }
    fn is_playback(&self) -> bool { playback(self.meta.stream) }

    // ---------------- pointer arithmetic (pcm_local.h) ----------------

    fn avail(&self, rt: &Rt) -> u64 { if self.is_playback() { playback_avail(rt) } else { capture_avail(rt) } }
    fn hw_avail(&self, rt: &Rt) -> u64 { rt.buffer_size.wrapping_sub(self.avail(rt)) }
    fn running(&self, rt: &Rt) -> bool { rt.state == RUNNING || (rt.state == DRAINING && self.is_playback()) }
    fn now_ts(&self, rt: &Rt) -> u64 { if rt.tstamp_type == TSTAMP_TYPE_GETTIMEOFDAY { crate::time::realtime() } else { crate::time::now() } }

    /// snd_pcm_playback_silence: keep silence ahead of the application pointer.
    fn playback_silence(&self, rt: &mut Rt, new_hw_ptr: Option<u64>) {
        let frames;
        if rt.silence_size < rt.boundary {
            let appl = rt.appl_ptr;
            update_silence_vars(rt, rt.silence_start, appl);
            let nhw = new_hw_ptr.unwrap_or(rt.hw_ptr);
            let mut noise = appl as i64 - nhw as i64;
            if noise < 0 { noise += rt.boundary as i64; }
            noise += rt.silence_filled as i64;
            if noise >= rt.silence_threshold as i64 { return }
            frames = (rt.silence_threshold - noise as u64).min(rt.silence_size);
        } else {
            let hw = rt.hw_ptr;
            match new_hw_ptr {
                None => {
                    let mut avail = rt.appl_ptr as i64 - hw as i64;
                    if avail < 0 { avail += rt.boundary as i64; }
                    rt.silence_filled = if avail as u64 > rt.buffer_size { 0 } else { avail as u64 };
                    rt.silence_start = hw;
                }
                Some(n) => update_silence_vars(rt, hw, n),
            }
            frames = rt.buffer_size - rt.silence_filled;
        }
        if frames > rt.buffer_size || frames == 0 { return }
        let mut ofs = (rt.silence_start + rt.silence_filled) % rt.buffer_size;
        let mut left = frames;
        while left > 0 {
            let n = if ofs + left > rt.buffer_size { rt.buffer_size - ofs } else { left };
            fill_silence_frames(rt, ofs, n);
            rt.silence_filled += n;
            left -= n;
            ofs = 0;
        }
    }

    /// snd_pcm_update_state: xrun / end of drain / wakeups after a pointer move.
    fn update_state(&self, rt: &mut Rt) -> KResult<()> {
        let avail = self.avail(rt);
        if avail > rt.avail_max { rt.avail_max = avail; }
        if rt.state == DRAINING {
            if avail >= rt.buffer_size { self.stop(rt, SETUP); return Err(EPIPE) }
        } else if avail >= rt.stop_threshold {
            self.xrun(rt);
            return Err(EPIPE);
        }
        if (rt.twake != 0 && avail >= rt.twake) || (rt.twake == 0 && avail >= rt.avail_min) { self.wq.wake_all(); }
        Ok(())
    }

    /// snd_pcm_update_hw_ptr0
    fn update_hw_ptr0(&self, rt: &mut Rt, in_irq: bool) -> KResult<()> {
        let old = rt.hw_ptr;
        let mut pos = self.backend.pointer() as u64;
        let now = crate::time::now();
        if pos >= rt.buffer_size { pos = 0; }
        pos -= pos % rt.min_align;
        let mut base = rt.hw_ptr_base;
        let mut new = base + pos;
        let mut crossed = false;
        let mut checked = false;
        if in_irq {
            // one period was processed: the expected next hw_ptr
            let expect = rt.hw_ptr_interrupt + rt.period_size;
            if expect > new && now.saturating_sub(rt.hw_ptr_ns) > rt.hw_ptr_buffer_ns / 2 + 4_000_000 {
                // the position wrapped a whole buffer since the last update
                base += rt.buffer_size;
                if base >= rt.boundary { base = 0; crossed = true; }
                new = base + pos;
                checked = true;
            }
        }
        if !checked && new < old {
            base += rt.buffer_size;
            if base >= rt.boundary { base = 0; crossed = true; }
            new = base + pos;
        }
        let mut delta = new as i64 - old as i64;
        if delta < 0 { delta += rt.boundary as i64; }
        if delta as u64 >= rt.buffer_size + rt.period_size && !rt.no_period_wakeup {
            return Ok(()) // "Unexpected hw_ptr": ignore this reading
        }
        if rt.hw_ptr == new {
            rt.hw_ptr_ns = now;
            return Ok(());
        }
        if self.is_playback() && rt.silence_size > 0 { self.playback_silence(rt, Some(new)); }
        if in_irq {
            let mut d = new as i64 - rt.hw_ptr_interrupt as i64;
            if d < 0 { d += rt.boundary as i64; }
            let d = d as u64 - (d as u64 % rt.period_size);
            rt.hw_ptr_interrupt += d;
            if rt.hw_ptr_interrupt >= rt.boundary { rt.hw_ptr_interrupt -= rt.boundary; }
        }
        rt.hw_ptr_base = base;
        rt.hw_ptr = new;
        rt.hw_ptr_ns = now;
        if crossed { rt.hw_ptr_wrap += rt.boundary; }
        if rt.tstamp_mode == TSTAMP_ENABLE {
            rt.tstamp_ns = self.now_ts(rt);
            rt.audio_tstamp_ns = ((rt.hw_ptr_wrap + rt.hw_ptr) as u128 * 1_000_000_000 / rt.rate.max(1) as u128) as u64;
        }
        rt.delay = self.backend.delay() as u64;
        self.update_state(rt)
    }
    fn update_hw_ptr(&self, rt: &mut Rt) -> KResult<()> { self.update_hw_ptr0(rt, false) }

    /// snd_pcm_stop: record the new state now; the driver hears about it in
    /// `flush_stop` (at once for atomic drivers, else from process context).
    fn stop(&self, rt: &mut Rt, state: u32) {
        if rt.state == OPEN { return }
        if self.running(rt) || rt.state == PAUSED { rt.stop_pending = true; }
        if rt.state != state {
            rt.trigger_ns = self.now_ts(rt);
            rt.state = state;
        }
        self.wq.wake_all();
    }
    /// __snd_pcm_xrun
    fn xrun(&self, rt: &mut Rt) {
        if rt.tstamp_mode == TSTAMP_ENABLE { rt.tstamp_ns = self.now_ts(rt); }
        self.stop(rt, XRUN);
    }
    /// Tell the driver about a stop decided earlier.
    fn flush_stop(&self) {
        let pending = core::mem::replace(&mut self.st.lock().stop_pending, false);
        if pending { let _ = self.backend.trigger(Trigger::Stop); }
    }

    /// snd_pcm_period_elapsed, for drivers' interrupt handlers. Returns
    /// whether the stream is still running afterwards.
    pub fn period_elapsed(&self) -> bool {
        let (running, flush) = {
            let mut rt = self.st.lock();
            if self.running(&rt) { let _ = self.update_hw_ptr0(&mut rt, true); }
            (self.running(&rt), rt.stop_pending && !self.backend.nonatomic())
        };
        if flush { self.flush_stop(); }
        self.wq.wake_all();
        running
    }
    /// Is the stream running (for drivers deciding whether to keep feeding the device)?
    pub fn is_running(&self) -> bool { self.running(&self.st.lock()) }

    // ---------------- actions ----------------

    /// snd_pcm_start (pre/do/post): `rt` is consumed because the driver is
    /// called without the spinlock.
    fn start(&self, mut rt: crate::sync::SpinGuard<'_, Rt>, state: u32) -> KResult<()> {
        if rt.state != PREPARED { return Err(EBADFD) }
        if self.is_playback() && self.hw_avail(&rt) == 0 { return Err(EPIPE) }
        rt.state = state;
        rt.trigger_ns = self.now_ts(&rt);
        rt.hw_ptr_ns = crate::time::now();
        rt.hw_ptr_buffer_ns = rt.buffer_size * 1_000_000_000 / rt.rate.max(1) as u64;
        if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
        drop(rt);
        if let Err(e) = self.backend.trigger(Trigger::Start) {
            self.st.lock().state = if e == EPIPE { XRUN } else { PREPARED };
            let _ = self.backend.trigger(Trigger::Stop);
            return Err(e);
        }
        Ok(())
    }

    fn prepare(&self, f: &File) -> KResult<i64> {
        let _ = f;
        {
            let mut rt = self.st.lock();
            if rt.state == PAUSED || rt.state == SUSPENDED { self.stop(&mut rt, SETUP); }
            if rt.state == OPEN || rt.state == DISCONNECTED { return Err(EBADFD) }
            if self.running(&rt) { return Err(EBUSY) }
        }
        self.flush_stop();
        self.backend.sync_stop();
        self.backend.prepare()?;
        let mut rt = self.st.lock();
        self.do_reset(&mut rt);
        rt.appl_ptr = rt.hw_ptr;
        rt.state = PREPARED;
        self.wq.wake_all();
        Ok(0)
    }
    /// snd_pcm_do_reset (+ snd_pcm_lib_ioctl_reset)
    fn do_reset(&self, rt: &mut Rt) {
        if self.running(rt) && self.update_hw_ptr(rt).is_ok() { rt.hw_ptr %= rt.buffer_size; }
        else { rt.hw_ptr = 0; rt.hw_ptr_wrap = 0; }
        rt.hw_ptr_base = 0;
        rt.hw_ptr_interrupt = rt.hw_ptr - rt.hw_ptr % rt.period_size.max(1);
        rt.silence_start = rt.hw_ptr;
        rt.silence_filled = 0;
    }

    fn drop_(&self) -> KResult<i64> {
        {
            let mut rt = self.st.lock();
            if rt.state == OPEN || rt.state == DISCONNECTED { return Err(EBADFD) }
            self.stop(&mut rt, SETUP);
        }
        self.flush_stop();
        Ok(0)
    }

    /// snd_pcm_drain
    fn drain(&self, f: &File) -> KResult<i64> {
        {
            let mut rt = self.st.lock();
            match rt.state {
                OPEN | DISCONNECTED | SUSPENDED => return Err(EBADFD),
                _ => {}
            }
            if rt.state == PAUSED {
                // resume, then drain what is queued
                rt.state = RUNNING;
                drop(rt);
                self.backend.trigger(Trigger::PauseRelease)?;
                rt = self.st.lock();
            }
            if self.is_playback() {
                match rt.state {
                    PREPARED => {
                        if self.hw_avail(&rt) > 0 {
                            self.silence_after_appl(&mut rt);
                            self.start(rt, DRAINING)?;
                            return self.drain_wait(f);
                        }
                        rt.state = SETUP;
                    }
                    RUNNING => rt.state = DRAINING,
                    XRUN => rt.state = SETUP,
                    _ => {}
                }
                if rt.state == DRAINING { self.silence_after_appl(&mut rt); }
            } else if rt.state == RUNNING {
                let ns = if capture_avail(&rt) > 0 { DRAINING } else { SETUP };
                self.stop(&mut rt, ns);
            }
        }
        self.flush_stop();
        self.drain_wait(f)
    }
    /// Silence everything after the application pointer so the periods the
    /// device still has queued play silence, not what was in the ring before.
    fn silence_after_appl(&self, rt: &mut Rt) {
        let free = rt.buffer_size - self.hw_avail(rt).min(rt.buffer_size);
        let mut ofs = rt.appl_ptr % rt.buffer_size;
        let mut left = free;
        while left > 0 {
            let n = left.min(rt.buffer_size - ofs);
            fill_silence_frames(rt, ofs, n);
            left -= n;
            ofs = 0;
        }
    }
    fn drain_wait(&self, f: &File) -> KResult<i64> {
        if f.nonblock() {
            let rt = self.st.lock();
            return if self.is_playback() && rt.state == DRAINING { Err(EAGAIN) } else { Ok(0) };
        }
        let mut result = Ok(0);
        loop {
            let (state, tout) = {
                let rt = self.st.lock();
                (rt.state, (rt.buffer_size * 1100 / rt.rate.max(1) as u64).max(100) * 1_000_000)
            };
            if !(self.is_playback() && state == DRAINING) { break }
            let start = crate::time::now();
            let r = wait_until(&[&self.wq], Some(start + tout), || {
                let rt = self.st.lock();
                if rt.state != DRAINING { Some(()) } else { None }
            });
            match r {
                Ok(()) => {}
                Err(ETIMEDOUT) => {
                    let still = { let mut rt = self.st.lock(); let d = rt.state == DRAINING; if d { self.stop(&mut rt, SETUP); } d };
                    if still { crate::println!("snd: playback drain timeout (DMA or IRQ trouble?)"); result = Err(EIO); }
                    break;
                }
                Err(e) => { result = Err(e); break }
            }
        }
        self.flush_stop();
        result
    }

    fn pause(&self, push: bool) -> KResult<i64> {
        let mut rt = self.st.lock();
        if rt.info & params::INFO_PAUSE == 0 { return Err(ENOSYS) }
        if push {
            if rt.state != RUNNING { return Err(EBADFD) }
            rt.state = PAUSED;
            rt.trigger_ns = self.now_ts(&rt);
            drop(rt);
            if let Err(e) = self.backend.trigger(Trigger::PausePush) { self.st.lock().state = RUNNING; return Err(e) }
            self.wq.wake_all();
        } else {
            if rt.state != PAUSED { return Err(EBADFD) }
            rt.state = RUNNING;
            rt.trigger_ns = self.now_ts(&rt);
            rt.hw_ptr_ns = crate::time::now();
            drop(rt);
            if let Err(e) = self.backend.trigger(Trigger::PauseRelease) { self.st.lock().state = PAUSED; return Err(e) }
        }
        Ok(0)
    }

    /// do_pcm_hwsync
    fn hwsync(&self, rt: &mut Rt) -> KResult<()> {
        match rt.state {
            DRAINING if !self.is_playback() => Err(EBADFD),
            DRAINING | RUNNING => self.update_hw_ptr(rt),
            PREPARED | PAUSED => Ok(()),
            SUSPENDED => Err(Errno(86)), // ESTRPIPE
            XRUN => Err(EPIPE),
            _ => Err(EBADFD),
        }
    }

    /// pcm_lib_apply_appl_ptr
    fn apply_appl_ptr(&self, rt: &mut Rt, appl: u64) -> KResult<()> {
        let old = rt.appl_ptr;
        if old == appl { return Ok(()) }
        if appl >= rt.boundary { return Err(EINVAL) }
        if rt.info & params::INFO_NO_REWINDS != 0 {
            let diff = appl as i64 - old as i64;
            if diff >= 0 { if diff as u64 > rt.buffer_size { return Err(EINVAL) } }
            else if (rt.boundary as i64 + diff) as u64 > rt.buffer_size { return Err(EINVAL) }
        }
        rt.appl_ptr = appl;
        Ok(())
    }

    // ---------------- hw/sw params ----------------

    fn hw_refine(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; HW_PARAMS_SIZE];
        uaccess::copy_from_user(&mut b, arg)?;
        let mut p = HwParams::from_bytes(&b);
        params::refine(&self.constrs, &mut p)?;
        params::fixup(&self.hw, self.meta.card, &mut p)?;
        uaccess::copy_to_user(arg, &p.to_bytes())?;
        Ok(0)
    }

    fn hw_params(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; HW_PARAMS_SIZE];
        uaccess::copy_from_user(&mut b, arg)?;
        let mut p = HwParams::from_bytes(&b);
        {
            let rt = self.st.lock();
            if !matches!(rt.state, OPEN | SETUP | PREPARED) { return Err(EBADFD) }
        }
        self.backend.sync_stop();
        p.rmask = !0;
        let r = (|| {
            params::refine(&self.constrs, &mut p)?;
            params::choose(&self.constrs, &mut p)?;
            params::fixup(&self.hw, self.meta.card, &mut p)?;
            let format = p.value(params::FORMAT);
            let channels = p.value(params::CHANNELS);
            let buffer_bytes = p.value(params::BUFFER_BYTES) as usize;
            // drop the old ring before taking a new one
            self.st.lock().ring = None;
            let ring = Ring::alloc(buffer_bytes).ok_or(ENOMEM)?;
            let frame_bytes = (params::phys_width(format).unwrap_or(8) * channels / 8) as usize;
            let setup = Setup { format, channels, rate: p.value(params::RATE), periods: p.value(params::PERIODS),
                period_bytes: p.value(params::PERIOD_BYTES) as usize, buffer_bytes, frame_bytes, buf_pa: ring.pa() };
            self.backend.hw_params(&setup)?;
            Ok(ring)
        })();
        let ring = match r {
            Ok(r) => r,
            Err(e) => {
                let mut rt = self.st.lock();
                rt.state = OPEN;
                rt.ring = None;
                drop(rt);
                let _ = self.backend.hw_free();
                return Err(e);
            }
        };
        {
            let mut rt = self.st.lock();
            rt.access = p.value(params::ACCESS);
            rt.format = p.value(params::FORMAT);
            rt.subformat = p.value(params::SUBFORMAT);
            rt.channels = p.value(params::CHANNELS);
            rt.rate = p.value(params::RATE);
            rt.period_size = p.value(params::PERIOD_SIZE) as u64;
            rt.periods = p.value(params::PERIODS);
            rt.buffer_size = p.value(params::BUFFER_SIZE) as u64;
            rt.info = p.info;
            rt.rate_num = p.rate_num;
            rt.rate_den = p.rate_den;
            rt.no_period_wakeup = p.info & params::INFO_NO_PERIOD_WAKEUP != 0 && p.flags & 4 != 0;
            let mut bits = params::phys_width(rt.format).unwrap_or(8) * rt.channels;
            rt.frame_bits = bits;
            let mut frames = 1;
            while bits % 8 != 0 { bits *= 2; frames *= 2; }
            rt.min_align = frames;
            // default sw params
            rt.tstamp_mode = 0;
            rt.period_step = 1;
            rt.avail_min = rt.period_size;
            rt.start_threshold = 1;
            rt.stop_threshold = rt.buffer_size;
            rt.silence_threshold = 0;
            rt.silence_size = 0;
            rt.boundary = rt.buffer_size;
            while rt.boundary * 2 <= i64::MAX as u64 - rt.buffer_size { rt.boundary *= 2; }
            rt.ring = Some(ring);
            rt.state = SETUP;
        }
        uaccess::copy_to_user(arg, &p.to_bytes())?;
        Ok(0)
    }

    fn hw_free(&self) -> KResult<i64> {
        {
            let rt = self.st.lock();
            if !matches!(rt.state, SETUP | PREPARED) { return Err(EBADFD) }
        }
        self.backend.sync_stop();
        let r = self.backend.hw_free();
        let mut rt = self.st.lock();
        rt.ring = None;
        rt.state = OPEN;
        r.map(|_| 0)
    }

    fn sw_params(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; 136];
        uaccess::copy_from_user(&mut b, arg)?;
        let r32 = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let r64 = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let (tstamp_mode, period_step, avail_min, start_threshold, stop_threshold, silence_threshold, silence_size, proto, tstamp_type) =
            (r32(0) as i32, r32(4), r64(16), r64(32), r64(40), r64(48), r64(56), r32(72), r32(76));
        let mut rt = self.st.lock();
        if rt.state == OPEN { return Err(EBADFD) }
        let res = (|| {
            if !(0..=1).contains(&tstamp_mode) { return Err(EINVAL) }
            if proto >= 0x0002000c && tstamp_type > 2 { return Err(EINVAL) }
            if avail_min == 0 { return Err(EINVAL) }
            if silence_size >= rt.boundary {
                if silence_threshold != 0 { return Err(EINVAL) }
            } else {
                if silence_size > silence_threshold { return Err(EINVAL) }
                if silence_threshold > rt.buffer_size { return Err(EINVAL) }
            }
            Ok(())
        })();
        let mut out = Ok(0);
        if res.is_ok() {
            rt.tstamp_mode = tstamp_mode;
            if proto >= 0x0002000c { rt.tstamp_type = tstamp_type; }
            rt.period_step = period_step;
            rt.avail_min = avail_min;
            rt.start_threshold = start_threshold;
            rt.stop_threshold = stop_threshold;
            rt.silence_threshold = silence_threshold;
            rt.silence_size = silence_size;
            if self.running(&rt) {
                if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
                out = self.update_state(&mut rt).map(|_| 0);
            }
        } else {
            out = res.map(|_| 0);
        }
        b[64..72].copy_from_slice(&rt.boundary.to_le_bytes());
        drop(rt);
        uaccess::copy_to_user(arg, &b)?;
        out
    }

    // ---------------- status ----------------

    fn status(&self, arg: u64, ext: bool) -> KResult<i64> {
        let mut b = [0u8; 152];
        if ext { b[92..96].copy_from_slice(&uaccess::read::<u32>(arg + 92)?.to_le_bytes()); }
        {
            let mut rt = self.st.lock();
            b[0..4].copy_from_slice(&rt.state.to_le_bytes());
            b[88..92].copy_from_slice(&rt.suspended_state.to_le_bytes());
            if rt.state != OPEN {
                put_ts(&mut b[8..24], rt.trigger_ns);
                if self.running(&rt) {
                    let _ = self.update_hw_ptr(&mut rt);
                    if rt.tstamp_mode == TSTAMP_ENABLE {
                        put_ts(&mut b[24..40], rt.tstamp_ns);
                        put_ts(&mut b[96..112], rt.audio_tstamp_ns);
                        put_ts(&mut b[112..128], rt.hw_ptr_ns);
                    }
                } else if rt.tstamp_mode == TSTAMP_ENABLE {
                    put_ts(&mut b[24..40], self.now_ts(&rt));
                }
                b[40..48].copy_from_slice(&rt.appl_ptr.to_le_bytes());
                b[48..56].copy_from_slice(&rt.hw_ptr.to_le_bytes());
                let delay = if self.running(&rt) { self.calc_delay(&rt) } else { 0 };
                b[56..64].copy_from_slice(&delay.to_le_bytes());
                b[64..72].copy_from_slice(&self.avail(&rt).to_le_bytes());
                b[72..80].copy_from_slice(&rt.avail_max.to_le_bytes());
                b[80..88].copy_from_slice(&rt.overrange.to_le_bytes());
                rt.avail_max = 0;
                rt.overrange = 0;
            }
        }
        uaccess::copy_to_user(arg, &b)?;
        Ok(0)
    }
    fn calc_delay(&self, rt: &Rt) -> i64 {
        let d = if self.is_playback() { self.hw_avail(rt) } else { capture_avail(rt) };
        (d + rt.delay) as i64
    }

    /// snd_pcm_sync_ptr
    fn sync_ptr(&self, arg: u64) -> KResult<i64> {
        let flags: u32 = uaccess::read(arg)?;
        let mut appl: u64 = uaccess::read(arg + 72)?;
        let mut avail_min: u64 = uaccess::read(arg + 80)?;
        let mut rt = self.st.lock();
        if flags & SYNC_PTR_HWSYNC != 0 {
            let r = self.hwsync(&mut rt);
            if let Err(e) = r { drop(rt); self.flush_stop(); return Err(e) }
        }
        if flags & SYNC_PTR_APPL == 0 { self.apply_appl_ptr(&mut rt, appl)?; } else { appl = rt.appl_ptr; }
        if flags & SYNC_PTR_AVAIL_MIN == 0 { rt.avail_min = avail_min; } else { avail_min = rt.avail_min; }
        let mut s = [0u8; 56];
        s[0..4].copy_from_slice(&rt.state.to_le_bytes());
        s[8..16].copy_from_slice(&rt.hw_ptr.to_le_bytes());
        put_ts(&mut s[16..32], rt.tstamp_ns);
        s[32..36].copy_from_slice(&rt.suspended_state.to_le_bytes());
        put_ts(&mut s[40..56], rt.audio_tstamp_ns);
        drop(rt);
        self.flush_stop();
        uaccess::copy_to_user(arg + 8, &s)?;
        uaccess::write(arg + 72, &appl)?;
        uaccess::write(arg + 80, &avail_min)?;
        Ok(0)
    }

    // ---------------- read / write ----------------

    /// __snd_pcm_lib_xfer for interleaved transfers.
    fn xfer(&self, f: &File, ubuf: u64, mut size: u64) -> KResult<u64> {
        let is_pb = self.is_playback();
        let nonblock = f.nonblock();
        let mut op = Some(self.op.lock());
        self.flush_stop();
        let mut xfer = 0u64;
        let mut err: KResult<()> = Ok(());
        let mut rt = self.st.lock();
        if rt.state == OPEN { return Err(EBADFD) }
        if rt.access != params::ACCESS_RW_INTERLEAVED && rt.channels > 1 { return Err(EINVAL) }
        if size == 0 { return Ok(0) }
        accessible(&rt)?;
        rt.twake = rt.avail_min.max(1);
        if rt.state == RUNNING { let _ = self.update_hw_ptr(&mut rt); }
        if !is_pb && rt.state == PREPARED && size >= rt.start_threshold {
            if let Err(e) = self.start(rt, RUNNING) { return Err(e) }
            rt = self.st.lock();
        }
        let mut avail = self.avail(&rt);
        let fb = rt.frame_bytes() as u64;
        while size > 0 {
            if avail == 0 {
                if !is_pb && rt.state == DRAINING { self.stop(&mut rt, SETUP); break }
                if nonblock { err = Err(EAGAIN); break }
                rt.twake = size.min(rt.avail_min.max(1));
                let twake = rt.twake;
                let tout = if rt.no_period_wakeup { None } else {
                    Some(crate::time::now() + (rt.buffer_size * 1100 / rt.rate.max(1) as u64).max(100) * 1_000_000)
                };
                drop(rt);
                drop(op.take());
                let r = wait_until(&[&self.wq], tout, || {
                    let rt = self.st.lock();
                    let a = self.avail(&rt);
                    if a >= twake && matches!(rt.state, RUNNING | PREPARED) { return Some(Ok(a)) }
                    match rt.state {
                        XRUN => Some(Err(EPIPE)),
                        SUSPENDED => Some(Err(Errno(86))),
                        DRAINING => if is_pb { Some(Err(EPIPE)) } else { Some(Ok(0)) },
                        OPEN | SETUP | DISCONNECTED => Some(Err(EBADFD)),
                        _ => None,
                    }
                });
                op = Some(self.op.lock());
                self.flush_stop();
                rt = self.st.lock();
                match r {
                    Ok(Ok(a)) => { avail = a; if a == 0 { continue } }
                    Ok(Err(e)) => { err = Err(e); break }
                    Err(ETIMEDOUT) => {
                        crate::println!("snd: {} timeout (DMA or IRQ trouble?)", if is_pb { "playback write" } else { "capture read" });
                        err = Err(EIO);
                        break;
                    }
                    Err(e) => { err = Err(e); break }
                }
            }
            let appl = rt.appl_ptr;
            let ofs = appl % rt.buffer_size;
            let frames = size.min(avail).min(rt.buffer_size - ofs);
            let Some(ring) = rt.ring.as_ref() else { err = Err(EBADFD); break };
            let va = ring.va() + ofs * fb;
            drop(rt);
            // the ring stays allocated: hw_params/hw_free wait for the op lock we hold
            let dst = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, (frames * fb) as usize) };
            let src = ubuf + xfer * fb;
            let r = if is_pb { uaccess::copy_from_user(dst, src) } else { uaccess::copy_to_user(src, dst) };
            rt = self.st.lock();
            if let Err(e) = r { err = Err(e); break }
            if let Err(e) = accessible(&rt) { err = Err(e); break }
            let mut na = appl + frames;
            if na >= rt.boundary { na -= rt.boundary; }
            if let Err(e) = self.apply_appl_ptr(&mut rt, na) { err = Err(e); break }
            size -= frames;
            xfer += frames;
            avail -= frames;
            if is_pb && rt.state == PREPARED && self.hw_avail(&rt) >= rt.start_threshold {
                if let Err(e) = self.start(rt, RUNNING) { err = Err(e); rt = self.st.lock(); break }
                rt = self.st.lock();
            }
        }
        rt.twake = 0;
        if xfer > 0 && err.is_ok() { let _ = self.update_state(&mut rt); }
        drop(rt);
        self.flush_stop();
        drop(op);
        if xfer > 0 { Ok(xfer) } else { err.map(|_| 0) }
    }

    fn xferi(&self, f: &File, arg: u64) -> KResult<i64> {
        if self.st.lock().state == OPEN { return Err(EBADFD) }
        uaccess::write(arg, &0i64)?;
        let buf: u64 = uaccess::read(arg + 8)?;
        let frames: u64 = uaccess::read(arg + 16)?;
        let r = self.xfer(f, buf, frames);
        let v: i64 = match r { Ok(n) => n as i64, Err(e) => -(e.0 as i64) };
        uaccess::write(arg, &v)?;
        r.map(|_| 0)
    }

    // ---------------- info ----------------

    /// struct snd_pcm_info
    pub fn info_bytes(&self) -> [u8; 288] {
        let m = &self.meta;
        let mut b = [0u8; 288];
        b[0..4].copy_from_slice(&m.device.to_le_bytes());
        b[8..12].copy_from_slice(&(m.stream as u32).to_le_bytes());
        b[12..16].copy_from_slice(&m.card.to_le_bytes());
        super::ctl::cpy(&mut b[16..80], &m.id);
        super::ctl::cpy(&mut b[80..160], &m.name);
        super::ctl::cpy(&mut b[160..192], &m.subname);
        b[192..196].copy_from_slice(&m.dev_class.to_le_bytes());
        b[196..200].copy_from_slice(&m.dev_subclass.to_le_bytes());
        b[200..204].copy_from_slice(&1u32.to_le_bytes());
        let avail = !self.opened.load(Ordering::Relaxed) as u32;
        b[204..208].copy_from_slice(&avail.to_le_bytes());
        b
    }

    pub fn info_text(&self) -> String {
        let m = &self.meta;
        alloc::format!("card: {}\ndevice: {}\nsubdevice: 0\nstream: {}\nid: {}\nname: {}\nsubname: {}\nclass: {}\nsubclass: {}\nsubdevices_count: 1\nsubdevices_avail: {}\n",
            m.card, m.device, if m.stream == PLAYBACK { "PLAYBACK" } else { "CAPTURE" }, m.id, m.name, m.subname, m.dev_class, m.dev_subclass,
            !self.opened.load(Ordering::Relaxed) as u32)
    }
    pub fn hw_params_text(&self) -> String {
        if !self.opened.load(Ordering::Relaxed) { return "closed\n".into() }
        let rt = self.st.lock();
        if rt.state == OPEN { return "no setup\n".into() }
        alloc::format!("access: {}\nformat: {}\nsubformat: {}\nchannels: {}\nrate: {} ({}/{})\nperiod_size: {}\nbuffer_size: {}\n",
            ACCESS_NAMES.get(rt.access as usize).unwrap_or(&"?"), format_name(rt.format), if rt.subformat == 0 { "STD" } else { "MSBITS_MAX" },
            rt.channels, rt.rate, rt.rate_num, rt.rate_den, rt.period_size, rt.buffer_size)
    }
    pub fn sw_params_text(&self) -> String {
        if !self.opened.load(Ordering::Relaxed) { return "closed\n".into() }
        let rt = self.st.lock();
        if rt.state == OPEN { return "no setup\n".into() }
        alloc::format!("tstamp_mode: {}\nperiod_step: {}\navail_min: {}\nstart_threshold: {}\nstop_threshold: {}\nsilence_threshold: {}\nsilence_size: {}\nboundary: {}\n",
            if rt.tstamp_mode == TSTAMP_ENABLE { "ENABLE" } else { "NONE" }, rt.period_step, rt.avail_min, rt.start_threshold,
            rt.stop_threshold, rt.silence_threshold, rt.silence_size, rt.boundary)
    }
    pub fn status_text(&self) -> String {
        if !self.opened.load(Ordering::Relaxed) { return "closed\n".into() }
        let rt = self.st.lock();
        let t = rt.trigger_ns;
        alloc::format!("state: {}\nowner_pid   : {}\ntrigger_time: {}.{:09}\ntstamp      : {}.{:09}\ndelay       : {}\navail       : {}\navail_max   : {}\n-----\nhw_ptr      : {}\nappl_ptr    : {}\n",
            STATE_NAMES[rt.state as usize], rt.owner_pid, t / 1_000_000_000, t % 1_000_000_000, rt.tstamp_ns / 1_000_000_000, rt.tstamp_ns % 1_000_000_000,
            if self.running(&rt) { self.calc_delay(&rt) } else { 0 }, self.avail(&rt), rt.avail_max, rt.hw_ptr, rt.appl_ptr)
    }

    // ---------------- open / release ----------------

    fn open(&self) -> KResult<()> {
        if self.opened.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() { return Err(EBUSY) }
        *self.st.lock() = Rt::new();
        self.st.lock().owner_pid = crate::task::current().pid();
        self.backend.sync_stop();
        if let Err(e) = self.backend.open() { self.opened.store(false, Ordering::Release); return Err(e) }
        Ok(())
    }
    /// snd_pcm_release_substream: drop, hw_free, close.
    fn release(&self) {
        let _op = self.op.lock();
        let _ = self.drop_();
        self.backend.sync_stop();
        let had = self.st.lock().state != OPEN;
        if had { let _ = self.backend.hw_free(); }
        *self.st.lock() = Rt::new();
        self.opened.store(false, Ordering::Release);
    }

    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if (cmd >> 8) & 0xff != b'A' as u32 { return Err(ENOTTY) }
        match cmd {
            IOCTL_PVERSION => { uaccess::write(arg, &PCM_VERSION)?; return Ok(0) }
            IOCTL_INFO => { uaccess::copy_to_user(arg, &self.info_bytes())?; return Ok(0) }
            IOCTL_TSTAMP => return Ok(0),
            IOCTL_TTSTAMP => {
                let v: i32 = uaccess::read(arg)?;
                if !(0..=2).contains(&v) { return Err(EINVAL) }
                self.st.lock().tstamp_type = v as u32;
                return Ok(0);
            }
            IOCTL_USER_PVERSION => { let v: u32 = uaccess::read(arg)?; self.st.lock().user_pversion = v; return Ok(0) }
            IOCTL_WRITEI_FRAMES if self.is_playback() => return self.xferi(f, arg),
            IOCTL_READI_FRAMES if !self.is_playback() => return self.xferi(f, arg),
            IOCTL_WRITEI_FRAMES | IOCTL_READI_FRAMES => return Err(ENOTTY),
            IOCTL_DRAIN => {
                let _op = self.op.lock();
                if self.st.lock().state == OPEN { return Err(EBADFD) }
                self.flush_stop();
                return self.drain(f);
            }
            _ => {}
        }
        let _op = self.op.lock();
        self.flush_stop();
        let r = match cmd {
            IOCTL_HW_REFINE => self.hw_refine(arg),
            IOCTL_HW_PARAMS => self.hw_params(arg),
            IOCTL_HW_FREE => self.hw_free(),
            IOCTL_SW_PARAMS => self.sw_params(arg),
            IOCTL_STATUS => self.status(arg, false),
            IOCTL_STATUS_EXT => self.status(arg, true),
            IOCTL_CHANNEL_INFO => {
                let ch: u32 = uaccess::read(arg)?;
                let rt = self.st.lock();
                if rt.state == OPEN { return Err(EBADFD) }
                if ch >= rt.channels { return Err(EINVAL) }
                let w = params::phys_width(rt.format).ok_or(EINVAL)?;
                let mut b = [0u8; 24];
                b[0..4].copy_from_slice(&ch.to_le_bytes());
                if rt.info & params::INFO_MMAP == 0 { b[8..16].copy_from_slice(&(-1i64).to_le_bytes()); }
                else {
                    b[16..20].copy_from_slice(&(ch * w).to_le_bytes());
                    b[20..24].copy_from_slice(&(rt.channels * w).to_le_bytes());
                }
                drop(rt);
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            IOCTL_PREPARE => self.prepare(f),
            IOCTL_RESET => {
                let mut rt = self.st.lock();
                if !matches!(rt.state, RUNNING | PREPARED | PAUSED | SUSPENDED) { return Err(EBADFD) }
                self.do_reset(&mut rt);
                rt.appl_ptr = rt.hw_ptr;
                if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
                Ok(0)
            }
            IOCTL_START => { let rt = self.st.lock(); self.start(rt, RUNNING).map(|_| 0) }
            IOCTL_DROP => self.drop_(),
            IOCTL_PAUSE => self.pause(arg != 0),
            IOCTL_RESUME => Err(ENOSYS),
            IOCTL_XRUN => {
                let mut rt = self.st.lock();
                match rt.state { XRUN => Ok(0), RUNNING => { self.xrun(&mut rt); Ok(0) } _ => Err(EBADFD) }
            }
            IOCTL_HWSYNC => { let mut rt = self.st.lock(); self.hwsync(&mut rt).map(|_| 0) }
            IOCTL_DELAY => {
                let d = { let mut rt = self.st.lock(); self.hwsync(&mut rt)?; self.calc_delay(&rt) };
                uaccess::write(arg, &d)?;
                Ok(0)
            }
            IOCTL_SYNC_PTR => self.sync_ptr(arg),
            IOCTL_REWIND | IOCTL_FORWARD => {
                let frames: u64 = uaccess::read(arg)?;
                uaccess::write(arg, &0u64)?;
                let res: KResult<i64> = if frames == 0 { Ok(0) } else {
                    let mut rt = self.st.lock();
                    match self.hwsync(&mut rt) {
                        Err(e) => Err(e),
                        Ok(()) if cmd == IOCTL_REWIND => {
                            let avail = self.hw_avail(&rt) as i64;
                            if avail <= 0 { Ok(0) } else {
                                let n = frames.min(avail as u64);
                                let mut a = rt.appl_ptr as i64 - n as i64;
                                if a < 0 { a += rt.boundary as i64; }
                                Ok(if self.apply_appl_ptr(&mut rt, a as u64).is_ok() { n as i64 } else { 0 })
                            }
                        }
                        Ok(()) => {
                            let avail = self.avail(&rt) as i64;
                            if avail <= 0 { Ok(0) } else {
                                let n = frames.min(avail as u64);
                                let mut a = rt.appl_ptr + n;
                                if a >= rt.boundary { a -= rt.boundary; }
                                self.apply_appl_ptr(&mut rt, a).map(|_| n as i64)
                            }
                        }
                    }
                };
                let v = match res { Ok(n) => n, Err(e) => -(e.0 as i64) };
                uaccess::write(arg, &v)?;
                res.map(|_| 0)
            }
            IOCTL_WRITEN_FRAMES | IOCTL_READN_FRAMES => Err(EINVAL), // non-interleaved access is not offered
            IOCTL_LINK | IOCTL_UNLINK => Err(EOPNOTSUPP),
            _ => Err(ENOTTY),
        };
        self.flush_stop();
        r
    }

    fn poll(&self) -> u32 {
        let ok = if self.is_playback() { POLLOUT | POLLWRNORM } else { POLLIN | POLLRDNORM };
        let rt = self.st.lock();
        let avail = self.avail(&rt);
        match rt.state {
            RUNNING | PREPARED | PAUSED => if avail >= rt.avail_min { ok } else { 0 },
            DRAINING => if !self.is_playback() { if avail == 0 { ok | POLLERR } else { ok } } else { 0 },
            _ => ok | POLLERR,
        }
    }

    /// Ring page `idx` for the data mmap (offset 0), with a reference.
    fn page(&self, idx: u64) -> KResult<usize> {
        if idx >= MMAP_OFFSET_STATUS >> 12 { return Err(ENXIO) }
        let rt = self.st.lock();
        if rt.state == OPEN { return Err(EBADFD) }
        if rt.info & params::INFO_MMAP == 0 { return Err(ENXIO) }
        let ring = rt.ring.as_ref().ok_or(EINVAL)?;
        if idx as usize >= ring.npages { return Err(EINVAL) }
        let pfn = ring.pfn + idx as usize;
        frame::get(pfn);
        Ok(pfn)
    }
}

fn playback_avail(rt: &Rt) -> u64 {
    let mut a = rt.hw_ptr as i64 + rt.buffer_size as i64 - rt.appl_ptr as i64;
    if a < 0 { a += rt.boundary as i64; } else if a as u64 >= rt.boundary { a -= rt.boundary as i64; }
    a as u64
}
fn capture_avail(rt: &Rt) -> u64 {
    let mut a = rt.hw_ptr as i64 - rt.appl_ptr as i64;
    if a < 0 { a += rt.boundary as i64; }
    a as u64
}
fn update_silence_vars(rt: &mut Rt, ptr: u64, new_ptr: u64) {
    let mut delta = new_ptr as i64 - ptr as i64;
    if delta == 0 { return }
    if delta < 0 { delta += rt.boundary as i64; }
    if (delta as u64) < rt.silence_filled { rt.silence_filled -= delta as u64; } else { rt.silence_filled = 0; }
    rt.silence_start = new_ptr;
}
fn fill_silence_frames(rt: &Rt, ofs: u64, frames: u64) {
    let fb = rt.frame_bytes() as u64;
    if let Some(r) = rt.ring.as_ref() {
        let (o, n) = ((ofs * fb) as usize, (frames * fb) as usize);
        if o + n <= r.bytes { params::fill_silence(rt.format, r.bytes_mut(o, n)); }
    }
}
fn accessible(rt: &Rt) -> KResult<()> {
    match rt.state {
        PREPARED | RUNNING | PAUSED => Ok(()),
        XRUN => Err(EPIPE),
        SUSPENDED => Err(Errno(86)),
        _ => Err(EBADFD),
    }
}
fn put_ts(b: &mut [u8], ns: u64) {
    b[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
    b[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
}

const ACCESS_NAMES: [&str; 5] = ["MMAP_INTERLEAVED", "MMAP_NONINTERLEAVED", "MMAP_COMPLEX", "RW_INTERLEAVED", "RW_NONINTERLEAVED"];
fn format_name(f: u32) -> String {
    const N: [&str; 15] = ["S8", "U8", "S16_LE", "S16_BE", "U16_LE", "U16_BE", "S24_LE", "S24_BE", "U24_LE", "U24_BE",
        "S32_LE", "S32_BE", "U32_LE", "U32_BE", "FLOAT_LE"];
    N.get(f as usize).map(|s| String::from(*s)).unwrap_or_else(|| alloc::format!("{}", f))
}

/// An open PCM file (one per open(2) of /dev/snd/pcmC*D*{p,c}).
pub struct PcmFile { sub: Arc<Substream>, ino: u64, rdev: u64 }
impl PcmFile {
    pub fn new(sub: Arc<Substream>, rdev: u64) -> Arc<dyn Inode> { Arc::new(PcmFile { sub, ino: alloc_ino(), rdev }) }
}
impl Inode for PcmFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o660, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn on_open(&self, _flags: u32) -> KResult<()> { self.sub.open() }
    fn on_close(&self, _flags: u32) { self.sub.release() }
    fn ioctl(&self, f: &File, cmd: u32, arg: u64) -> KResult<i64> { self.sub.ioctl(f, cmd, arg) }
    fn poll(&self, _f: &File) -> u32 { self.sub.poll() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.sub.wq) }
    fn get_page(&self, idx: u64) -> KResult<usize> { self.sub.page(idx) }
    fn as_any(&self) -> &dyn Any { self }
}

#[allow(unused)]
const _: () = { let _ = CAPTURE; };
