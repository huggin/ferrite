//! The device layer: `/dev/nvidiactl`, `/dev/nvidiaN`, `/dev/nvidia-uvm`,
//! per-file mmap contexts (BAR0/BAR1 UC/WC + sysmem `NvAlloc` RAM pages),
//! event queues, and the GPU registry shared with `nv-modeset-kernel.o`.
#![allow(non_upper_case_globals)]
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{alloc_ino, File, Inode, Stat, POLLERR, POLLIN, POLLPRI, S_IFCHR};
use crate::mm::{frame, paging::{PCD, PWT}, uaccess};
use crate::sync::SpinLock;
use crate::task::wait::WaitQueue;
use crate::time::TimerKey;
use super::layout::*;
use super::os::*;
use super::pci_mem::{NvAlloc, NvDmaDevice};

pub const NV_MAJOR: u64 = 195;
pub const NV_CTL_MINOR: u64 = 255;
pub const NV_MODESET_MINOR: u64 = 254;
/// nvidia-uvm gets a dynamic major on Linux; 237 is what this host's Linux picked.
pub const UVM_MAJOR: u64 = 237;

pub const NV_FLAG_INITIALIZED: i32 = NV_FLAG_INITIALIZED_VAL as i32;
pub const NV_FLAG_CONTROL: i32 = NV_FLAG_CONTROL_VAL as i32;

const NV_IOCTL_BASE: u32 = 200;
const NV_ESC_CARD_INFO: u32 = NV_IOCTL_BASE;
const NV_ESC_CHECK_VERSION_STR: u32 = NV_IOCTL_BASE + 10;
const NV_ESC_IOCTL_XFER_CMD: u32 = NV_IOCTL_BASE + 11;
const NV_ESC_ATTACH_GPUS_TO_FD: u32 = NV_IOCTL_BASE + 12;
const NV_ESC_QUERY_DEVICE_INTR: u32 = NV_IOCTL_BASE + 13;
const NV_ESC_SYS_PARAMS: u32 = NV_IOCTL_BASE + 14;
const NV_ESC_NUMA_INFO: u32 = NV_IOCTL_BASE + 15;
const NV_ESC_SET_NUMA_STATUS: u32 = NV_IOCTL_BASE + 16;
const NV_ESC_EXPORT_TO_DMABUF_FD: u32 = NV_IOCTL_BASE + 17;
const NV_ESC_WAIT_OPEN_COMPLETE: u32 = NV_IOCTL_BASE + 18;
const NV_ERR_INVALID_COMMAND: NvStatus = 0x24;

unsafe extern "C" {
    fn rm_ioctl(sp: *mut c_void, nv: *mut c_void, nvfp: *mut c_void, cmd: u32, data: *mut c_void, size: u32) -> NvStatus;
    fn rm_validate_ioctls(sp: *mut c_void, cmd: u32, size: u32) -> NvStatus;
    fn rm_perform_version_check(sp: *mut c_void, data: *mut c_void, size: u32) -> NvStatus;
    fn rm_cleanup_file_private(sp: *mut c_void, nv: *mut c_void, nvfp: *mut c_void);
    fn rm_init_event_locks(sp: *mut c_void, nv: *mut c_void) -> u8;
}

/// `nv_linux_state_t`: one per device (the control device and each GPU).
/// `nv_state_t` MUST come first and its `os_state` points back here.
#[repr(C, align(16))]
pub struct NvDevice {
    nv: [u8; NV_STATE_SIZE],
    pub minor: u32,
    pub pci_bus: u8,
    pub pci_dev: u8,
    pub pci_func: u8,
    usage_count: AtomicU64,
    numa_memblock_size: AtomicU64,
    /// `nvl->mmap_lock` (`nv_acquire_mmap_lock`): an os.rs mutex.
    mmap_lock: *mut c_void,
    dma_dev: NvDmaDevice,
    pub bh_pending: AtomicBool,
    pub bh_unlocked_pending: AtomicBool,
    pub bh_wq: WaitQueue,
    /// Serializes concurrent MSI-X top-half ISRs across CPU cores (matching Linux `nvl->msix_isr_lock`).
    pub msix_isr_lock: SpinLock<()>,
    pub rc_timer_running: AtomicBool,
    pub rc_timer_key: SpinLock<Option<TimerKey>>,
    pub safe_to_mmap: AtomicBool,
    pub all_mappings_revoked: AtomicBool,
    pub removed: AtomicBool,
}
unsafe impl Send for NvDevice {}
unsafe impl Sync for NvDevice {}

impl NvDevice {
    fn new(minor: u32, pci_bus: u8, pci_dev: u8, pci_func: u8) -> &'static NvDevice {
        let mut lock = core::ptr::null_mut();
        unsafe { os_alloc_mutex(&mut lock) };
        let d = Box::leak(Box::new(NvDevice {
            nv: [0; NV_STATE_SIZE],
            minor,
            pci_bus,
            pci_dev,
            pci_func,
            usage_count: AtomicU64::new(0),
            numa_memblock_size: AtomicU64::new(0),
            mmap_lock: lock,
            dma_dev: NvDmaDevice { addr_start: 0, addr_limit: 0xffff_ffff, dev: core::ptr::null_mut() },
            bh_pending: AtomicBool::new(false),
            bh_unlocked_pending: AtomicBool::new(false),
            bh_wq: WaitQueue::new(),
            msix_isr_lock: SpinLock::new(()),
            rc_timer_running: AtomicBool::new(false),
            rc_timer_key: SpinLock::new(None),
            safe_to_mmap: AtomicBool::new(true),
            all_mappings_revoked: AtomicBool::new(true),
            removed: AtomicBool::new(false),
        }));
        unsafe { *(d.nv_ptr().add(NV_STATE_OS_STATE) as *mut *const NvDevice) = d };
        d
    }
    pub fn new_gpu(minor: u32, bus: u8, dev: u8, func: u8) -> &'static NvDevice {
        Self::new(minor, bus, dev, func)
    }
    pub fn nv_ptr(&self) -> *mut u8 { self.nv.as_ptr() as *mut u8 }
    pub fn dma_dev_ptr(&self) -> *mut NvDmaDevice { &self.dma_dev as *const NvDmaDevice as *mut NvDmaDevice }
    pub fn flags(&self) -> &AtomicI32 { unsafe { &*(self.nv_ptr().add(NV_STATE_FLAGS) as *const AtomicI32) } }
    pub fn is_ctl(&self) -> bool { self.flags().load(Ordering::Relaxed) & NV_FLAG_CONTROL != 0 }
    /// `NV_GET_NVL_FROM_NV_STATE`.
    pub unsafe fn from_nv<'a>(nv: *const c_void) -> &'a NvDevice {
        unsafe { &**((nv as *const u8).add(NV_STATE_OS_STATE) as *const *const NvDevice) }
    }
}

static CTL: AtomicPtr<NvDevice> = AtomicPtr::new(core::ptr::null_mut());
fn ctl() -> &'static NvDevice { unsafe { &*CTL.load(Ordering::Acquire) } }

/// Probed & initialized GPUs (`minor = 0, 1, ...`).
static GPUS: SpinLock<Vec<&'static NvDevice>> = SpinLock::new(Vec::new());

pub fn gpu_id(d: &NvDevice) -> u32 { unsafe { *(d.nv_ptr().add(NV_STATE_GPU_ID) as *const u32) } }
pub fn gpu_count() -> usize { GPUS.lock().len() }
pub fn gpu_by_index(idx: usize) -> Option<&'static NvDevice> { GPUS.lock().get(idx).copied() }

/// Add GPU to the kernel-side `GPUS` table before `rm_init_adapter` (matching Linux's
/// `nv_linux_devices` list) so `nv_get_adapter_state` resolves it during RM init.
pub fn add_gpu_early(d: &'static NvDevice) {
    GPUS.lock().push(d);
}

pub fn remove_gpu(d: &'static NvDevice) {
    GPUS.lock().retain(|g| !core::ptr::eq(*g, d));
}

pub fn publish_gpu(d: &'static NvDevice) {
    let name = format!("nvidia{}", d.minor);
    let _ = crate::fs::dev::mknod(name.as_bytes(), S_IFCHR | 0o666, crate::fs::dev::mkdev(NV_MAJOR, d.minor as u64));
    super::register_gpu_proc(d);
}

pub fn find_gpu_by_bdf(bus: u8, slot: u8) -> *mut c_void {
    let gpus = GPUS.lock();
    for g in gpus.iter() {
        if g.pci_bus == bus && g.pci_dev == slot {
            return g.nv_ptr() as *mut c_void;
        }
    }
    core::ptr::null_mut()
}

pub fn match_gpu_os_info(nv: *mut c_void, os_info: *mut c_void) -> bool {
    if nv.is_null() || os_info.is_null() { return false }
    let target = unsafe { NvDevice::from_nv(nv) } as *const NvDevice;
    let file = unsafe { &*(os_info as *const Arc<File>) };
    let Some(nf) = file.inode.as_any().downcast_ref::<NvFile>() else { return false };
    nf.dev.map(|d| core::ptr::eq(d, target)).unwrap_or(false)
}

/// Used by `nvkms_enumerate_gpus`: writes `nv_gpu_info_t` array and returns count.
pub unsafe fn enumerate_gpus_for_nvkms(out: *mut u8) -> u32 {
    if out.is_null() { return 0 }
    let gpus = GPUS.lock();
    let n = gpus.len().min(32);
    for (i, g) in gpus.iter().take(n).enumerate() {
        let slot = unsafe { out.add(i * NV_GPU_INFO_SIZE) };
        unsafe {
            core::ptr::write_bytes(slot, 0, NV_GPU_INFO_SIZE);
            *(slot.add(NV_GPU_INFO_GPU_ID) as *mut u32) = gpu_id(g);
            *(slot.add(NV_GPU_INFO_PCI_DOMAIN) as *mut u32) = 0;
            *(slot.add(NV_GPU_INFO_PCI_BUS) as *mut u8) = g.pci_bus;
            *(slot.add(NV_GPU_INFO_PCI_SLOT) as *mut u8) = g.pci_dev;
            *(slot.add(NV_GPU_INFO_PCI_FUNC) as *mut u8) = g.pci_func;
            *(slot.add(NV_GPU_INFO_OS_DEV_PTR) as *mut *const NvDevice) = *g;
        }
    }
    n as u32
}

pub fn open_gpu_by_id(id: u32) -> bool {
    let gpus = GPUS.lock();
    let Some(g) = gpus.iter().find(|g| gpu_id(g) == id) else { return false };
    g.usage_count.fetch_add(1, Ordering::AcqRel);
    true
}

pub fn close_gpu_by_id(id: u32) {
    let gpus = GPUS.lock();
    if let Some(g) = gpus.iter().find(|g| gpu_id(g) == id) {
        let _ = g.usage_count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Per-VMA mmap backing object created from RM's `nv_alloc_mapping_list_node_t`.
struct NvMmapObj {
    ino: u64,
    /// Base page offset (`off >> 12`) passed to `mmap()`, subtracted from VMA fault `idx`.
    base_pgoff: u64,
    /// Backing RAM allocation (refcounted `NvAlloc`), if sysmem.
    alloc: *mut NvAlloc,
    page_index: usize,
    /// Physical ranges `(start_pa, size_bytes)` for MMIO/BAR mappings.
    ranges: Vec<(u64, u64)>,
    /// `NV_MEMORY_CACHED=0`, `UNCACHED=1`, `WRITECOMBINED=2`.
    caching: u32,
}
unsafe impl Send for NvMmapObj {}
unsafe impl Sync for NvMmapObj {}

impl Drop for NvMmapObj {
    fn drop(&mut self) {
        if !self.alloc.is_null() {
            unsafe { super::pci_mem::nv_dec_alloc_refcount(core::ptr::null_mut(), self.alloc as *mut c_void) };
        }
    }
}

impl Inode for NvMmapObj {
    fn stat(&self) -> Stat {
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn mmio_page(&self, idx: u64) -> Option<(u64, bool)> {
        if !self.alloc.is_null() { return None }
        let rel = idx.checked_sub(self.base_pgoff)?;
        let mut byte_off = rel * 4096;
        for &(start, len) in &self.ranges {
            if byte_off < len {
                let wc = self.caching == NV_MEMORY_WRITECOMBINED;
                return Some(((start & !0xfff) + byte_off, wc));
            }
            byte_off -= len;
        }
        None
    }
    fn get_page(&self, idx: u64) -> KResult<usize> {
        if self.alloc.is_null() { return Err(EFAULT) }
        let rel = idx.checked_sub(self.base_pgoff).ok_or(EFAULT)?;
        let at = unsafe { &*self.alloc };
        let pi = self.page_index.saturating_add(rel as usize);
        let Some(&pa) = at.phys.get(pi) else { return Err(EFAULT) };
        let pfn = (pa >> 12) as usize;
        frame::get(pfn);
        Ok(pfn)
    }
    fn page_cache(&self, _idx: u64) -> u64 {
        match self.caching {
            NV_MEMORY_WRITECOMBINED => PWT,
            NV_MEMORY_UNCACHED => PCD | PWT,
            _ => 0,
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

/// `nv_linux_file_private_t`: one per open file. `nv_file_private_t` MUST be first.
#[repr(C)]
pub struct NvFile {
    nvfp: [u64; NVFP_SIZE / 8],
    dev: Option<&'static NvDevice>,
    /// `nvlfp->file_mapping_list`, guarded by `file_va_lock`.
    file_mapping_list: *mut c_void,
    file_va_lock: *mut c_void,
    events: SpinLock<Events>,
    wq: WaitQueue,
    attached_gpus: SpinLock<Vec<u32>>,
    ino: u64,
    rdev: u64,
}
unsafe impl Send for NvFile {}
unsafe impl Sync for NvFile {}

struct Events { queue: VecDeque<[u8; NV_EVENT_SIZE]>, dataless_pending: bool }

const _: () = assert!(NVFP_SIZE % 8 == 0);

impl NvFile {
    fn new(dev: Option<&'static NvDevice>, rdev: u64) -> Arc<NvFile> {
        Arc::new(NvFile {
            nvfp: [0; NVFP_SIZE / 8],
            dev,
            file_mapping_list: core::ptr::null_mut(),
            file_va_lock: os_alloc_rwlock(),
            events: SpinLock::new(Events { queue: VecDeque::new(), dataless_pending: false }),
            wq: WaitQueue::new(),
            attached_gpus: SpinLock::new(Vec::new()),
            ino: alloc_ino(),
            rdev,
        })
    }
    fn nvfp_ptr(&self) -> *mut c_void { self.nvfp.as_ptr() as *mut c_void }
    unsafe fn from_nvfp<'a>(nvfp: *const c_void) -> &'a NvFile { unsafe { &*(nvfp as *const NvFile) } }

    fn do_ioctl(&self, cmd: u32, arg: u64) -> KResult<i64> {
        let (mut nr, mut size) = (cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize);
        if validate(nr, size) != NV_OK { return Err(EINVAL) }
        let mut ptr = arg;
        if nr == NV_ESC_IOCTL_XFER_CMD {
            let mut x = [0u8; XFER_SIZE];
            uaccess::copy_from_user(&mut x, arg)?;
            nr = u32::from_ne_bytes(x[0..4].try_into().unwrap());
            size = u32::from_ne_bytes(x[4..8].try_into().unwrap()) as usize;
            ptr = u64::from_ne_bytes(x[8..16].try_into().unwrap());
            if size > ABSOLUTE_MAX_IOCTL_SIZE { return Err(EINVAL) }
            if validate(nr, size) != NV_OK { return Err(EINVAL) }
        }
        let mut buf = vec![0u64; size.div_ceil(8).max(1)];
        let bytes = unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, size) };
        uaccess::copy_from_user(bytes, ptr)?;
        let r = self.dispatch(nr, bytes);
        if TRACE.load(Ordering::Relaxed) { trace(nr, bytes, &r); }
        uaccess::copy_to_user(ptr, bytes)?;
        r.map(|_| 0)
    }

    fn dispatch(&self, nr: u32, a: &mut [u8]) -> KResult<()> {
        if nr == NV_ESC_WAIT_OPEN_COMPLETE {
            a.fill(0);
            return Ok(());
        }
        let dev = self.dev.ok_or(EIO)?;
        let ctl_only = || if dev.is_ctl() { Ok(()) } else { Err(EINVAL) };
        let device_only = || if dev.is_ctl() { Err(EINVAL) } else { Ok(()) };
        match nr {
            NV_ESC_CARD_INFO => {
                ctl_only()?;
                a.fill(0);
                let gpus = GPUS.lock();
                if a.len() / CARD_INFO_SIZE < gpus.len() { return Err(EINVAL) }
                for (i, g) in gpus.iter().enumerate() {
                    let slot = &mut a[i * CARD_INFO_SIZE..(i + 1) * CARD_INFO_SIZE];
                    let nv = g.nv_ptr();
                    unsafe {
                        // valid = 1
                        slot[CARD_INFO_VALID] = 1;
                        // copy nv_pci_info_t verbatim
                        core::ptr::copy_nonoverlapping(
                            nv.add(NV_STATE_PCI_INFO),
                            slot.as_mut_ptr().add(CARD_INFO_PCI_INFO),
                            NV_PCI_INFO_SIZE,
                        );
                        let gid = gpu_id(g);
                        slot[CARD_INFO_GPU_ID..CARD_INFO_GPU_ID + 4].copy_from_slice(&gid.to_ne_bytes());
                        let irq = *(nv.add(NV_STATE_INTERRUPT_LINE) as *const u32);
                        slot[CARD_INFO_INTERRUPT_LINE..CARD_INFO_INTERRUPT_LINE + 2].copy_from_slice(&(irq as u16).to_ne_bytes());
                        let regs_ap = nv.add(NV_STATE_BARS + NV_GPU_BAR_INDEX_REGS * NV_APERTURE_SIZE);
                        let fb_ap = nv.add(NV_STATE_BARS + NV_GPU_BAR_INDEX_FB * NV_APERTURE_SIZE);
                        let reg_a = *(regs_ap.add(NV_APERTURE_CPU_ADDRESS) as *const u64);
                        let reg_s = *(regs_ap.add(NV_APERTURE_LEN) as *const u64);
                        let fb_a = *(fb_ap.add(NV_APERTURE_CPU_ADDRESS) as *const u64);
                        let fb_s = *(fb_ap.add(NV_APERTURE_LEN) as *const u64);
                        slot[CARD_INFO_REG_ADDRESS..CARD_INFO_REG_ADDRESS + 8].copy_from_slice(&reg_a.to_ne_bytes());
                        slot[CARD_INFO_REG_SIZE..CARD_INFO_REG_SIZE + 8].copy_from_slice(&reg_s.to_ne_bytes());
                        slot[CARD_INFO_FB_ADDRESS..CARD_INFO_FB_ADDRESS + 8].copy_from_slice(&fb_a.to_ne_bytes());
                        slot[CARD_INFO_FB_SIZE..CARD_INFO_FB_SIZE + 8].copy_from_slice(&fb_s.to_ne_bytes());
                        slot[CARD_INFO_MINOR_NUMBER..CARD_INFO_MINOR_NUMBER + 4].copy_from_slice(&g.minor.to_ne_bytes());
                    }
                }
                Ok(())
            }
            NV_ESC_ATTACH_GPUS_TO_FD => {
                ctl_only()?;
                let ids: Vec<u32> = a.chunks_exact(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())).collect();
                if ids.is_empty() { return Err(EINVAL) }
                let mut att = self.attached_gpus.lock();
                if !att.is_empty() { return Err(EINVAL) }
                let gpus = GPUS.lock();
                if ids.iter().any(|&id| id != 0 && !gpus.iter().any(|g| gpu_id(g) == id)) { return Err(EINVAL) }
                for &id in &ids {
                    if id != 0 {
                        if let Some(g) = gpus.iter().find(|g| gpu_id(g) == id) {
                            g.usage_count.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }
                *att = ids;
                Ok(())
            }
            NV_ESC_CHECK_VERSION_STR => {
                ctl_only()?;
                let st = unsafe { rm_perform_version_check(core::ptr::null_mut(), a.as_mut_ptr() as *mut c_void, a.len() as u32) };
                if st == NV_OK { Ok(()) } else { Err(EINVAL) }
            }
            NV_ESC_SYS_PARAMS => {
                ctl_only()?;
                let m = u64::from_ne_bytes(a[0..8].try_into().unwrap());
                match dev.numa_memblock_size.compare_exchange(0, m, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => Ok(()),
                    Err(cur) => if cur == m { Ok(()) } else { Err(EBUSY) },
                }
            }
            NV_ESC_QUERY_DEVICE_INTR => {
                device_only()?;
                a.fill(0);
                Ok(())
            }
            NV_ESC_NUMA_INFO => {
                device_only()?;
                a.fill(0);
                // nid = -1 (no NUMA node for GPU memory)
                if a.len() >= 4 { a[0..4].copy_from_slice(&(-1i32).to_ne_bytes()); }
                Ok(())
            }
            NV_ESC_SET_NUMA_STATUS => {
                device_only()?;
                Ok(())
            }
            NV_ESC_EXPORT_TO_DMABUF_FD => {
                device_only()?;
                Err(EOPNOTSUPP)
            }
            _ => {
                let st = unsafe { rm_ioctl(core::ptr::null_mut(), dev.nv_ptr() as *mut c_void, self.nvfp_ptr(), nr, a.as_mut_ptr() as *mut c_void, a.len() as u32) };
                if nr == NV_ESC_RM_CONTROL { zero_gpu_cc_caps(a)?; }
                if st == NV_OK { Ok(()) } else { Err(EINVAL) }
            }
        }
    }
}

pub static TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
fn trace(nr: u32, a: &[u8], r: &KResult<()>) {
    let w = |o: usize| a.get(o..o + 4).map(|b| u32::from_ne_bytes(b.try_into().unwrap())).unwrap_or(0);
    match nr {
        0x2b => crate::println!("nvidia: ioctl RM_ALLOC class {:#x} -> status {:#x}", w(12), w(if a.len() == 0x30 { 0x28 } else { 0x1c })),
        0x2a => crate::println!("nvidia: ioctl RM_CONTROL cmd {:#x} -> status {:#x}", w(8), w(0x1c)),
        0x29 => crate::println!("nvidia: ioctl RM_FREE -> status {:#x}", w(12)),
        _ => crate::println!("nvidia: ioctl {:#x} size {} -> {:?}", nr, a.len(), r),
    }
}

const NV_ESC_RM_CONTROL: u32 = 0x2a;
const NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES: u32 = 0xcb33_0101;
const NV_ERR_INVALID_LOCK_STATE: u32 = 0x2f;

fn zero_gpu_cc_caps(a: &mut [u8]) -> KResult<()> {
    let w = |o: usize| u32::from_ne_bytes(a[o..o + 4].try_into().unwrap());
    if a.len() < 32 || w(8) != NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES || w(28) != NV_ERR_INVALID_LOCK_STATE
        || w(24) != 6 || !GPUS.lock().is_empty() { return Ok(()) }
    let params = u64::from_ne_bytes(a[16..24].try_into().unwrap());
    uaccess::copy_to_user(params, &[0u8; 6])?;
    a[28..32].copy_from_slice(&NV_OK.to_ne_bytes());
    Ok(())
}

fn validate(nr: u32, size: usize) -> NvStatus {
    let st = unsafe { rm_validate_ioctls(core::ptr::null_mut(), nr, size as u32) };
    if st != NV_ERR_INVALID_COMMAND { return st }
    let (want, array) = match nr {
        NV_ESC_CHECK_VERSION_STR => (RM_API_VERSION_SIZE, false),
        NV_ESC_IOCTL_XFER_CMD => (XFER_SIZE, false),
        NV_ESC_ATTACH_GPUS_TO_FD => (4, true),
        NV_ESC_CARD_INFO => (CARD_INFO_SIZE, true),
        NV_ESC_QUERY_DEVICE_INTR => (QUERY_DEVICE_INTR_SIZE, false),
        NV_ESC_SYS_PARAMS => (SYS_PARAMS_SIZE, false),
        NV_ESC_EXPORT_TO_DMABUF_FD => (EXPORT_TO_DMABUF_FD_SIZE, false),
        NV_ESC_WAIT_OPEN_COMPLETE => (WAIT_OPEN_COMPLETE_SIZE, false),
        NV_ESC_NUMA_INFO => (NUMA_INFO_SIZE, false),
        NV_ESC_SET_NUMA_STATUS => (SET_NUMA_STATUS_SIZE, false),
        _ => { crate::println!("NVRM:unknown NVRM ioctl command: {:#x}", nr); return NV_ERR_INVALID_ARGUMENT }
    };
    let ok = if array { size != 0 && size % want == 0 } else { size == want };
    if ok { NV_OK } else {
        crate::println!("NVRM: invalid {} structure size, expected {}, got {}!", nr, want, size);
        NV_ERR_INVALID_ARGUMENT
    }
}

impl Inode for NvFile {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> { self.do_ioctl(cmd, arg) }
    fn poll(&self, _f: &File) -> u32 {
        if self.dev.is_none() { return POLLERR }
        let mut e = self.events.lock();
        if !e.queue.is_empty() || e.dataless_pending { e.dataless_pending = false; POLLPRI | POLLIN } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }

    /// Real `nvidia_mmap_helper`: consumes/reads the `nv_alloc_mapping_list_node_t`
    /// populated by `NV_ESC_RM_MAP_MEMORY` / `RM_ALLOC` on this fd, supporting both
    /// sysmem `NvAlloc` RAM pages (WB/WC/UC) and GPU BAR0/BAR1 MMIO ranges (UC/WC).
    fn mmap_object(&self, off: u64, _len: u64, _prot: u32) -> Option<KResult<Arc<dyn Inode>>> {
        let res = with_file_va(self, false, |mut node| -> KResult<Arc<dyn Inode>> {
            if node.is_null() {
                crate::println!("NVRM: VM: invalid mmap context");
                return Err(EINVAL);
            }
            let target_addr = off;
            let mut chosen: *mut c_void = core::ptr::null_mut();
            let mut first_valid: *mut c_void = core::ptr::null_mut();
            while !node.is_null() {
                unsafe {
                    let valid = *((node as *const u8).add(MAPPING_NODE_VALID)) != 0;
                    if valid {
                        if first_valid.is_null() { first_valid = node; }
                        let num_ranges = *((node as *const u8).add(MAPPING_NODE_NUM_RANGES) as *const u64);
                        let p_ranges = *((node as *const u8).add(MAPPING_NODE_PRANGES) as *const *const u8);
                        if num_ranges > 0 && !p_ranges.is_null() {
                            let start = *(p_ranges.add(MEMORY_RANGE_START) as *const u64);
                            if (start & !0xfff) == (target_addr & !0xfff) {
                                chosen = node;
                                break;
                            }
                        }
                    }
                    node = *((node as *const u8).add(MAPPING_NODE_NEXT) as *const *mut c_void);
                }
            }
            let n = if !chosen.is_null() { chosen } else if !first_valid.is_null() { first_valid } else { return Err(EINVAL) };
            unsafe {
                let alloc = *((n as *const u8).add(MAPPING_NODE_ALLOC) as *const *mut NvAlloc);
                let page_index = *((n as *const u8).add(MAPPING_NODE_PAGE_INDEX) as *const u64) as usize;
                let mut caching = *((n as *const u8).add(MAPPING_NODE_CACHING) as *const u32);
                let mut ranges = Vec::new();
                if alloc.is_null() {
                    let num_ranges = *((n as *const u8).add(MAPPING_NODE_NUM_RANGES) as *const u64) as usize;
                    let p_ranges = *((n as *const u8).add(MAPPING_NODE_PRANGES) as *const *const u8);
                    for i in 0..num_ranges {
                        let r = p_ranges.add(i * MEMORY_RANGE_SIZE);
                        let start = *(r.add(MEMORY_RANGE_START) as *const u64);
                        let rlen = *(r.add(MEMORY_RANGE_LEN) as *const u64);
                        ranges.push((start, rlen));
                    }
                    if let Some(d) = self.dev {
                        if !d.is_ctl() { d.all_mappings_revoked.store(false, Ordering::Release); }
                    }
                } else {
                    // Per Linux nv-mmap.c:617-618: osMapSystemMemory leaves context.caching == 0,
                    // so sysmem mappings MUST inherit NvAlloc::cache_type (WC/UC/WB) to avoid
                    // x86 PAT aliasing on GPU pushbuffers, notifiers, and command rings.
                    caching = (*alloc).cache_type;
                    super::pci_mem::nv_inc_alloc_refcount(alloc as *mut c_void);
                }
                Ok(Arc::new(NvMmapObj {
                    ino: alloc_ino(),
                    base_pgoff: off >> 12,
                    alloc,
                    page_index,
                    ranges,
                    caching,
                }))
            }
        });
        Some(res)
    }
    fn as_any(&self) -> &dyn Any { self }
}

fn with_file_va<R>(f: &NvFile, write: bool, g: impl FnOnce(*mut c_void) -> R) -> R {
    if write { os_acquire_rwlock_write(f.file_va_lock) } else { os_acquire_rwlock_read(f.file_va_lock) };
    let r = g(f.file_mapping_list);
    if write { os_release_rwlock_write(f.file_va_lock) } else { os_release_rwlock_read(f.file_va_lock) }
    r
}

impl Drop for NvFile {
    fn drop(&mut self) {
        if let Some(dev) = self.dev {
            if TRACE.load(Ordering::Relaxed) { crate::println!("nvidia: close minor {}", dev.minor); }
            let _ = dev.usage_count.fetch_sub(1, Ordering::AcqRel);
            unsafe { rm_cleanup_file_private(core::ptr::null_mut(), dev.nv_ptr() as *mut c_void, self.nvfp_ptr()) };
        }
        let ids: Vec<u32> = core::mem::take(&mut *self.attached_gpus.lock());
        for id in ids {
            if id != 0 { close_gpu_by_id(id); }
        }
        let posting = unsafe { &*((self.nvfp.as_ptr() as *const u8).add(NVFP_EVENT_POSTING_REFCOUNT) as *const AtomicI32) };
        while posting.load(Ordering::Acquire) != 0 { core::hint::spin_loop() }
        let mut n = self.file_mapping_list;
        while !n.is_null() {
            unsafe {
                let next = *((n as *const u8).add(MAPPING_NODE_NEXT) as *const *mut c_void);
                let ranges = *((n as *const u8).add(MAPPING_NODE_PRANGES) as *const *mut c_void);
                if !ranges.is_null() { os_free_mem(ranges) }
                os_free_mem(n);
                n = next;
            }
        }
        unsafe { os_free_rwlock(self.file_va_lock) };
    }
}

struct UvmRefusing { ino: u64, rdev: u64 }
const UVM_INITIALIZE: u32 = 0x3000_0001;
const UVM_DEINITIALIZE: u32 = 0x3000_0002;
impl Inode for UvmRefusing {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            UVM_INITIALIZE => { uaccess::copy_to_user(arg + 8, &NV_ERR_NOT_SUPPORTED.to_ne_bytes())?; Ok(0) }
            UVM_DEINITIALIZE => Ok(0),
            _ => Err(ENOTTY),
        }
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }
    fn as_any(&self) -> &dyn Any { self }
}

/// `open()` of a `195:N` node: `/dev/nvidiactl`, `/dev/nvidia-modeset`, `/dev/nvidiaN`.
fn open_nv(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = rdev & 0xff;
    if minor == NV_CTL_MINOR {
        let d = ctl();
        if d.usage_count.fetch_add(1, Ordering::AcqRel) == 0 {
            d.flags().fetch_or(NV_FLAG_INITIALIZED | NV_FLAG_CONTROL, Ordering::AcqRel);
        }
        return Ok(NvFile::new(Some(d), rdev));
    }
    if minor == NV_MODESET_MINOR {
        return super::modeset::open_modeset(rdev);
    }
    let gpu = GPUS.lock().iter().find(|g| g.minor as u64 == minor).copied();
    if let Some(g) = gpu {
        g.usage_count.fetch_add(1, Ordering::AcqRel);
        return Ok(NvFile::new(Some(g), rdev));
    }
    Err(ENODEV)
}

fn open_uvm(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff > 1 { return Err(ENXIO) }
    Ok(Arc::new(UvmRefusing { ino: alloc_ino(), rdev }))
}

pub fn init() {
    let d = NvDevice::new(NV_CTL_MINOR as u32, 0, 0, 0);
    d.flags().fetch_or(NV_FLAG_INITIALIZED | NV_FLAG_CONTROL, Ordering::AcqRel);
    if unsafe { rm_init_event_locks(core::ptr::null_mut(), d.nv_ptr() as *mut c_void) } == 0 { panic!("nvidia: rm_init_event_locks failed") }
    CTL.store(d as *const NvDevice as *mut NvDevice, Ordering::Release);
    use crate::fs::dev::{mkdev, mknod, register_chrdev};
    register_chrdev(NV_MAJOR, "nvidia", open_nv);
    register_chrdev(NV_MAJOR, "nvidiactl", open_nv);
    register_chrdev(UVM_MAJOR, "nvidia-uvm", open_uvm);
    let _ = mknod(b"nvidiactl", S_IFCHR | 0o666, mkdev(NV_MAJOR, NV_CTL_MINOR));
    let _ = mknod(b"nvidia-modeset", S_IFCHR | 0o666, mkdev(NV_MAJOR, NV_MODESET_MINOR));
    let _ = mknod(b"nvidia-uvm", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 0));
    let _ = mknod(b"nvidia-uvm-tools", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 1));
}

// ---- RM core imports ----

#[unsafe(no_mangle)] pub extern "C" fn nv_get_ctl_state() -> *mut c_void { ctl().nv_ptr() as *mut c_void }
#[unsafe(no_mangle)] pub unsafe extern "C" fn nv_get_dev_minor(nv: *mut c_void) -> u32 { unsafe { NvDevice::from_nv(nv) }.minor }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_file_private(fd: i32, os_private: *mut *mut c_void) -> *mut c_void {
    let Ok(f) = crate::syscall::fs::file(fd) else { return core::ptr::null_mut() };
    let Some(nf) = f.inode.as_any().downcast_ref::<NvFile>() else { return core::ptr::null_mut() };
    if nf.rdev >> 8 != NV_MAJOR { return core::ptr::null_mut() }
    let p = nf.nvfp_ptr();
    unsafe { *os_private = Box::into_raw(Box::new(f)) as *mut c_void };
    p
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_put_file_private(os_private: *mut c_void) {
    if !os_private.is_null() { drop(unsafe { Box::from_raw(os_private as *mut Arc<File>) }) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_state_ptr_from_nvfp(nvfp: *mut c_void) -> *mut c_void {
    if nvfp.is_null() { return core::ptr::null_mut() }
    match unsafe { NvFile::from_nvfp(nvfp) }.dev { Some(d) => d.nv_ptr() as *mut c_void, None => core::ptr::null_mut() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_acquire_file_va(nvfp: *mut c_void, write: u8) -> *mut *mut c_void {
    let f = unsafe { NvFile::from_nvfp(nvfp) };
    if write != 0 { os_acquire_rwlock_write(f.file_va_lock) } else { os_acquire_rwlock_read(f.file_va_lock) };
    &f.file_mapping_list as *const *mut c_void as *mut *mut c_void
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_release_file_va(nvfp: *mut c_void, write: u8) {
    let f = unsafe { NvFile::from_nvfp(nvfp) };
    if write != 0 { os_release_rwlock_write(f.file_va_lock) } else { os_release_rwlock_read(f.file_va_lock) }
}
#[unsafe(no_mangle)] pub unsafe extern "C" fn nv_acquire_mmap_lock(nv: *mut c_void) { os_acquire_mutex(unsafe { NvDevice::from_nv(nv) }.mmap_lock); }
#[unsafe(no_mangle)] pub unsafe extern "C" fn nv_release_mmap_lock(nv: *mut c_void) { os_release_mutex(unsafe { NvDevice::from_nv(nv) }.mmap_lock); }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_post_event(event: *const u8, handle: u32, index: u32, info32: u32, info16: u16, data_valid: u8) {
    let nvfp = unsafe { *(event.add(NV_EVENT_NVFP) as *const *const c_void) };
    let f = unsafe { NvFile::from_nvfp(nvfp) };
    {
        let mut e = f.events.lock();
        if data_valid != 0 {
            let mut ev = [0u8; NV_EVENT_SIZE];
            unsafe { core::ptr::copy_nonoverlapping(event, ev.as_mut_ptr(), NV_EVENT_SIZE) };
            ev[NV_EVENT_HOBJECT..NV_EVENT_HOBJECT + 4].copy_from_slice(&handle.to_ne_bytes());
            ev[NV_EVENT_INDEX..NV_EVENT_INDEX + 4].copy_from_slice(&index.to_ne_bytes());
            ev[NV_EVENT_INFO32..NV_EVENT_INFO32 + 4].copy_from_slice(&info32.to_ne_bytes());
            ev[NV_EVENT_INFO16..NV_EVENT_INFO16 + 2].copy_from_slice(&info16.to_ne_bytes());
            e.queue.push_back(ev);
        } else {
            e.dataless_pending = true;
        }
    }
    f.wq.wake_all();
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_get_event(nvfp: *mut c_void, event: *mut u8, pending: *mut u32) -> i32 {
    let f = unsafe { NvFile::from_nvfp(nvfp) };
    let mut e = f.events.lock();
    let Some(ev) = e.queue.pop_front() else { return NV_ERR_GENERIC as i32 };
    unsafe { core::ptr::copy_nonoverlapping(ev.as_ptr(), event, NV_EVENT_SIZE); *pending = !e.queue.is_empty() as u32 };
    NV_OK as i32
}
