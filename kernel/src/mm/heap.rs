//! Kernel heap: power-of-two size classes (16..2048 B) with per-CPU caches
//! backed by a shared global freelist (SLUB-style per-CPU fast path, zero
//! cross-CPU lock contention on multi-core alloc/dealloc). Big blocks (> 2048 B)
//! go straight to the buddy/vmalloc allocator.
use core::alloc::{GlobalAlloc, Layout};
use crate::sync::{CachePadded, SpinLock};
use super::{frame, p2v, v2p, PAGE_SIZE};

const CLASSES: usize = 8; // 16 .. 2048
const CPU_MAX_OBJS: usize = 64;
const CPU_BATCH: usize = 32;

struct Heap { free: [usize; CLASSES] }
struct CpuHeap { free: [usize; CLASSES], count: [u16; CLASSES] }

static GLOBAL_HEAP: SpinLock<Heap> = SpinLock::new(Heap { free: [0; CLASSES] });
static CPU_HEAPS: [CachePadded<SpinLock<CpuHeap>>; crate::arch::smp::MAX_CPUS] =
    [const { CachePadded::new(SpinLock::new(CpuHeap { free: [0; CLASSES], count: [0; CLASSES] })) }; crate::arch::smp::MAX_CPUS];

pub struct KAlloc;

#[inline(always)]
fn class_of(size: usize) -> usize {
    let s = size.max(16).next_power_of_two();
    s.trailing_zeros() as usize - 4
}

#[inline(always)]
fn my_heap() -> &'static SpinLock<CpuHeap> {
    let c = (crate::arch::gdt::cpu_id_safe() as usize) & (crate::arch::smp::MAX_CPUS - 1);
    &CPU_HEAPS[c].0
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
        let mut h = my_heap().lock();
        if h.free[c] == 0 {
            // Try refilling a batch from GLOBAL_HEAP first before carving a new page.
            let mut got = 0usize;
            {
                let mut g = GLOBAL_HEAP.lock();
                while got < CPU_BATCH && g.free[c] != 0 {
                    let p = g.free[c];
                    g.free[c] = unsafe { *(p as *const usize) };
                    unsafe { *(p as *mut usize) = h.free[c] };
                    h.free[c] = p;
                    got += 1;
                }
            }
            if got == 0 {
                let Some(pfn) = frame::alloc_page() else { return core::ptr::null_mut() };
                let base = p2v((pfn as u64) << 12) as usize;
                let sz = 16 << c;
                let mut off = 0;
                while off < PAGE_SIZE {
                    unsafe { *((base + off) as *mut usize) = h.free[c] };
                    h.free[c] = base + off;
                    off += sz;
                    got += 1;
                }
            }
            h.count[c] = h.count[c].saturating_add(got as u16);
        }
        let p = h.free[c];
        h.free[c] = unsafe { *(p as *const usize) };
        h.count[c] = h.count[c].saturating_sub(1);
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
        let mut h = my_heap().lock();
        unsafe { *(p as *mut usize) = h.free[c] };
        h.free[c] = p as usize;
        h.count[c] = h.count[c].saturating_add(1);
        // Drain a batch back to GLOBAL_HEAP if this CPU's cache overflows (e.g.
        // cross-CPU producer/consumer freeing), preventing unbounded per-CPU hoarding.
        if (h.count[c] as usize) > CPU_MAX_OBJS {
            let mut head = 0usize;
            let mut tail = 0usize;
            for _ in 0..CPU_BATCH {
                let x = h.free[c];
                if x == 0 { break }
                h.free[c] = unsafe { *(x as *const usize) };
                h.count[c] = h.count[c].saturating_sub(1);
                if head == 0 { head = x; tail = x; } else {
                    unsafe { *(tail as *mut usize) = x };
                    tail = x;
                }
            }
            if head != 0 {
                let mut g = GLOBAL_HEAP.lock();
                unsafe { *(tail as *mut usize) = g.free[c] };
                g.free[c] = head;
            }
        }
    }
}

#[global_allocator]
static GLOBAL: KAlloc = KAlloc;
