//! virtio-net: one RX/TX queue pair, MSI-X, checksum and TCP segmentation
//! offload in both directions. Exposes an Ethernet frame interface.
//!
//! With HOST_TSO4 the stack hands over TCP segments of up to 64 KiB and the
//! host (vhost-net) cuts them; with GUEST_TSO4 the host delivers coalesced
//! segments of up to 64 KiB, so RX buffers are large and physically
//! contiguous (smoltcp wants one slice per frame).
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use crate::mm::{frame, p2v};
use crate::sync::{Once, SpinLock};
use crate::virtio::{Queue, Transport, F_VERSION_1};

const F_CSUM: u64 = 1 << 0;
const F_GUEST_CSUM: u64 = 1 << 1;
const F_MAC: u64 = 1 << 5;
const F_GUEST_TSO4: u64 = 1 << 7;
const F_HOST_TSO4: u64 = 1 << 11;
const F_STATUS: u64 = 1 << 16;

const HDR: usize = 12; // virtio_net_hdr with num_buffers (VERSION_1)
const HDR_F_NEEDS_CSUM: u8 = 1;
const GSO_TCPV4: u8 = 1;

/// Largest Ethernet frame handed to `send` when TSO is on (fits a 64 KiB buffer).
pub const TSO_FRAME: usize = 65536 - HDR;

struct Bufs { pa: Vec<u64>, size: usize }

struct Inner {
    rx: Queue,
    tx: Queue,
    rxb: Bufs,
    txb: Bufs,
}

pub struct NetDev {
    pub mac: [u8; 6],
    /// Host computes TCP/UDP checksums we leave partial; we trust its RX checksums.
    pub csum: bool,
    pub tso: bool,
    inner: SpinLock<Inner>,
    pub pending: AtomicBool,
    _t: Transport,
}

static DEV: Once<Arc<NetDev>> = Once::new();
pub fn get() -> Option<&'static Arc<NetDev>> { DEV.try_get() }

/// `n` physically contiguous, zeroed buffers of `size` bytes (a power of two).
fn alloc_bufs(n: usize, size: usize) -> Option<Bufs> {
    let mut pa = Vec::with_capacity(n);
    if size >= 4096 {
        let order = (size / 4096).trailing_zeros() as usize;
        for _ in 0..n {
            let pfn = frame::alloc_pages(order)?;
            frame::zero_pages(pfn, 1 << order);
            pa.push((pfn as u64) << 12);
        }
    } else {
        let per = 4096 / size;
        while pa.len() < n {
            let p = (frame::alloc_zeroed()? as u64) << 12;
            for k in 0..per { pa.push(p + (k * size) as u64); }
        }
        pa.truncate(n);
    }
    Some(Bufs { pa, size })
}

fn irq() {
    if let Some(d) = get() {
        d.pending.store(true, Ordering::Release);
        crate::inet::wake();
    }
}

pub fn probe() {
    let Some(pci) = crate::pci::devices().iter().find(|d| d.vendor == 0x1af4 && d.device == 0x1041).cloned() else { return };
    let Some(t) = Transport::new(pci.clone()) else { crate::println!("virtio-net: no modern interface"); return };
    let want = F_VERSION_1 | F_MAC | F_STATUS | F_CSUM | F_GUEST_CSUM | F_HOST_TSO4 | F_GUEST_TSO4;
    let Some(feat) = t.negotiate(want) else { crate::println!("virtio-net: feature negotiation failed"); return };
    let csum = feat & (F_CSUM | F_GUEST_CSUM) == F_CSUM | F_GUEST_CSUM;
    let tso = csum && feat & F_HOST_TSO4 != 0;
    let gtso = feat & F_GUEST_TSO4 != 0;
    let Some(vec) = crate::irq::alloc_msi(irq) else { return };
    // MSI-X entry 0 for both queues; config changes are not interrupt-driven
    if !pci.enable_msix(&[vec]) { crate::println!("virtio-net: no MSI-X"); return }
    t.config_msix(0xffff);
    // big RX buffers hold a coalesced 64 KiB segment (65550 B + header)
    let (rxn, rxsz) = if gtso { (64, 128 * 1024) } else { (256, 2048) };
    let (txn, txsz) = if tso { (128, 64 * 1024) } else { (256, 2048) };
    let (Some(mut rx), Some(tx)) = (t.queue(0, rxn, 0), t.queue(1, txn, 0)) else { return };
    let mut mac = [0u8; 6];
    if feat & F_MAC != 0 { for (i, m) in mac.iter_mut().enumerate() { *m = unsafe { core::ptr::read_volatile((t.device + i as u64) as *const u8) } } }
    let (Some(rxb), Some(txb)) = (alloc_bufs(rx.size() as usize, rxsz), alloc_bufs(tx.size() as usize, txsz)) else { return };
    // fill the RX ring before DRIVER_OK; descriptor id == buffer index on an empty ring
    for i in 0..rx.size() as usize {
        let id = rx.push(&[], &[(rxb.pa[i], rxsz as u32)]).unwrap();
        debug_assert_eq!(id as usize, i);
    }
    t.ready();
    rx.kick();
    crate::println!("virtio-net: {} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} msi {} csum {} tso {} gtso {}",
        pci.name(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], vec, csum, tso, gtso);
    DEV.set(Arc::new(NetDev { mac, csum, tso, inner: SpinLock::new(Inner { rx, tx, rxb, txb }), pending: AtomicBool::new(false), _t: t }));
}

/// Ones'-complement sum of big-endian 16-bit words.
fn sum16(b: &[u8], mut acc: u32) -> u32 {
    let mut i = 0;
    while i + 1 < b.len() { acc += u16::from_be_bytes([b[i], b[i + 1]]) as u32; i += 2; }
    if i < b.len() { acc += (b[i] as u32) << 8; }
    acc
}
fn fold(mut s: u32) -> u16 { while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); } s as u16 }

/// Fill the virtio-net header for a frame whose TCP/UDP checksum the host
/// completes (and, with `gso`, whose TCP payload the host segments).
fn offload_header(hdr: &mut [u8], frame: &mut [u8], gso: Option<u16>) {
    hdr.fill(0);
    if frame.len() < 34 || frame[12] != 0x08 || frame[13] != 0x00 { return }
    let ihl = ((frame[14] & 0xf) as usize) * 4;
    let proto = frame[23];
    let l4 = 14 + ihl;
    let tot = u16::from_be_bytes([frame[16], frame[17]]) as usize;
    let l4len = tot.saturating_sub(ihl);
    let off = match proto { 6 => 16, 17 => 6, _ => return };
    if frame.len() < l4 + off + 2 { return }
    // pseudo-header sum (source, destination, protocol, L4 length), not complemented
    let mut s = sum16(&frame[26..34], 0);
    s += proto as u32 + l4len as u32;
    let p = fold(s);
    if proto == 17 && p == 0 { return }
    frame[l4 + off..l4 + off + 2].copy_from_slice(&p.to_be_bytes());
    hdr[0] = HDR_F_NEEDS_CSUM;
    hdr[6..8].copy_from_slice(&(l4 as u16).to_le_bytes());   // csum_start
    hdr[8..10].copy_from_slice(&(off as u16).to_le_bytes()); // csum_offset
    if let (Some(mss), 6) = (gso, proto) {
        let thl = ((frame[l4 + 12] >> 4) as usize) * 4;
        hdr[1] = GSO_TCPV4;
        hdr[2..4].copy_from_slice(&((l4 + thl) as u16).to_le_bytes()); // hdr_len
        hdr[4..6].copy_from_slice(&mss.to_le_bytes());                 // gso_size
    }
}

impl NetDev {
    /// Hand the next received frame to `f`, then recycle its buffer. The device
    /// lock is dropped while `f` runs: smoltcp answers some frames (ACKs, ARP)
    /// from inside the callback through `send`.
    pub fn recv<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let (id, pa, len, size) = {
            let mut g = self.inner.lock();
            let (id, len) = g.rx.pop()?;
            let size = g.rxb.size;
            (id, g.rxb.pa[id as usize], (len as usize).min(size), size)
        };
        // the buffer stays ours until it is posted again below
        let frame = unsafe { core::slice::from_raw_parts(p2v(pa + HDR as u64) as *const u8, len.saturating_sub(HDR)) };
        let r = f(frame);
        let mut g = self.inner.lock();
        let nid = g.rx.push(&[], &[(pa, size as u32)]).unwrap();
        // descriptor ids and buffers need not match after reordering: remap
        if nid != id { g.rxb.pa.swap(nid as usize, id as usize); }
        g.rx.kick();
        Some(r)
    }

    /// Build a frame of `len` bytes in place with `f` and send it. `gso` is
    /// the TCP segment size for a frame larger than the MTU (TSO).
    pub fn send<R>(&self, len: usize, gso: Option<u16>, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let mut g = self.inner.lock();
        while g.tx.pop().is_some() {}
        if g.tx.num_free == 0 || len + HDR > g.txb.size { return None }
        // the free head is the descriptor push() will use
        let id = g.tx.peek_free();
        let pa = g.txb.pa[id as usize];
        let buf = unsafe { core::slice::from_raw_parts_mut(p2v(pa) as *mut u8, HDR + len) };
        let (hdr, frame) = buf.split_at_mut(HDR);
        let r = f(frame);
        if self.csum { offload_header(hdr, frame, gso) } else { hdr.fill(0) }
        let got = g.tx.push(&[(pa, (HDR + len) as u32)], &[]).unwrap();
        debug_assert_eq!(got, id);
        g.tx.kick();
        Some(r)
    }

    pub fn can_send(&self) -> bool { let g = self.inner.lock(); g.tx.num_free > 0 || g.tx.has_used() }
    pub fn has_rx(&self) -> bool { self.inner.lock().rx.has_used() }
    pub fn max_frame(&self) -> usize { if self.tso { TSO_FRAME } else { 1514 } }
}
