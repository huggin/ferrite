//! Kernel heap: power-of-two size classes carved from pages; big blocks go
//! straight to the buddy allocator.
use core::alloc::{GlobalAlloc, Layout};
use crate::sync::SpinLock;
use super::{frame, p2v, v2p, PAGE_SIZE};

const CLASSES: usize = 8; // 16 .. 2048
struct Heap { free: [usize; CLASSES] }
static HEAP: SpinLock<Heap> = SpinLock::new(Heap { free: [0; CLASSES] });

pub struct KAlloc;

#[inline]
fn class_of(size: usize) -> usize {
    let s = size.max(16).next_power_of_two();
    s.trailing_zeros() as usize - 4
}

unsafe impl GlobalAlloc for KAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let size = l.size().max(l.align());
        if size > 2048 {
            let order = (size.div_ceil(PAGE_SIZE)).next_power_of_two().trailing_zeros() as usize;
            if order >= 10 { return super::vmalloc::vmalloc(size).unwrap_or(core::ptr::null_mut()) }
            return match frame::alloc_pages(order) { Some(pfn) => p2v((pfn as u64) << 12) as *mut u8, None => core::ptr::null_mut() };
        }
        let c = class_of(size);
        let mut h = HEAP.lock();
        if h.free[c] == 0 {
            let Some(pfn) = frame::alloc_page() else { return core::ptr::null_mut() };
            let base = p2v((pfn as u64) << 12) as usize;
            let sz = 16 << c;
            let mut off = 0;
            while off < PAGE_SIZE {
                unsafe { *((base + off) as *mut usize) = h.free[c] };
                h.free[c] = base + off;
                off += sz;
            }
        }
        let p = h.free[c];
        h.free[c] = unsafe { *(p as *const usize) };
        p as *mut u8
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let size = l.size().max(l.align());
        if size > 2048 {
            if super::vmalloc::is_vmalloc(p as u64) { return super::vmalloc::vfree(p) }
            let order = (size.div_ceil(PAGE_SIZE)).next_power_of_two().trailing_zeros() as usize;
            frame::free_pages((v2p(p as u64) >> 12) as usize, order);
            return;
        }
        let c = class_of(size);
        let mut h = HEAP.lock();
        unsafe { *(p as *mut usize) = h.free[c] };
        h.free[c] = p as usize;
    }
}

#[global_allocator]
static GLOBAL: KAlloc = KAlloc;
