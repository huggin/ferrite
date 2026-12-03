//! virtio-net: one RX/TX queue pair, mergeable RX buffers, MSI-X.
//! Exposes a raw Ethernet frame interface to the IP stack.
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use crate::mm::{frame, p2v};
use crate::sync::{Once, SpinLock};
use crate::virtio::{Queue, Transport, F_VERSION_1};

const F_MAC: u64 = 1 << 5;
const F_MRG_RXBUF: u64 = 1 << 15;
const F_STATUS: u64 = 1 << 16;

const HDR: usize = 12; // virtio_net_hdr with num_buffers (VERSION_1)
const BUF: usize = 2048;
const QSIZE: u16 = 256;

struct Bufs { pa: Vec<u64> } // one 2 KiB buffer per descriptor slot, indexed by head id

struct Inner {
    rx: Queue,
    tx: Queue,
    rxb: Bufs,
    txb: Bufs,
    tx_inflight: Vec<bool>,
}

pub struct NetDev {
    pub mac: [u8; 6],
    inner: SpinLock<Inner>,
    pub pending: AtomicBool,
    _t: Transport,
}

static DEV: Once<Arc<NetDev>> = Once::new();
pub fn get() -> Option<&'static Arc<NetDev>> { DEV.try_get() }

fn alloc_bufs(n: usize) -> Option<Bufs> {
    let mut pa = Vec::with_capacity(n);
    for _ in 0..n.div_ceil(2) {
        let p = (frame::alloc_zeroed()? as u64) << 12;
        pa.push(p);
        pa.push(p + BUF as u64);
    }
    pa.truncate(n);
    Some(Bufs { pa })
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
    let Some(feat) = t.negotiate(F_VERSION_1 | F_MAC | F_STATUS) else { crate::println!("virtio-net: feature negotiation failed"); return };
    let Some(vec) = crate::irq::alloc_msi(irq) else { return };
    // MSI-X entry 0 for both queues; config changes are not interrupt-driven
    if !pci.enable_msix(&[vec]) { crate::println!("virtio-net: no MSI-X"); return }
    t.config_msix(0xffff);
    let (Some(mut rx), Some(tx)) = (t.queue(0, QSIZE, 0), t.queue(1, QSIZE, 0)) else { return };
    let mut mac = [0u8; 6];
    if feat & F_MAC != 0 { for (i, m) in mac.iter_mut().enumerate() { *m = unsafe { core::ptr::read_volatile((t.device + i as u64) as *const u8) } } }
    let (Some(rxb), Some(txb)) = (alloc_bufs(rx.size() as usize), alloc_bufs(tx.size() as usize)) else { return };
    // fill the RX ring; descriptor id == buffer index because the ring starts empty
    for i in 0..rx.size() as usize {
        let id = rx.push(&[], &[(rxb.pa[i], BUF as u32)]).unwrap();
        debug_assert_eq!(id as usize, i);
    }
    let txn = tx.size() as usize;
    t.ready();
    rx.kick();
    crate::println!("virtio-net: {} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} msi {} features {:#x}",
        pci.name(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], vec, feat);
    DEV.set(Arc::new(NetDev { mac, inner: SpinLock::new(Inner { rx, tx, rxb, txb, tx_inflight: alloc::vec![false; txn] }), pending: AtomicBool::new(false), _t: t }));
}

impl NetDev {
    /// Hand the next received frame to `f`, then recycle its buffer.
    /// The device lock is dropped while `f` runs: smoltcp answers some frames
    /// (ACKs, ARP) from inside the callback through `send`.
    pub fn recv<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let (id, pa, len) = {
            let mut g = self.inner.lock();
            let (id, len) = g.rx.pop()?;
            (id, g.rxb.pa[id as usize], (len as usize).min(BUF))
        };
        // the buffer stays ours until it is posted again below
        let frame = unsafe { core::slice::from_raw_parts(p2v(pa + HDR as u64) as *const u8, len.saturating_sub(HDR)) };
        let r = f(frame);
        let mut g = self.inner.lock();
        let nid = g.rx.push(&[], &[(pa, BUF as u32)]).unwrap();
        // descriptor ids and buffers need not match after reordering: remap
        if nid != id { g.rxb.pa.swap(nid as usize, id as usize); }
        g.rx.kick();
        Some(r)
    }

    /// Build a frame of `len` bytes in place with `f` and send it.
    pub fn send<R>(&self, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let mut g = self.inner.lock();
        while let Some((id, _)) = g.tx.pop() { g.tx_inflight[id as usize] = false; }
        if g.tx.num_free == 0 || len + HDR > BUF { return None }
        // the free head is the descriptor push() will use
        let id = g.tx.peek_free();
        let pa = g.txb.pa[id as usize];
        let buf = unsafe { core::slice::from_raw_parts_mut(p2v(pa) as *mut u8, HDR + len) };
        buf[..HDR].fill(0);
        let r = f(&mut buf[HDR..]);
        let got = g.tx.push(&[(pa, (HDR + len) as u32)], &[]).unwrap();
        debug_assert_eq!(got, id);
        g.tx_inflight[id as usize] = true;
        g.tx.kick();
        Some(r)
    }

    pub fn can_send(&self) -> bool { let g = self.inner.lock(); g.tx.num_free > 0 || g.tx.has_used() }
    pub fn has_rx(&self) -> bool { self.inner.lock().rx.has_used() }
}
