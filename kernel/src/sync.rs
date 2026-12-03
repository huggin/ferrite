//! IRQ-safe spinlock. Uniprocessor today; correct on SMP.
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::cpu;

pub struct SpinLock<T: ?Sized> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}

pub struct SpinGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    irq: bool,
}

impl<T> SpinLock<T> {
    pub const fn new(v: T) -> Self { Self { locked: AtomicBool::new(false), data: UnsafeCell::new(v) } }
    pub fn into_inner(self) -> T { self.data.into_inner() }
}
impl<T: ?Sized> SpinLock<T> {
    #[inline]
    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq = cpu::irq_save();
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.locked.load(Ordering::Relaxed) { cpu::pause(); }
        }
        SpinGuard { lock: self, irq }
    }
    #[inline]
    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq = cpu::irq_save();
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            Some(SpinGuard { lock: self, irq })
        } else { cpu::irq_restore(irq); None }
    }
    /// Caller guarantees exclusive access (e.g. panic path).
    pub unsafe fn force_unlock(&self) { self.locked.store(false, Ordering::Release) }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
    #[inline] pub fn data_ptr(&self) -> *mut T { self.data.get() }
}
impl<T: ?Sized> Deref for SpinGuard<'_, T> { type Target = T; fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } } }
impl<T: ?Sized> DerefMut for SpinGuard<'_, T> { fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } } }
impl<T: ?Sized> Drop for SpinGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        cpu::irq_restore(self.irq);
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
