//! Native PCIe NVMe 1.4/2.0 block driver (`/dev/nvme0n1`, block major 259).
//!
//! Architecture:
//! - Direct PCIe class `0x010802` probe (respects `pci.rs` bare-metal blocklist).
//! - Admin SQ/CQ (64 entries) for Identify Controller/Namespace & Queue creation.
//! - One lock-free per-CPU I/O SQ/CQ pair (`CachePadded<SpinLock<IoQueue>>`, up to
//!   16 queues) with PRP1/PRP2 scatter-gather lists (up to 256 KiB per command),
//!   Phase Tag completion detection, and MSI-X/MSI interrupt wakeups.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use crate::arch::{gdt, smp};
use crate::blk::{self, BlockDevice};
use crate::errno::*;
use crate::mm::{frame, p2v};
use crate::sync::{CachePadded, SpinLock};
use crate::task::wait::{wait_until, WaitQueue};

const ADMIN_DEPTH: usize = 64;
const IO_DEPTH: usize = 64;
const MAX_IO_QUEUES: usize = 16;
// Per-queue contiguous DMA bounce buffer: 256 KiB (order 6 = 64 pages, fits easily in 1 PRP list page!)
const DMA_ORDER: usize = 6;
const DMA_BYTES: usize = 4096 << DMA_ORDER; // 256 KiB

// BAR0 Controller Registers
const REG_CAP: usize = 0x00;
const REG_CC: usize = 0x14;
const REG_CSTS: usize = 0x1C;
const REG_AQA: usize = 0x24;
const REG_ASQ: usize = 0x28;
const REG_ACQ: usize = 0x30;
const REG_DBS: usize = 0x1000;

// Admin Opcodes
const ADM_CREATE_IOSQ: u8 = 0x01;
const ADM_CREATE_IOCQ: u8 = 0x05;
const ADM_IDENTIFY: u8 = 0x06;
const ADM_SET_FEATURES: u8 = 0x09;

// NVM I/O Opcodes
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sqe {
    cdw0: u32,
    nsid: u32,
    rsvd: [u32; 2],
    mptr: u64,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Cqe {
    result: u32,
    rsvd: u32,
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    status: u16,
}

struct QueueRing {
    qid: u16,
    depth: u16,
    sq_pa: u64,
    sq_va: u64,
    cq_pa: u64,
    cq_va: u64,
    sq_tail: u16,
    cq_head: u16,
    phase: u16,
    next_cid: u16,
    sq_db: u64,
    cq_db: u64,
}

impl QueueRing {
    fn new(qid: u16, depth: u16, bar_va: u64, db_stride: usize) -> Option<Self> {
        let sq_pfn = frame::alloc_zeroed()?;
        let cq_pfn = frame::alloc_zeroed()?;
        let sq_pa = (sq_pfn as u64) << 12;
        let cq_pa = (cq_pfn as u64) << 12;
        let sq_db = bar_va + (REG_DBS + (2 * qid as usize) * db_stride) as u64;
        let cq_db = bar_va + (REG_DBS + (2 * qid as usize + 1) * db_stride) as u64;
        Some(Self {
            qid,
            depth,
            sq_pa,
            sq_va: p2v(sq_pa),
            cq_pa,
            cq_va: p2v(cq_pa),
            sq_tail: 0,
            cq_head: 0,
            phase: 1,
            next_cid: 1,
            sq_db,
            cq_db,
        })
    }

    #[inline]
    fn submit(&mut self, mut sqe: Sqe) -> u16 {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1).max(1);
        sqe.cdw0 = (sqe.cdw0 & 0x0000_ffff) | ((cid as u32) << 16);
        let idx = self.sq_tail as usize;
        unsafe {
            let slot = (self.sq_va as *mut Sqe).add(idx);
            core::ptr::write_volatile(slot, sqe);
        }
        self.sq_tail = (self.sq_tail + 1) % self.depth;
        fence(Ordering::Release);
        unsafe { core::ptr::write_volatile(self.sq_db as *mut u32, self.sq_tail as u32) };
        cid
    }

    #[inline]
    fn peek_cqe(&self) -> Option<Cqe> {
        let cqe = unsafe { core::ptr::read_volatile((self.cq_va as *const Cqe).add(self.cq_head as usize)) };
        if (cqe.status & 1) == self.phase {
            fence(Ordering::Acquire);
            Some(cqe)
        } else {
            None
        }
    }

    #[inline]
    fn pop_cqe(&mut self) -> Option<Cqe> {
        let cqe = self.peek_cqe()?;
        self.cq_head += 1;
        if self.cq_head >= self.depth {
            self.cq_head = 0;
            self.phase ^= 1;
        }
        unsafe { core::ptr::write_volatile(self.cq_db as *mut u32, self.cq_head as u32) };
        Some(cqe)
    }

    fn poll_complete(&mut self, cid: u16, timeout_ms: u64) -> KResult<Cqe> {
        let deadline = crate::time::now() + timeout_ms * 1_000_000;
        loop {
            if let Some(cqe) = self.pop_cqe() {
                if cqe.cid == cid {
                    let sc = (cqe.status >> 1) & 0x7fff;
                    return if sc == 0 { Ok(cqe) } else { Err(EIO) };
                }
            }
            if crate::time::now() >= deadline {
                return Err(ETIMEDOUT);
            }
            core::hint::spin_loop();
        }
    }
}

struct IoQueue {
    ring: QueueRing,
    dma_pa: u64,
    dma_va: u64,
    prp_pa: u64,
    prp_va: u64,
}

impl IoQueue {
    fn new(qid: u16, bar_va: u64, db_stride: usize) -> Option<Self> {
        let ring = QueueRing::new(qid, IO_DEPTH as u16, bar_va, db_stride)?;
        let dma_pfn = frame::alloc_pages(DMA_ORDER)?;
        let prp_pfn = frame::alloc_zeroed()?;
        let dma_pa = (dma_pfn as u64) << 12;
        let prp_pa = (prp_pfn as u64) << 12;
        Some(Self {
            ring,
            dma_pa,
            dma_va: p2v(dma_pa),
            prp_pa,
            prp_va: p2v(prp_pa),
        })
    }

    /// Build PRP1/PRP2 (using `prp_va` list for transfers > 2 pages).
    fn setup_prp(&self, sqe: &mut Sqe, bytes: usize) {
        sqe.prp1 = self.dma_pa;
        let pages = bytes.div_ceil(4096);
        if pages <= 1 {
            sqe.prp2 = 0;
        } else if pages == 2 {
            sqe.prp2 = self.dma_pa + 4096;
        } else {
            let list = unsafe { core::slice::from_raw_parts_mut(self.prp_va as *mut u64, pages - 1) };
            for i in 0..(pages - 1) {
                list[i] = self.dma_pa + ((i + 1) as u64) * 4096;
            }
            sqe.prp2 = self.prp_pa;
        }
    }
}

struct NvmeCtrl {
    bar_va: u64,
    io_queues: Vec<CachePadded<SpinLock<IoQueue>>>,
    waiters: Vec<WaitQueue>,
    has_irq: bool,
    max_transfer: usize,
}

static CTRLS: SpinLock<Vec<Arc<NvmeCtrl>>> = SpinLock::new(Vec::new());

fn nvme_irq() {
    let ctrls = CTRLS.lock();
    for ctrl in ctrls.iter() {
        for wq in ctrl.waiters.iter() {
            wq.wake_all();
        }
    }
}

struct NvmeNamespace {
    ctrl: Arc<NvmeCtrl>,
    nsid: u32,
    block_size: u32,
    num_blocks: u64,
    model: String,
}

impl NvmeNamespace {
    fn do_io(&self, opcode: u8, lba: u64, buf: &mut [u8], is_write: bool) -> KResult<()> {
        let bs = self.block_size as usize;
        if buf.is_empty() || (buf.len() % bs) != 0 {
            return Err(EINVAL);
        }
        let max_chunk = self.ctrl.max_transfer.min(DMA_BYTES);
        let max_blks = (max_chunk / bs).max(1);
        let cpu = gdt::cpu_id_safe() as usize;
        let qidx = cpu % self.ctrl.io_queues.len();
        let wq = &self.ctrl.waiters[qidx];

        let can_sleep = self.ctrl.has_irq
            && gdt::percpu().current != 0
            && crate::arch::cpu::irqs_enabled();

        let mut off = 0usize;
        let mut cur_lba = lba;
        while off < buf.len() {
            let rem_blks = (buf.len() - off) / bs;
            let nblks = rem_blks.min(max_blks);
            let bytes = nblks * bs;

            let mut q = self.ctrl.io_queues[qidx].0.lock();
            if is_write {
                unsafe {
                    core::ptr::copy_nonoverlapping(buf.as_ptr().add(off), q.dma_va as *mut u8, bytes);
                }
            }
            let mut sqe = Sqe {
                cdw0: opcode as u32,
                nsid: self.nsid,
                cdw10: cur_lba as u32,
                cdw11: (cur_lba >> 32) as u32,
                cdw12: (nblks as u32) - 1, // 0-based NLB
                ..Default::default()
            };
            q.setup_prp(&mut sqe, bytes);
            let cid = q.ring.submit(sqe);

            // Fast spin (50 us) catches typical NVMe completions without sleeping
            let spin_until = crate::time::now() + 50_000;
            let mut done_cqe = None;
            while crate::time::now() < spin_until {
                if let Some(cqe) = q.ring.pop_cqe() {
                    if cqe.cid == cid {
                        done_cqe = Some(cqe);
                        break;
                    }
                }
                core::hint::spin_loop();
            }

            if done_cqe.is_none() {
                if can_sleep {
                    drop(q);
                    let deadline = crate::time::now() + 5_000_000_000;
                    let res = wait_until(&[wq], Some(deadline), || {
                        let mut q = self.ctrl.io_queues[qidx].0.lock();
                        if let Some(cqe) = q.ring.pop_cqe() {
                            if cqe.cid == cid { return Some(cqe); }
                        }
                        None
                    });
                    q = self.ctrl.io_queues[qidx].0.lock();
                    done_cqe = Some(res.map_err(|_| ETIMEDOUT)?);
                } else {
                    done_cqe = Some(q.ring.poll_complete(cid, 5000)?);
                }
            }

            let cqe = done_cqe.ok_or(ETIMEDOUT)?;
            if ((cqe.status >> 1) & 0x7fff) != 0 {
                return Err(EIO);
            }
            if !is_write {
                unsafe {
                    core::ptr::copy_nonoverlapping(q.dma_va as *const u8, buf.as_mut_ptr().add(off), bytes);
                }
            }
            drop(q);
            off += bytes;
            cur_lba += nblks as u64;
        }
        Ok(())
    }
}

impl BlockDevice for NvmeNamespace {
    fn name(&self) -> &str { &self.model }
    fn block_size(&self) -> u32 { self.block_size }
    fn num_blocks(&self) -> u64 { self.num_blocks }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> KResult<()> {
        self.do_io(NVM_READ, lba, buf, false)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> KResult<()> {
        // Safe cast: do_io only reads from `buf` when `is_write == true`.
        let ptr = buf.as_ptr() as *mut u8;
        let slice = unsafe { core::slice::from_raw_parts_mut(ptr, buf.len()) };
        self.do_io(NVM_WRITE, lba, slice, true)
    }
}

#[inline]
fn r32(base: u64, off: usize) -> u32 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u32) } }
#[inline]
fn w32(base: u64, off: usize, v: u32) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u32, v) } }
#[inline]
fn r64(base: u64, off: usize) -> u64 { unsafe { core::ptr::read_volatile((base + off as u64) as *const u64) } }
#[inline]
fn w64(base: u64, off: usize, v: u64) { unsafe { core::ptr::write_volatile((base + off as u64) as *mut u64, v) } }

fn wait_rdy(bar_va: u64, want: bool, timeout_ms: u64) -> bool {
    let deadline = crate::time::now() + timeout_ms * 1_000_000;
    while crate::time::now() < deadline {
        let csts = r32(bar_va, REG_CSTS);
        if (csts & 2) != 0 { return false; } // CFS fatal status
        if ((csts & 1) != 0) == want { return true; }
        core::hint::spin_loop();
    }
    false
}

fn init_one(ctrl_idx: usize, pci: &crate::pci::Dev) {
    if !pci.bars[0].mmio || pci.bars[0].addr == 0 { return; }
    pci.enable();
    let bar_va = pci.map_bar(0, 0, pci.bars[0].size.max(0x4000).min(0x10000));

    let cap = r64(bar_va, REG_CAP);
    let mqes = ((cap & 0xffff) + 1) as usize;
    let dstrd = ((cap >> 32) & 0xf) as usize;
    let db_stride = 4usize << dstrd;
    let to_ms = (((cap >> 24) & 0xff) as u64).max(1) * 500;
    if mqes < 16 { return; }

    // Disable controller before configuring Admin queues
    w32(bar_va, REG_CC, r32(bar_va, REG_CC) & !1);
    if !wait_rdy(bar_va, false, to_ms) {
        crate::println!("nvme{}: timeout waiting for CSTS.RDY=0", ctrl_idx);
        return;
    }

    let Some(mut admin) = QueueRing::new(0, ADMIN_DEPTH as u16, bar_va, db_stride) else { return };
    let aqa = (((ADMIN_DEPTH - 1) as u32) << 16) | ((ADMIN_DEPTH - 1) as u32);
    w32(bar_va, REG_AQA, aqa);
    w64(bar_va, REG_ASQ, admin.sq_pa);
    w64(bar_va, REG_ACQ, admin.cq_pa);
    // CC: IOCQES=4 (16B), IOSQES=6 (64B), MPS=0 (4KiB), CSS=0 (NVM), EN=1
    w32(bar_va, REG_CC, (4 << 20) | (6 << 16) | 1);
    if !wait_rdy(bar_va, true, to_ms) {
        crate::println!("nvme{}: timeout waiting for CSTS.RDY=1", ctrl_idx);
        return;
    }

    // Scratch page for Identify Controller & Identify Namespace
    let Some(id_pfn) = frame::alloc_zeroed() else { return };
    let id_pa = (id_pfn as u64) << 12;
    let id_buf = unsafe { core::slice::from_raw_parts(p2v(id_pa) as *const u8, 4096) };

    // 1. Identify Controller (CNS=1)
    let cid = admin.submit(Sqe { cdw0: ADM_IDENTIFY as u32, prp1: id_pa, cdw10: 1, ..Default::default() });
    if admin.poll_complete(cid, 2000).is_err() {
        crate::println!("nvme{}: Identify Controller failed", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }
    let model = core::str::from_utf8(&id_buf[24..64]).unwrap_or("NVMe").trim();
    let model_str = if model.is_empty() { format!("NVMe-{}", ctrl_idx) } else { String::from(model) };
    let mdts = id_buf[77];
    let max_transfer = if mdts == 0 { DMA_BYTES } else { (4096usize << (mdts.min(10) as usize)).min(DMA_BYTES) };

    // 2. Identify Namespace 1 (CNS=0, NSID=1)
    let cid = admin.submit(Sqe { cdw0: ADM_IDENTIFY as u32, nsid: 1, prp1: id_pa, cdw10: 0, ..Default::default() });
    if admin.poll_complete(cid, 2000).is_err() {
        crate::println!("nvme{}: Identify Namespace 1 failed", ctrl_idx);
        frame::free_pages(id_pfn, 0);
        return;
    }
    let nsze = u64::from_le_bytes(id_buf[0..8].try_into().unwrap());
    let flbas = (id_buf[26] & 0x0f) as usize;
    let lbaf_off = 128 + flbas * 4;
    let lbaf = u32::from_le_bytes(id_buf[lbaf_off..lbaf_off + 4].try_into().unwrap());
    let lbads = ((lbaf >> 16) & 0xff) as u32;
    let block_size = 1u32 << lbads.clamp(9, 12);
    frame::free_pages(id_pfn, 0);

    if nsze == 0 {
        crate::println!("nvme{}: namespace 1 empty", ctrl_idx);
        return;
    }

    // 3. Enable MSI-X or MSI for I/O completions
    let mut has_irq = false;
    if let Some(vec) = crate::irq::alloc_msi(nvme_irq) {
        if pci.enable_msix(&[vec]) || pci.enable_msi(vec) {
            has_irq = true;
        }
    }

    // 4. Request per-CPU I/O queues via Set Features (0x07 Number of Queues)
    let want_q = (smp::online_cpus() as usize).clamp(1, MAX_IO_QUEUES);
    let q_req = ((want_q as u32 - 1) << 16) | (want_q as u32 - 1);
    let cid = admin.submit(Sqe { cdw0: ADM_SET_FEATURES as u32, cdw10: 0x07, cdw11: q_req, ..Default::default() });
    let mut num_q = want_q;
    if let Ok(cqe) = admin.poll_complete(cid, 2000) {
        let nsqr = ((cqe.result & 0xffff) + 1) as usize;
        let ncqr = (((cqe.result >> 16) & 0xffff) + 1) as usize;
        num_q = want_q.min(nsqr).min(ncqr).max(1);
    }

    // 5. Create I/O CQ + SQ pairs (qid 1..=num_q)
    let mut io_queues = Vec::with_capacity(num_q);
    let mut waiters = Vec::with_capacity(num_q);
    for i in 0..num_q {
        let qid = (i + 1) as u16;
        let Some(iq) = IoQueue::new(qid, bar_va, db_stride) else { break };
        let ien = if has_irq { 1u32 << 1 } else { 0 };
        let cq_cdw10 = (((IO_DEPTH - 1) as u32) << 16) | (qid as u32);
        let cq_cdw11 = (0u32 << 16) | ien | 1; // IV=0, IEN, PC=1
        let cid = admin.submit(Sqe { cdw0: ADM_CREATE_IOCQ as u32, prp1: iq.ring.cq_pa, cdw10: cq_cdw10, cdw11: cq_cdw11, ..Default::default() });
        if admin.poll_complete(cid, 2000).is_err() { break }

        let sq_cdw10 = (((IO_DEPTH - 1) as u32) << 16) | (qid as u32);
        let sq_cdw11 = ((qid as u32) << 16) | 1; // CQID=qid, PC=1
        let cid = admin.submit(Sqe { cdw0: ADM_CREATE_IOSQ as u32, prp1: iq.ring.sq_pa, cdw10: sq_cdw10, cdw11: sq_cdw11, ..Default::default() });
        if admin.poll_complete(cid, 2000).is_err() { break }

        io_queues.push(CachePadded::new(SpinLock::new(iq)));
        waiters.push(WaitQueue::new());
    }
    if io_queues.is_empty() {
        crate::println!("nvme{}: failed to create I/O queues", ctrl_idx);
        return;
    }

    let nq = io_queues.len();
    let ctrl = Arc::new(NvmeCtrl { bar_va, io_queues, waiters, has_irq, max_transfer });
    CTRLS.lock().push(ctrl.clone());

    crate::println!(
        "nvme{}: {} '{}' ({} I/O queue(s), irq={}, max_io={} KiB)",
        ctrl_idx, pci.name(), model_str, nq, has_irq, max_transfer / 1024
    );

    let ns = Arc::new(NvmeNamespace {
        ctrl,
        nsid: 1,
        block_size,
        num_blocks: nsze,
        model: model_str,
    });
    let dev_name = format!("nvme{}n1", ctrl_idx);
    blk::register_named(&dev_name, 259, (ctrl_idx as u64) * 16, ns);
}

pub fn init() {
    let mut idx = 0usize;
    for pci in crate::pci::devices() {
        if pci.class == 0x010802 {
            init_one(idx, pci);
            idx += 1;
        }
    }
}
