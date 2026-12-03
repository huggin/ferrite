//! Tasks (threads) and processes (thread groups).
pub mod sched;
pub mod wait;
pub mod signal;
pub mod exec;
pub mod process;
pub mod futex;

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use crate::arch::{cpu, gdt};
use crate::arch::trap::TrapFrame;
use crate::fs::{FdTable, Inode};
use crate::mm::{frame, p2v, vm::Mm};
use crate::sync::SpinLock;
use signal::{SigAction, SigInfo};
use wait::WaitQueue;

pub const KSTACK_ORDER: usize = 2;
pub const KSTACK_SIZE: u64 = 4096 << KSTACK_ORDER;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum State { New = 0, Runnable = 1, Running = 2, Sleeping = 3, Stopped = 4, Dead = 5 }

/// XSAVE area (standard format). x87 + SSE + AVX on Raptor Lake = 832 bytes.
pub const XSAVE_MAX: usize = 1024;
#[repr(C, align(64))]
#[derive(Clone)]
pub struct FpuArea(pub [u8; XSAVE_MAX]);
impl FpuArea {
    /// All components in their init state (xstate_bv = 0); legacy fields set
    /// so the area is also valid if read as an FXSAVE image.
    pub fn initial() -> Self {
        let mut a = FpuArea([0; XSAVE_MAX]);
        a.0[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        a.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        a.0[28..32].copy_from_slice(&0xffffu32.to_le_bytes());
        a
    }
}

static XSAVE_SIZE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(512);
pub const XCR0: u64 = 0b111; // x87 | SSE | AVX
pub fn xsave_size() -> usize { XSAVE_SIZE.load(Ordering::Relaxed) }
/// Enable XSAVE with x87/SSE/AVX for user space.
pub fn fpu_init() {
    unsafe {
        cpu::write_cr4(cpu::read_cr4() | (1 << 18));
        core::arch::asm!("xsetbv", in("ecx") 0u32, in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
    }
    let (_, ebx, _, _) = cpu::cpuid(0xd, 0);
    assert!(ebx as usize <= XSAVE_MAX);
    XSAVE_SIZE.store(ebx as usize, Ordering::Relaxed);
}

pub struct FsCtx { pub cwd: Arc<dyn Inode>, pub cwd_path: Vec<u8>, pub umask: u32 }

#[derive(Clone, Copy, Default)]
pub struct Creds { pub uid: u32, pub euid: u32, pub suid: u32, pub gid: u32, pub egid: u32, pub sgid: u32 }

pub struct ThreadSig {
    pub mask: u64,
    pub pending: u64,
    pub info: [SigInfo; 64],
    pub altstack: (u64, u64, i32), // sp, size, flags
    pub saved_mask: Option<u64>,   // restore after handler (sigsuspend/ppoll)
}

pub struct Task {
    pub tid: i32,
    kstack: usize,
    pub ctx_rsp: UnsafeCell<u64>,
    state: AtomicU32,
    pub proc: Arc<process::Process>,
    pub mm: SpinLock<Arc<Mm>>,
    pml4: AtomicU64,
    pub files: SpinLock<Arc<SpinLock<FdTable>>>,
    pub fs: SpinLock<Arc<SpinLock<FsCtx>>>,
    pub sig: SpinLock<ThreadSig>,
    pub fpu: UnsafeCell<FpuArea>,
    pub fs_base: AtomicU64,
    pub gs_base: AtomicU64,
    pub clear_child_tid: AtomicU64,
    pub robust_list: AtomicU64,
    pub vfork_done: SpinLock<Option<Arc<(WaitQueue, AtomicU32)>>>,
    pub comm: SpinLock<[u8; 16]>,
    pub exit_code: AtomicI32,
    pub start_time: u64,
    pub utime_ns: AtomicU64,
}
unsafe impl Sync for Task {}
unsafe impl Send for Task {}

static TASKS: SpinLock<BTreeMap<i32, Weak<Task>>> = SpinLock::new(BTreeMap::new());
static NEXT_TID: AtomicI32 = AtomicI32::new(1);

pub fn alloc_tid() -> i32 { NEXT_TID.fetch_add(1, Ordering::Relaxed) }
pub fn find_task(tid: i32) -> Option<Arc<Task>> { TASKS.lock().get(&tid).and_then(|w| w.upgrade()) }
pub fn all_tids() -> Vec<i32> { TASKS.lock().keys().copied().collect() }

impl Task {
    pub fn new(tid: i32, proc: Arc<process::Process>, mm: Arc<Mm>, files: Arc<SpinLock<FdTable>>, fs: Arc<SpinLock<FsCtx>>) -> Arc<Task> {
        let kstack = frame::alloc_pages(KSTACK_ORDER).expect("kstack");
        let pml4 = mm.pml4;
        let t = Arc::new(Task {
            tid, kstack, ctx_rsp: UnsafeCell::new(0), state: AtomicU32::new(State::New as u32),
            proc, mm: SpinLock::new(mm), pml4: AtomicU64::new(pml4),
            files: SpinLock::new(files), fs: SpinLock::new(fs),
            sig: SpinLock::new(ThreadSig { mask: 0, pending: 0, info: [SigInfo::default(); 64], altstack: (0, 0, 2), saved_mask: None }),
            fpu: UnsafeCell::new(FpuArea::initial()),
            fs_base: AtomicU64::new(0), gs_base: AtomicU64::new(0),
            clear_child_tid: AtomicU64::new(0), robust_list: AtomicU64::new(0),
            vfork_done: SpinLock::new(None), comm: SpinLock::new([0; 16]),
            exit_code: AtomicI32::new(0), start_time: crate::time::now(), utime_ns: AtomicU64::new(0),
        });
        TASKS.lock().insert(tid, Arc::downgrade(&t));
        t
    }

    #[inline] pub fn state(&self) -> State { unsafe { core::mem::transmute(self.state.load(Ordering::Acquire)) } }
    #[inline] pub fn set_state(&self, s: State) { self.state.store(s as u32, Ordering::Release) }
    #[inline] pub fn kstack_top(&self) -> u64 { p2v((self.kstack as u64) << 12) + KSTACK_SIZE }
    /// The user-mode register frame at the top of the kernel stack.
    #[inline] pub fn frame(&self) -> &mut TrapFrame {
        unsafe { &mut *((self.kstack_top() - core::mem::size_of::<TrapFrame>() as u64) as *mut TrapFrame) }
    }
    #[inline] pub fn mm(&self) -> Arc<Mm> { self.mm.lock().clone() }
    #[inline] pub fn mm_pml4(&self) -> u64 { self.pml4.load(Ordering::Relaxed) }
    pub fn set_mm(&self, mm: Arc<Mm>) -> Arc<Mm> {
        self.pml4.store(mm.pml4, Ordering::Relaxed);
        core::mem::replace(&mut *self.mm.lock(), mm)
    }
    pub fn files(&self) -> Arc<SpinLock<FdTable>> { self.files.lock().clone() }
    pub fn cwd(&self) -> (Arc<dyn Inode>, Vec<u8>) { let f = self.fs.lock().clone(); let g = f.lock(); (g.cwd.clone(), g.cwd_path.clone()) }
    pub fn umask(&self) -> u32 { self.fs.lock().lock().umask }
    pub fn pid(&self) -> i32 { self.proc.pid }

    /// Prepare the kernel stack so the first switch lands in `task_entry`,
    /// which returns to user mode with `frame`.
    pub fn prime(&self, frame: &TrapFrame) {
        *self.frame() = *frame;
        let top = self.kstack_top() - core::mem::size_of::<TrapFrame>() as u64;
        let sp = top - 8 * 7;
        unsafe {
            let s = sp as *mut u64;
            for i in 0..6 { *s.add(i) = 0; }
            *s.add(6) = sched::task_entry as usize as u64;
            *self.ctx_rsp.get() = sp;
        }
    }

    pub fn save_user_state(&self) {
        unsafe {
            core::arch::asm!("xsaveopt64 [{}]", in(reg) self.fpu.get(), in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
            self.fs_base.store(cpu::rdmsr(cpu::MSR_FS_BASE), Ordering::Relaxed);
            self.gs_base.store(cpu::rdmsr(cpu::MSR_KERNEL_GS_BASE), Ordering::Relaxed);
        }
    }
    pub fn restore_user_state(&self) {
        unsafe {
            core::arch::asm!("xrstor64 [{}]", in(reg) self.fpu.get(), in("eax") XCR0 as u32, in("edx") 0u32, options(nostack));
            cpu::wrmsr(cpu::MSR_FS_BASE, self.fs_base.load(Ordering::Relaxed));
            cpu::wrmsr(cpu::MSR_KERNEL_GS_BASE, self.gs_base.load(Ordering::Relaxed));
        }
    }

    pub fn signal_pending(&self) -> bool {
        let s = self.sig.lock();
        let shared = self.proc.shared_pending.load(Ordering::Acquire);
        (s.pending | shared) & !s.mask != 0 || (s.pending | shared) & signal::UNBLOCKABLE != 0
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        frame::free_pages(self.kstack, KSTACK_ORDER);
        let mut t = TASKS.lock();
        if t.get(&self.tid).map(|w| w.strong_count() == 0).unwrap_or(false) { t.remove(&self.tid); }
    }
}

#[inline]
pub fn current() -> &'static Task { unsafe { &*(gdt::percpu().current as *const Task) } }
pub fn current_arc() -> Arc<Task> {
    let p = gdt::percpu().current as *const Task;
    unsafe { Arc::increment_strong_count(p); Arc::from_raw(p) }
}

/// Work done on every return to user mode: preemption and signal delivery.
pub fn exit_to_user(f: &mut TrapFrame) {
    loop {
        cpu::irq_disable();
        if sched::need_resched() {
            cpu::irq_enable();
            sched::schedule();
            continue;
        }
        let cur = current();
        if cur.signal_pending() {
            cpu::irq_enable();
            if signal::deliver(f) { continue }
            cpu::irq_disable();
        }
        break;
    }
    // a syscall interrupted with nothing to handle it restarts transparently
    if f.vector == u64::MAX {
        let r = f.rax as i64;
        if r <= -512 && r >= -516 { f.rax = f.err; f.rip -= 2; f.vector = 0; }
    }
}
