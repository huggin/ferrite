//! virtio-sound (PCI 1af4:1059): PCM playback and capture streams.
//!
//! At probe the driver asks the device for its streams (R_PCM_INFO) and
//! turns each into a PCM substream with Linux's virtio-snd capabilities, so
//! alsa-lib sees the same configuration space as on Linux.
//!
//! Data moves the way Linux's driver moves it: the ring buffer is split into
//! periods and each period is one I/O message on the tx (rx) queue: a
//! virtio_snd_pcm_xfer header, the period's bytes, a status word. START
//! queues every period in ring order; each completion advances the
//! hardware position by one period, tells the PCM core, and queues the next
//! period again while the stream runs. The device reports nothing finer than
//! completed periods, so the position moves in period steps. QEMU copies a
//! message's data when it starts playing it, not when it is queued, so a
//! period re-queued right after it completed carries whatever the
//! application writes into it before the device gets round to it.
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{Once, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};
use crate::virtio::{Queue, Transport, F_VERSION_1};
use super::params::{self, Constraints, Hw};
use super::pcm::{Backend, Meta, Setup, Substream, Trigger};
use super::{Card, Pcm, CAPTURE, PLAYBACK};

const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const S_OK: u32 = 0x8000;
const S_IO_ERR: u32 = 0x8003;

const Q_CONTROL: u16 = 0;
const Q_TX: u16 = 2;
const Q_RX: u16 = 3;
const NO_VECTOR: u16 = 0xffff;
/// offset of the asynchronous STOP request in a stream's header page
const STOP_SLOT: u64 = 2048;

/// VIRTIO_SND_PCM_FMT_* -> ALSA format
const V2A_FORMAT: [u32; 25] = [22, 20, 21, 0, 1, 2, 4, 40, 42, 36, 38, 32, 34, 25, 27, 6, 8, 10, 12, 14, 16, 48, 49, 50, 18];
/// VIRTIO_SND_PCM_RATE_* -> (SNDRV_PCM_RATE_* bit, rate)
const V2A_RATE: [(u32, u32); 14] = [(0, 5512), (1, 8000), (2, 11025), (3, 16000), (4, 22050), (5, 32000), (6, 44100), (7, 48000),
    (8, 64000), (9, 88200), (10, 96000), (11, 176400), (12, 192000), (14, 384000)];

// Linux's virtio-snd module defaults (pcm_buffer_ms, pcm_periods_min/max, pcm_period_ms_min/max)
const BUFFER_MS: u32 = 160;
const PERIODS_MIN: u32 = 2;
const PERIODS_MAX: u32 = 16;
const PERIOD_MS_MIN: u32 = 10;
const PERIOD_MS_MAX: u32 = 80;

/// One virtqueue and, per descriptor head, which stream and period it carries.
struct IoQueue { q: Queue, tok: Vec<(u16, u16)> }

struct Dev {
    _t: Transport,
    ctrl: SpinLock<Queue>,
    /// one page: request at 0, response at 2048
    ctrl_pa: u64,
    tx: SpinLock<IoQueue>,
    rx: SpinLock<IoQueue>,
    streams: Once<Vec<Arc<VStream>>>,
}

static DEV: Once<Arc<Dev>> = Once::new();

impl Dev {
    /// Send a control request and wait for the device's answer (polled:
    /// QEMU answers control requests right away).
    fn ctl(&self, req: &[u8], resp_len: usize) -> KResult<Vec<u8>> {
        let mut q = self.ctrl.lock();
        let va = p2v(self.ctrl_pa);
        unsafe {
            core::ptr::copy_nonoverlapping(req.as_ptr(), va as *mut u8, req.len());
            core::ptr::write_bytes((va + 2048) as *mut u8, 0, resp_len);
        }
        let id = q.push(&[(self.ctrl_pa, req.len() as u32)], &[(self.ctrl_pa + 2048, resp_len as u32)]).ok_or(EBUSY)?;
        q.kick();
        let deadline = crate::time::now() + 1_000_000_000;
        loop {
            // other completions are asynchronous requests (`ctl_async`): nothing waits for them
            if q.pop().is_some_and(|(done, _)| done == id) { break }
            if crate::time::now() > deadline { crate::println!("virtio-snd: control request {:#x} timed out", u32::from_le_bytes(req[0..4].try_into().unwrap())); return Err(EIO) }
            core::hint::spin_loop();
        }
        let resp = unsafe { core::slice::from_raw_parts((va + 2048) as *const u8, resp_len) }.to_vec();
        match u32::from_le_bytes(resp[0..4].try_into().unwrap()) {
            S_OK => Ok(resp),
            S_IO_ERR => Err(EIO),
            _ => Err(EINVAL),
        }
    }
    /// Queue a request without waiting for the answer (any context, like
    /// Linux's virtsnd_ctl_msg_send_async). The device works through the
    /// control queue in order, so a later synchronous request is answered
    /// after this one has taken effect. `slot_pa` holds 8 request bytes and
    /// 4 response bytes that stay untouched until the device answers.
    fn ctl_async(&self, slot_pa: u64, req: [u8; 8]) -> KResult<()> {
        let mut q = self.ctrl.lock();
        // whoever holds the lock is the only possible waiter, so everything used now is asynchronous
        while q.pop().is_some() {}
        unsafe { core::ptr::copy_nonoverlapping(req.as_ptr(), p2v(slot_pa) as *mut u8, 8) };
        q.push(&[(slot_pa, 8)], &[(slot_pa + 8, 4)]).ok_or(EBUSY)?;
        q.kick();
        Ok(())
    }
    fn pcm_cmd(&self, code: u32, sid: u32) -> KResult<()> {
        let mut r = [0u8; 8];
        r[0..4].copy_from_slice(&code.to_le_bytes());
        r[4..8].copy_from_slice(&sid.to_le_bytes());
        self.ctl(&r, 4).map(|_| ())
    }
}

/// One device stream: the PCM core's backend.
struct VStream {
    idx: usize,
    sid: u32,
    dir: usize,
    hw: Hw,
    sub: Once<Arc<Substream>>,
    setup: SpinLock<Option<Setup>>,
    /// hardware position in bytes inside the ring
    pos: AtomicUsize,
    frame_bytes: AtomicUsize,
    /// next period to queue, and messages the device holds
    tail: AtomicU32,
    inflight: AtomicU32,
    /// completions feed the PCM core and re-queue periods
    xfer: AtomicBool,
    /// stopped by a trigger: RELEASE is due before the next prepare/hw_params
    stopped: AtomicBool,
    paused: AtomicBool,
    msg_empty: WaitQueue,
    /// per period: xfer header (stream id) at i*16, status at i*16+8;
    /// the asynchronous STOP request at STOP_SLOT
    hdr_pa: u64,
}

fn dev() -> &'static Arc<Dev> { DEV.get() }

impl VStream {
    fn queue(&self) -> &SpinLock<IoQueue> { if self.dir == PLAYBACK { &dev().tx } else { &dev().rx } }

    /// Queue periods until the device holds all of them, in ring order.
    fn top_up(&self) {
        let Some(s) = *self.setup.lock() else { return };
        let mut q = self.queue().lock();
        let mut pushed = false;
        while self.inflight.load(Ordering::Acquire) < s.periods && q.q.num_free >= 3 {
            let i = self.tail.load(Ordering::Relaxed);
            let hdr = self.hdr_pa + i as u64 * 16;
            unsafe { core::ptr::write_volatile(p2v(hdr) as *mut u32, self.sid) };
            let data = (s.buf_pa + i as u64 * s.period_bytes as u64, s.period_bytes as u32);
            let id = if self.dir == PLAYBACK { q.q.push(&[(hdr, 4), data], &[(hdr + 8, 8)]) } else { q.q.push(&[(hdr, 4)], &[data, (hdr + 8, 8)]) };
            let Some(id) = id else { break };
            q.tok[id as usize] = (self.idx as u16, i as u16);
            self.inflight.fetch_add(1, Ordering::AcqRel);
            self.tail.store((i + 1) % s.periods, Ordering::Relaxed);
            pushed = true;
        }
        if pushed { q.q.kick(); }
    }

    /// A message came back from the device (interrupt context).
    fn complete(&self) {
        let Some(s) = *self.setup.lock() else { return };
        let p = (self.pos.load(Ordering::Relaxed) + s.period_bytes) % s.buffer_bytes.max(1);
        self.pos.store(p, Ordering::Release);
        let left = self.inflight.fetch_sub(1, Ordering::AcqRel) - 1;
        if self.xfer.load(Ordering::Acquire) {
            let running = self.sub.try_get().map(|sub| sub.period_elapsed()).unwrap_or(false);
            if running && self.xfer.load(Ordering::Acquire) { self.top_up(); }
        }
        if left == 0 { self.msg_empty.wake_all(); }
    }
}

impl Backend for VStream {
    fn hw(&self) -> Hw { self.hw }
    fn constrain(&self, c: &mut Constraints) { c.integer(params::PERIODS) }
    /// STOP goes out without waiting for the device, so the core may stop
    /// the stream from the interrupt handler the moment it finds an xrun or
    /// the end of a drain (Linux gets the same promptness from a work item).
    fn nonatomic(&self) -> bool { false }
    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if self.inflight.load(Ordering::Acquire) != 0 { return Err(EBADFD) }
        let vfmt = V2A_FORMAT.iter().position(|&f| f == s.format).ok_or(EINVAL)?;
        let vrate = V2A_RATE.iter().position(|&(_, r)| r == s.rate).ok_or(EINVAL)?;
        let mut r = [0u8; 24];
        r[0..4].copy_from_slice(&R_PCM_SET_PARAMS.to_le_bytes());
        r[4..8].copy_from_slice(&self.sid.to_le_bytes());
        r[8..12].copy_from_slice(&(s.buffer_bytes as u32).to_le_bytes());
        r[12..16].copy_from_slice(&(s.period_bytes as u32).to_le_bytes());
        r[20] = s.channels as u8;
        r[21] = vfmt as u8;
        r[22] = vrate as u8;
        dev().ctl(&r, 4)?;
        *self.setup.lock() = Some(*s);
        self.frame_bytes.store(s.frame_bytes.max(1), Ordering::Relaxed);
        Ok(())
    }
    fn hw_free(&self) -> KResult<()> {
        if self.inflight.load(Ordering::Acquire) == 0 { *self.setup.lock() = None; }
        Ok(())
    }
    fn prepare(&self) -> KResult<()> {
        if self.inflight.load(Ordering::Acquire) != 0 { return Err(EBADFD) }
        self.pos.store(0, Ordering::Relaxed);
        self.tail.store(0, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        dev().pcm_cmd(R_PCM_PREPARE, self.sid)
    }
    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                self.xfer.store(true, Ordering::Release);
                self.paused.store(false, Ordering::Relaxed);
                self.top_up();
                let r = dev().pcm_cmd(R_PCM_START, self.sid);
                if r.is_err() { self.xfer.store(false, Ordering::Release); }
                r
            }
            Trigger::Stop | Trigger::PausePush => {
                self.xfer.store(false, Ordering::Release);
                let was_paused = self.paused.swap(t == Trigger::PausePush, Ordering::Relaxed);
                if t == Trigger::Stop { self.stopped.store(true, Ordering::Relaxed); }
                // a paused stream is already stopped on the device
                if was_paused { return Ok(()) }
                let mut r = [0u8; 8];
                r[0..4].copy_from_slice(&R_PCM_STOP.to_le_bytes());
                r[4..8].copy_from_slice(&self.sid.to_le_bytes());
                dev().ctl_async(self.hdr_pa + STOP_SLOT, r)
            }
        }
    }
    /// virtsnd_pcm_sync_stop: RELEASE makes the device hand back every queued message.
    fn sync_stop(&self) {
        if !self.stopped.swap(false, Ordering::AcqRel) { return }
        if dev().pcm_cmd(R_PCM_RELEASE, self.sid).is_err() { return }
        let deadline = crate::time::now() + 1_000_000_000;
        let r = wait_until(&[&self.msg_empty], Some(deadline), || if self.inflight.load(Ordering::Acquire) == 0 { Some(()) } else { None });
        if r.is_err() { crate::println!("virtio-snd: SID {}: failed to flush I/O queue", self.sid); }
    }
    fn pointer(&self) -> usize { self.pos.load(Ordering::Acquire) / self.frame_bytes.load(Ordering::Relaxed).max(1) }
}

fn irq() {
    let Some(d) = DEV.try_get() else { return };
    let Some(streams) = d.streams.try_get() else { return };
    for q in [&d.tx, &d.rx] {
        loop {
            let item = { let mut g = q.lock(); g.q.pop().map(|(id, _)| g.tok[id as usize]) };
            let Some((si, _period)) = item else { break };
            if let Some(s) = streams.get(si as usize) { s.complete(); }
        }
    }
}

/// virtsnd_pcm_build_hw
fn build_hw(info: &[u8]) -> Option<Hw> {
    let formats = u64::from_le_bytes(info[8..16].try_into().unwrap());
    let rates = u64::from_le_bytes(info[16..24].try_into().unwrap());
    let (ch_min, ch_max) = (info[25] as u32, info[26] as u32);
    if ch_min == 0 || ch_min > ch_max { return None }
    let mut hw = Hw {
        info: params::INFO_MMAP | params::INFO_MMAP_VALID | params::INFO_BATCH | params::INFO_BLOCK_TRANSFER
            | params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS | params::INFO_SYNC_APPLPTR,
        channels_min: ch_min, channels_max: ch_max, periods_min: PERIODS_MIN, periods_max: PERIODS_MAX, ..Default::default()
    };
    let (mut smin, mut smax) = (0u32, 0u32);
    for (i, &f) in V2A_FORMAT.iter().enumerate() {
        if formats & (1 << i) == 0 { continue }
        let bytes = params::phys_width(f).unwrap_or(0) / 8;
        if smin == 0 || smin > bytes { smin = bytes; }
        if smax < bytes { smax = bytes; }
        hw.formats |= 1 << f;
    }
    for (i, &(bit, rate)) in V2A_RATE.iter().enumerate() {
        if rates & (1 << i) == 0 { continue }
        if hw.rate_min == 0 || hw.rate_min > rate { hw.rate_min = rate; }
        if hw.rate_max < rate { hw.rate_max = rate; }
        hw.rates |= 1 << bit;
    }
    if hw.formats == 0 || hw.rates == 0 { return None }
    hw.buffer_bytes_max = (smax * ch_max * BUFFER_MS * (hw.rate_max / 1000)).next_multiple_of(4096);
    hw.period_bytes_min = smin * ch_min * PERIOD_MS_MIN * (hw.rate_min / 1000);
    hw.period_bytes_max = smax * ch_max * PERIOD_MS_MAX * (hw.rate_max / 1000);
    Some(hw)
}

pub fn probe() {
    let devs = crate::pci::devices();
    let Some(pci) = devs.iter().find(|d| d.vendor == 0x1af4 && d.device == 0x1059).cloned() else { return };
    // Linux names virtio devices virtio0, virtio1, ... in probe order
    let vidx = devs.iter().take_while(|d| !Arc::ptr_eq(d, &pci)).filter(|d| d.vendor == 0x1af4 && (0x1000..0x107f).contains(&d.device)).count();
    let Some(t) = Transport::new(pci.clone()) else { crate::println!("virtio-snd: no modern interface"); return };
    if t.negotiate(F_VERSION_1).is_none() { crate::println!("virtio-snd: feature negotiation failed"); return }
    let nstreams = unsafe { core::ptr::read_volatile((t.device + 4) as *const u32) } as usize;
    let Some(vec) = crate::irq::alloc_msi(irq) else { return };
    if !pci.enable_msix(&[vec]) { crate::println!("virtio-snd: no MSI-X"); return }
    t.config_msix(NO_VECTOR);
    let (Some(ctrl), Some(tx), Some(rx)) = (t.queue(Q_CONTROL, 64, NO_VECTOR), t.queue(Q_TX, 256, 0), t.queue(Q_RX, 256, 0)) else {
        crate::println!("virtio-snd: queue setup failed"); return
    };
    let Some(cpfn) = frame::alloc_zeroed() else { return };
    let (txn, rxn) = (tx.size() as usize, rx.size() as usize);
    t.ready();
    let d = Arc::new(Dev { _t: t, ctrl: SpinLock::new(ctrl), ctrl_pa: (cpfn as u64) << 12,
        tx: SpinLock::new(IoQueue { q: tx, tok: vec![(0, 0); txn] }), rx: SpinLock::new(IoQueue { q: rx, tok: vec![(0, 0); rxn] }), streams: Once::new() });
    DEV.set(d.clone());

    // R_PCM_INFO for all streams (32 bytes each; the response page holds 63)
    let n = nstreams.min(63);
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&R_PCM_INFO.to_le_bytes());
    req[8..12].copy_from_slice(&(n as u32).to_le_bytes());
    req[12..16].copy_from_slice(&32u32.to_le_bytes());
    let info = match d.ctl(&req, 4 + 32 * n) { Ok(r) => r, Err(e) => { crate::println!("virtio-snd: PCM_INFO failed: {:?}", e); return } };
    let card_no = super::next_card_number();
    let mut streams = Vec::new();
    let mut pcms: Vec<Pcm> = Vec::new();
    for i in 0..n {
        let inf = &info[4 + 32 * i..4 + 32 * (i + 1)];
        let Some(hw) = build_hw(inf) else { crate::println!("virtio-snd: SID {}: unusable stream", i); continue };
        let nid = u32::from_le_bytes(inf[0..4].try_into().unwrap());
        let dir = if inf[24] == 0 { PLAYBACK } else { CAPTURE };
        let Some(hpfn) = frame::alloc_zeroed() else { return };
        let vs = Arc::new(VStream { idx: streams.len(), sid: i as u32, dir, hw, sub: Once::new(), setup: SpinLock::new(None),
            pos: AtomicUsize::new(0), frame_bytes: AtomicUsize::new(1), tail: AtomicU32::new(0), inflight: AtomicU32::new(0),
            xfer: AtomicBool::new(false), stopped: AtomicBool::new(false), paused: AtomicBool::new(false), msg_empty: WaitQueue::new(),
            hdr_pa: (hpfn as u64) << 12 });
        // one PCM device per HDA function node id, numbered by it (snd_pcm_new(card, id, nid, ...))
        let pi = match pcms.iter().position(|p| p.device == nid) {
            Some(x) => x,
            None => {
                pcms.push(Pcm { device: nid, id: "virtio-snd".into(), name: alloc::format!("VirtIO PCM {}", nid), dev_class: 0, dev_subclass: 0, streams: [None, None] });
                pcms.len() - 1
            }
        };
        if pcms[pi].streams[dir].is_some() { crate::println!("virtio-snd: SID {}: only one substream per direction", i); continue }
        let meta = Meta { card: card_no, device: nid, stream: dir, id: "virtio-snd".into(), name: alloc::format!("VirtIO PCM {}", nid),
            subname: "subdevice #0".into(), dev_class: 0, dev_subclass: 0 };
        let sub = Substream::new(meta, vs.clone());
        vs.sub.set(sub.clone());
        pcms[pi].streams[dir] = Some(sub);
        crate::println!("virtio-snd: SID {} {} nid {} formats {:#x} rates {:#x} channels {}-{}", i,
            if dir == PLAYBACK { "playback" } else { "capture" }, nid, hw.formats, hw.rates, hw.channels_min, hw.channels_max);
        streams.push(vs);
    }
    d.streams.set(streams);
    let shortname = "VirtIO SoundCard";
    super::register_card(Card {
        number: card_no,
        id: super::card_id_from_name(shortname),
        driver: "virtio-snd".into(),
        shortname: shortname.into(),
        longname: alloc::format!("{} at pci/{}/virtio{}", shortname, pci.name(), vidx),
        mixername: alloc::string::String::new(),
        components: alloc::string::String::new(),
        pcms,
    });
    crate::println!("virtio-snd: {} msi {} card {}", pci.name(), vec, card_no);
}
