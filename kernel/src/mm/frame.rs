//! Physical page allocator: binary buddy over all RAM, plus per-page refcounts
//! (used for copy-on-write and shared file pages).
use core::sync::atomic::{AtomicU32, Ordering};
use crate::sync::SpinLock;
use super::{p2v, PAGE_SIZE};

pub const MAX_ORDER: usize = 11; // up to 4 MiB blocks

#[repr(C)]
pub struct PageMeta {
    pub refcount: AtomicU32,
    order: u8,     // valid when free
    free: u8,
    _pad: [u8; 2],
}

struct Buddy {
    heads: [usize; MAX_ORDER], // pfn of first free block, NONE if empty
    meta: *mut PageMeta,
    npages: usize,
    free_pages: usize,
}
unsafe impl Send for Buddy {}

const NONE: usize = usize::MAX;

#[repr(C)]
struct Link { next: usize, prev: usize }

static BUDDY: SpinLock<Buddy> = SpinLock::new(Buddy { heads: [NONE; MAX_ORDER], meta: core::ptr::null_mut(), npages: 0, free_pages: 0 });
static mut META: *mut PageMeta = core::ptr::null_mut();
static mut NPAGES: usize = 0;

#[inline(always)]
fn link(pfn: usize) -> &'static mut Link { unsafe { &mut *(p2v((pfn as u64) << 12) as *mut Link) } }

impl Buddy {
    #[inline] fn m(&self, pfn: usize) -> &mut PageMeta { unsafe { &mut *self.meta.add(pfn) } }
    fn push(&mut self, pfn: usize, order: usize) {
        let head = self.heads[order];
        let l = link(pfn);
        l.next = head; l.prev = NONE;
        if head != NONE { link(head).prev = pfn; }
        self.heads[order] = pfn;
        let m = self.m(pfn); m.free = 1; m.order = order as u8;
    }
    fn remove(&mut self, pfn: usize, order: usize) {
        let l = link(pfn);
        let (n, p) = (l.next, l.prev);
        if p != NONE { link(p).next = n } else { self.heads[order] = n }
        if n != NONE { link(n).prev = p }
        self.m(pfn).free = 0;
    }
    fn alloc(&mut self, order: usize) -> Option<usize> {
        let mut o = order;
        while o < MAX_ORDER && self.heads[o] == NONE { o += 1 }
        if o == MAX_ORDER { return None }
        let pfn = self.heads[o];
        self.remove(pfn, o);
        while o > order {
            o -= 1;
            self.push(pfn + (1 << o), o);
        }
        self.free_pages -= 1 << order;
        Some(pfn)
    }
    fn free(&mut self, mut pfn: usize, mut order: usize) {
        self.free_pages += 1 << order;
        while order + 1 < MAX_ORDER {
            let buddy = pfn ^ (1 << order);
            if buddy >= self.npages { break }
            let bm = self.m(buddy);
            if bm.free == 0 || bm.order as usize != order { break }
            self.remove(buddy, order);
            pfn &= !(1 << order);
            order += 1;
        }
        self.push(pfn, order);
    }
}

/// Memory regions handed over by the boot protocol, minus reserved ranges.
pub fn init(regions: &[(u64, u64)]) {
    let max = regions.iter().map(|r| r.1).max().unwrap_or(0);
    let npages = (max as usize).div_ceil(PAGE_SIZE);
    let meta_bytes = npages * core::mem::size_of::<PageMeta>();
    // carve metadata from the first region big enough
    let mut carved = None;
    for r in regions {
        let start = (r.0 + 4095) & !4095;
        if r.1 > start && (r.1 - start) as usize >= meta_bytes + PAGE_SIZE {
            carved = Some((start, start + ((meta_bytes as u64 + 4095) & !4095)));
            break;
        }
    }
    let (ms, me) = carved.expect("no room for page metadata");
    let meta = p2v(ms) as *mut PageMeta;
    unsafe {
        core::ptr::write_bytes(meta as *mut u8, 0, meta_bytes);
        META = meta;
        NPAGES = npages;
    }
    let mut b = BUDDY.lock();
    b.meta = meta;
    b.npages = npages;
    for r in regions {
        let mut s = (r.0 + 4095) >> 12;
        let e = r.1 >> 12;
        if s < me >> 12 && e > ms >> 12 {
            // split around the metadata
            let (a, z) = (ms >> 12, me >> 12);
            add_range(&mut b, s as usize, a.max(s) as usize);
            s = z.max(s);
        }
        add_range(&mut b, s as usize, e as usize);
    }
}

fn add_range(b: &mut Buddy, mut s: usize, e: usize) {
    while s < e {
        let mut order = 0;
        while order + 1 < MAX_ORDER && s & ((1 << (order + 1)) - 1) == 0 && s + (1 << (order + 1)) <= e { order += 1 }
        b.free(s, order);
        s += 1 << order;
    }
}

#[inline]
pub fn meta(pfn: usize) -> &'static PageMeta { unsafe { &*META.add(pfn) } }

/// Allocate 2^order contiguous pages, refcount 1. Contents undefined.
pub fn alloc_pages(order: usize) -> Option<usize> {
    let pfn = BUDDY.lock().alloc(order)?;
    meta(pfn).refcount.store(1, Ordering::Relaxed);
    Some(pfn)
}
pub fn alloc_page() -> Option<usize> { alloc_pages(0) }
pub fn alloc_zeroed() -> Option<usize> {
    let pfn = alloc_page()?;
    unsafe { core::ptr::write_bytes(p2v((pfn as u64) << 12) as *mut u8, 0, PAGE_SIZE) };
    Some(pfn)
}
pub fn free_pages(pfn: usize, order: usize) { BUDDY.lock().free(pfn, order) }

#[inline]
pub fn get(pfn: usize) { meta(pfn).refcount.fetch_add(1, Ordering::Relaxed); }
/// Drop one reference to a single page; frees it at zero.
#[inline]
pub fn put(pfn: usize) {
    if meta(pfn).refcount.fetch_sub(1, Ordering::AcqRel) == 1 { free_pages(pfn, 0) }
}
#[inline]
pub fn refcount(pfn: usize) -> u32 { meta(pfn).refcount.load(Ordering::Acquire) }

pub fn stats() -> (usize, usize) { let b = BUDDY.lock(); (b.npages, b.free_pages) }
#[allow(dead_code)]
pub fn npages() -> usize { unsafe { NPAGES } }
