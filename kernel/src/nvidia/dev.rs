//! The device layer: /dev/nvidiactl, /dev/nvidiaN and a refusing
//! /dev/nvidia-uvm. This is what kernel-open/nvidia/nv.c (open, close,
//! ioctl, poll), nv-mmap.c (the per-file mmap context) and the event queue
//! do on Linux. The ioctls the OS layer owns (NV_ESC_CARD_INFO and friends)
//! are handled here; every other code is passed to the RM core's rm_ioctl.
#![allow(non_upper_case_globals)]
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{File, Inode, Stat, S_IFCHR, POLLIN, POLLPRI, POLLERR, alloc_ino};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::WaitQueue;
use super::layout::*;
use super::os::*;

pub const NV_MAJOR: u64 = 195;
pub const NV_CTL_MINOR: u64 = 255;
/// nvidia-uvm gets a dynamic major on Linux; 237 is what this host's Linux picked.
pub const UVM_MAJOR: u64 = 237;

pub const NV_FLAG_INITIALIZED: i32 = 0x1;
pub const NV_FLAG_CONTROL: i32 = 0x4;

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

/// nv_linux_state_t: one per device (the control device and each GPU).
/// nv_state_t comes first and its os_state points back here, which is how
/// NV_GET_NVL_FROM_NV_STATE works on Linux.
#[repr(C, align(16))]
pub struct NvDevice {
    nv: [u8; NV_STATE_SIZE],
    pub minor: u32,
    usage_count: AtomicU64,
    numa_memblock_size: AtomicU64,
    /// nvl->mmap_lock (nv_acquire_mmap_lock): an os.rs mutex.
    mmap_lock: *mut c_void,
}
unsafe impl Send for NvDevice {}
unsafe impl Sync for NvDevice {}

impl NvDevice {
    fn new(minor: u32) -> &'static NvDevice {
        let mut lock = core::ptr::null_mut();
        unsafe { os_alloc_mutex(&mut lock) };
        let d = Box::leak(Box::new(NvDevice { nv: [0; NV_STATE_SIZE], minor, usage_count: AtomicU64::new(0), numa_memblock_size: AtomicU64::new(0), mmap_lock: lock }));
        unsafe { *(d.nv_ptr().add(NV_STATE_OS_STATE) as *mut *const NvDevice) = d };
        d
    }
    pub fn nv_ptr(&self) -> *mut u8 { self.nv.as_ptr() as *mut u8 }
    fn flags(&self) -> &AtomicI32 { unsafe { &*(self.nv_ptr().add(NV_STATE_FLAGS) as *const AtomicI32) } }
    fn is_ctl(&self) -> bool { self.flags().load(Ordering::Relaxed) & NV_FLAG_CONTROL != 0 }
    /// NV_GET_NVL_FROM_NV_STATE.
    pub unsafe fn from_nv<'a>(nv: *const c_void) -> &'a NvDevice { unsafe { &**((nv as *const u8).add(NV_STATE_OS_STATE) as *const *const NvDevice) } }
}

static CTL: AtomicPtr<NvDevice> = AtomicPtr::new(core::ptr::null_mut());
fn ctl() -> &'static NvDevice { unsafe { &*CTL.load(Ordering::Acquire) } }

/// GPUs probed so far (none until stage 3 adds PCI probe and rm_init_adapter).
static GPUS: SpinLock<Vec<&'static NvDevice>> = SpinLock::new(Vec::new());

/// nv_linux_file_private_t: one per open file. nv_file_private_t (opaque to
/// the OS layer, owned by RM) must be first: nv_get_nvlfp_from_nvfp is a
/// container_of.
#[repr(C)]
pub struct NvFile {
    nvfp: [u64; NVFP_SIZE / 8],
    dev: Option<&'static NvDevice>,
    /// nvlfp->file_mapping_list, guarded by file_va_lock (an os.rs rwlock).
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
            nvfp: [0; NVFP_SIZE / 8], dev, file_mapping_list: core::ptr::null_mut(), file_va_lock: os_alloc_rwlock(),
            events: SpinLock::new(Events { queue: VecDeque::new(), dataless_pending: false }), wq: WaitQueue::new(),
            attached_gpus: SpinLock::new(Vec::new()), ino: alloc_ino(), rdev,
        })
    }
    fn nvfp_ptr(&self) -> *mut c_void { self.nvfp.as_ptr() as *mut c_void }
    unsafe fn from_nvfp<'a>(nvfp: *const c_void) -> &'a NvFile { unsafe { &*(nvfp as *const NvFile) } }
    fn is_ctl_file(&self) -> bool { self.rdev & 0xff == NV_CTL_MINOR }

    /// nvidia_ioctl.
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
        // u64 words: RM casts this to structs with 8-byte fields.
        let mut buf = vec![0u64; size.div_ceil(8).max(1)];
        let bytes = unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, size) };
        uaccess::copy_from_user(bytes, ptr)?;
        let r = self.dispatch(nr, bytes);
        if TRACE.load(Ordering::Relaxed) { trace(nr, bytes, &r); }
        // Linux copies the argument back unless the copy-in faulted, even when
        // the ioctl itself failed: status codes travel inside it.
        uaccess::copy_to_user(ptr, bytes)?;
        r.map(|_| 0)
    }

    fn dispatch(&self, nr: u32, a: &mut [u8]) -> KResult<()> {
        if nr == NV_ESC_WAIT_OPEN_COMPLETE {
            // Opens finish synchronously here: rc 0, adapter status NV_OK.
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
                // Filling entries for real GPUs arrives with stage 3's probe.
                assert!(gpus.is_empty(), "nvidia: card info for probed GPUs is stage 3");
                Ok(())
            }
            NV_ESC_ATTACH_GPUS_TO_FD => {
                ctl_only()?;
                let ids: Vec<u32> = a.chunks_exact(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())).collect();
                if ids.is_empty() { return Err(EINVAL) }
                let mut att = self.attached_gpus.lock();
                if !att.is_empty() { return Err(EINVAL) }
                // nvidia_dev_get fails for an id no probed GPU has.
                let gpus = GPUS.lock();
                if ids.iter().any(|&id| id != 0 && !gpus.iter().any(|g| gpu_id(g) == id)) { return Err(EINVAL) }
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
            NV_ESC_QUERY_DEVICE_INTR | NV_ESC_NUMA_INFO | NV_ESC_SET_NUMA_STATUS | NV_ESC_EXPORT_TO_DMABUF_FD => {
                device_only()?;
                crate::println!("nvidia: ioctl {:#x} on a GPU device is stage 3", nr);
                Err(EINVAL)
            }
            _ => {
                let st = unsafe { rm_ioctl(core::ptr::null_mut(), dev.nv_ptr() as *mut c_void, self.nvfp_ptr(), nr, a.as_mut_ptr() as *mut c_void, a.len() as u32) };
                if nr == NV_ESC_RM_CONTROL { zero_gpu_cc_caps(a)?; }
                if st == NV_OK { Ok(()) } else { Err(EINVAL) }
            }
        }
    }
}

/// Boot with 'nvtrace' to log every ioctl: escape code, size, result, and
/// for RM_ALLOC/RM_CONTROL the class or command with its status.
pub static TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
fn trace(nr: u32, a: &[u8], r: &KResult<()>) {
    let w = |o: usize| a.get(o..o + 4).map(|b| u32::from_ne_bytes(b.try_into().unwrap())).unwrap_or(0);
    // NVOS21/NVOS64 (RM_ALLOC): hRoot, hObjectParent, hObjectNew, hClass, ..., status;
    // NVOS54 (RM_CONTROL): hClient, hObject, cmd, flags, params, paramsSize, status;
    // NVOS00 (RM_FREE): hRoot, hObjectParent, hObjectOld, status.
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

/// With zero GPUs the RM core cannot answer the Confidential Computing
/// capabilities query libcuda makes in cuInit: the control asserts that the
/// caller holds every GPU lock (rmGpuLockIsOwner), which is false when no GPU
/// is lockable, and fails with NV_ERR_INVALID_LOCK_STATE. Linux never meets
/// this because nvidia.ko refuses to load without a GPU. ferrite keeps the
/// control device up for QEMU, so after RM has resolved the client and object
/// and failed only on that lock check, answer what the control computes for
/// a GPU-less system: every field NONE/DISABLED/UNAVAILABLE (all zero).
/// Once a GPU is probed (stage 3) this never fires.
fn zero_gpu_cc_caps(a: &mut [u8]) -> KResult<()> {
    let w = |o: usize| u32::from_ne_bytes(a[o..o + 4].try_into().unwrap());
    // NVOS54_PARAMETERS: hClient, hObject, cmd, flags, params (u64), paramsSize, status
    if a.len() < 32 || w(8) != NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES || w(28) != NV_ERR_INVALID_LOCK_STATE
        || w(24) != 6 || !GPUS.lock().is_empty() { return Ok(()) }
    let params = u64::from_ne_bytes(a[16..24].try_into().unwrap());
    uaccess::copy_to_user(params, &[0u8; 6])?;
    a[28..32].copy_from_slice(&NV_OK.to_ne_bytes());
    Ok(())
}

fn gpu_id(d: &NvDevice) -> u32 { unsafe { *(d.nv_ptr().add(NV_STATE_GPU_ID) as *const u32) } }

/// nv_validate_ioctl_data: RM's table first, then the OS layer's.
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
    /// nvidia_poll: readable with POLLPRI once RM posted an event.
    fn poll(&self, _f: &File) -> u32 {
        if self.dev.is_none() { return POLLERR }
        let mut e = self.events.lock();
        if !e.queue.is_empty() || e.dataless_pending { e.dataless_pending = false; POLLPRI | POLLIN } else { 0 }
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    /// mmap: nvidia_mmap_helper maps what the last NV_ESC_RM_MAP_MEMORY on
    /// this fd recorded in the mmap context; with none it is EINVAL ("invalid
    /// mmap context"). Mapping system memory and BARs (PFN maps with UC/WC
    /// attributes) needs the stage 3/4 memory work.
    fn get_page(&self, _idx: u64) -> KResult<usize> {
        let has_context = with_file_va(self, false, |l| !l.is_null());
        if !has_context {
            crate::println!("NVRM: VM: invalid mmap context");
            return Err(EINVAL);
        }
        crate::println!("nvidia: mmap of an RM mapping is not implemented yet (stage 3/4)");
        Err(ENOSYS)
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
    /// nvidia_close / nvidia_ctl_close, then nv_free_file_private.
    fn drop(&mut self) {
        if let Some(dev) = self.dev {
            if TRACE.load(Ordering::Relaxed) { crate::println!("nvidia: close minor {}", dev.minor); }
            if dev.usage_count.fetch_sub(1, Ordering::AcqRel) == 1 {
                dev.flags().fetch_and(!NV_FLAG_INITIALIZED, Ordering::AcqRel);
            }
            unsafe { rm_cleanup_file_private(core::ptr::null_mut(), dev.nv_ptr() as *mut c_void, self.nvfp_ptr()) };
            // nvidia_dev_put for attached GPUs: none can be attached before stage 3.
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

/// /dev/nvidia-uvm and /dev/nvidia-uvm-tools until UVM itself arrives
/// (stage 5): UVM_INITIALIZE answers NV_ERR_NOT_SUPPORTED, which libcuda
/// takes as "no managed memory" and carries on without it (PLAN.md).
struct UvmRefusing { ino: u64, rdev: u64 }
const UVM_INITIALIZE: u32 = 0x3000_0001;
const UVM_DEINITIALIZE: u32 = 0x3000_0002;
impl Inode for UvmRefusing {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: self.rdev, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            // UVM_INITIALIZE_PARAMS { NvU64 flags; NV_STATUS rmStatus; }
            UVM_INITIALIZE => { uaccess::copy_to_user(arg + 8, &NV_ERR_NOT_SUPPORTED.to_ne_bytes())?; Ok(0) }
            UVM_DEINITIALIZE => Ok(0),
            _ => Err(ENOTTY),
        }
    }
    fn get_page(&self, _idx: u64) -> KResult<usize> { Err(EINVAL) }
    fn as_any(&self) -> &dyn Any { self }
}

/// open() of a 195:N node: nvidia_open / nvidia_ctl_open.
fn open_nv(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let minor = rdev & 0xff;
    if minor == NV_CTL_MINOR {
        let d = ctl();
        if d.usage_count.fetch_add(1, Ordering::AcqRel) == 0 {
            d.flags().fetch_or(NV_FLAG_INITIALIZED | NV_FLAG_CONTROL, Ordering::AcqRel);
        }
        return Ok(NvFile::new(Some(d), rdev));
    }
    // find_minor_locked: no GPU has this minor (GPU opens arrive with stage 3).
    if GPUS.lock().iter().any(|g| g.minor as u64 == minor) { todo!("nvidia: open of a GPU device is stage 3") }
    Err(ENODEV)
}

fn open_uvm(rdev: u64) -> KResult<Arc<dyn Inode>> {
    if rdev & 0xff > 1 { return Err(ENXIO) }
    Ok(Arc::new(UvmRefusing { ino: alloc_ino(), rdev }))
}

/// nv_module_state_init for the control device, then the device nodes.
pub fn init() {
    let d = NvDevice::new(NV_CTL_MINOR as u32);
    if unsafe { rm_init_event_locks(core::ptr::null_mut(), d.nv_ptr() as *mut c_void) } == 0 { panic!("nvidia: rm_init_event_locks failed") }
    CTL.store(d as *const NvDevice as *mut NvDevice, Ordering::Release);
    use crate::fs::dev::{register_chrdev, mknod, mkdev};
    register_chrdev(NV_MAJOR, "nvidia", open_nv);
    register_chrdev(NV_MAJOR, "nvidiactl", open_nv);
    register_chrdev(UVM_MAJOR, "nvidia-uvm", open_uvm);
    let _ = mknod(b"nvidiactl", S_IFCHR | 0o666, mkdev(NV_MAJOR, NV_CTL_MINOR));
    let _ = mknod(b"nvidia-uvm", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 0));
    let _ = mknod(b"nvidia-uvm-tools", S_IFCHR | 0o666, mkdev(UVM_MAJOR, 1));
}

// ---- imports the RM core calls ----

#[unsafe(no_mangle)] pub extern "C" fn nv_get_ctl_state() -> *mut c_void { ctl().nv_ptr() as *mut c_void }
#[unsafe(no_mangle)] pub unsafe extern "C" fn nv_get_dev_minor(nv: *mut c_void) -> u32 { unsafe { NvDevice::from_nv(nv) }.minor }

/// fget(fd) and check it is an NVIDIA device file; the reference held in
/// *os_private keeps the file open until nv_put_file_private.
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

/// The per-file mmap context list (nv-mmap.c).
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

/// nv_post_event: queue a copy of the event on its file and wake pollers.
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
