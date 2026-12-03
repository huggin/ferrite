//! Virtually contiguous kernel memory from individual pages (Linux vmalloc),
//! for large allocations that need no physical contiguity.
use alloc::collections::BTreeMap;
use crate::sync::SpinLock;
use super::{frame, paging};

pub const BASE: u64 = 0xffff_8200_0000_0000;
pub const END: u64 = 0xffff_8300_0000_0000;

struct Space { next: u64, live: BTreeMap<u64, u64> } // va -> pages
static SPACE: SpinLock<Space> = SpinLock::new(Space { next: BASE, live: BTreeMap::new() });

pub fn is_vmalloc(va: u64) -> bool { (BASE..END).contains(&va) }

/// Allocate `len` bytes of zeroed, page-backed, writable kernel memory.
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(4096) as u64;
    let va = {
        let mut s = SPACE.lock();
        let va = s.next;
        if va + (n + 1) * 4096 > END { return None }
        s.next += (n + 1) * 4096; // one guard page
        s.live.insert(va, n);
        va
    };
    for i in 0..n {
        let Some(pfn) = frame::alloc_zeroed() else { vfree(va as *mut u8); return None };
        *paging::walk_kernel(va + i * 4096) = ((pfn as u64) << 12) | paging::P | paging::W | paging::G | paging::NX;
    }
    Some(va as *mut u8)
}

pub fn vfree(p: *mut u8) {
    let va = p as u64;
    let Some(n) = SPACE.lock().live.remove(&va) else { return };
    for i in 0..n {
        let pte = paging::walk_kernel(va + i * 4096);
        if *pte & paging::P != 0 { frame::put(((*pte & paging::ADDR_MASK) >> 12) as usize); }
        *pte = 0;
        unsafe { crate::arch::cpu::invlpg(va + i * 4096) };
    }
}
