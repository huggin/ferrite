//! IRQ-safe and plain spinlocks, with debug-build deadlock detection and
//! IRQ-context enforcement (SMP Stage 0).
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(debug_assertions)]
use core::sync::atomic::AtomicU32;
use crate::arch::cpu;

#[cfg(debug_assertions)]
const UNHELD: u32 = u32::MAX;
#[cfg(debug_assertions)]
const SPIN_LIMIT: u32 = 200_000_000;

#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn deadlock_panic(kind: &'static str, holder: u32) -> ! {
    let me = crate::arch::gdt::cpu_id_safe();
    panic!("{} deadlock on CPU {} (held by CPU {})", kind, me, holder);
}

#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn irq_lock_panic() -> ! {
    panic!("RawSpinLock acquired in IRQ context on CPU {}", crate::arch::gdt::cpu_id_safe());
}

pub struct SpinLock<T: ?Sized> {
    locked: AtomicBool,
    #[cfg(debug_assertions)]
    holder: AtomicU32,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}

pub struct SpinGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    irq: bool,
}

impl<T> SpinLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            #[cfg(debug_assertions)]
            holder: AtomicU32::new(UNHELD),
            data: UnsafeCell::new(v),
        }
    }
    pub fn into_inner(self) -> T { self.data.into_inner() }
}
impl<T: ?Sized> SpinLock<T> {
    #[inline]
    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq = cpu::irq_save();
        #[cfg(debug_assertions)]
        let mut spins = 0u32;
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.locked.load(Ordering::Relaxed) {
                cpu::pause();
                #[cfg(debug_assertions)]
                {
                    spins = spins.wrapping_add(1);
                    if spins == SPIN_LIMIT {
                        deadlock_panic("SpinLock", self.holder.load(Ordering::Relaxed));
                    }
                }
            }
        }
        #[cfg(debug_assertions)]
        self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
        SpinGuard { lock: self, irq }
    }
    #[inline]
    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq = cpu::irq_save();
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            #[cfg(debug_assertions)]
            self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
            Some(SpinGuard { lock: self, irq })
        } else { cpu::irq_restore(irq); None }
    }
    /// Caller guarantees exclusive access (e.g. panic path).
    pub unsafe fn force_unlock(&self) {
        #[cfg(debug_assertions)]
        self.holder.store(UNHELD, Ordering::Relaxed);
        self.locked.store(false, Ordering::Release);
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T: ?Sized> Deref for SpinGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for SpinGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for SpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        self.lock.holder.store(UNHELD, Ordering::Relaxed);
        self.lock.locked.store(false, Ordering::Release);
        cpu::irq_restore(self.irq);
    }
}

/// Plain spinlock (no IRQ disable). Use ONLY for locks never acquired from
/// hardware IRQ handlers (VFS, VM, etc.). Safe on UP (non-preemptible kernel)
/// and SMP; saves ~40 cycles/lock of `pushfq; cli; sti` on the syscall hot path.
/// Debug builds assert `!in_irq()` and detect deadlocks with holder CPU id.
pub struct RawSpinLock<T: ?Sized> {
    locked: AtomicBool,
    #[cfg(debug_assertions)]
    holder: AtomicU32,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for RawSpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for RawSpinLock<T> {}

pub struct RawSpinGuard<'a, T: ?Sized> {
    lock: &'a RawSpinLock<T>,
}

impl<T> RawSpinLock<T> {
    pub const fn new(v: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            #[cfg(debug_assertions)]
            holder: AtomicU32::new(UNHELD),
            data: UnsafeCell::new(v),
        }
    }
    pub fn into_inner(self) -> T { self.data.into_inner() }
}
impl<T: ?Sized> RawSpinLock<T> {
    #[inline]
    pub fn lock(&self) -> RawSpinGuard<'_, T> {
        #[cfg(debug_assertions)]
        if crate::arch::gdt::in_irq() { irq_lock_panic(); }
        #[cfg(debug_assertions)]
        let mut spins = 0u32;
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.locked.load(Ordering::Relaxed) {
                cpu::pause();
                #[cfg(debug_assertions)]
                {
                    spins = spins.wrapping_add(1);
                    if spins == SPIN_LIMIT {
                        deadlock_panic("RawSpinLock", self.holder.load(Ordering::Relaxed));
                    }
                }
            }
        }
        #[cfg(debug_assertions)]
        self.holder.store(crate::arch::gdt::cpu_id_safe(), Ordering::Relaxed);
        RawSpinGuard { lock: self }
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T: ?Sized> Deref for RawSpinGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for RawSpinGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for RawSpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        self.lock.holder.store(UNHELD, Ordering::Relaxed);
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// Write-once cell for boot-time globals.
pub struct Once<T> { v: UnsafeCell<Option<T>> }
unsafe impl<T: Send + Sync> Sync for Once<T> {}
impl<T> Once<T> {
    pub const fn new() -> Self { Self { v: UnsafeCell::new(None) } }
    pub fn set(&self, v: T) { unsafe { *self.v.get() = Some(v) } }
    #[inline] pub fn get(&self) -> &T { unsafe { (*self.v.get()).as_ref().unwrap_unchecked() } }
    pub fn try_get(&self) -> Option<&T> { unsafe { (*self.v.get()).as_ref() } }
}
