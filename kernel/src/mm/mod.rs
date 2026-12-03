pub mod frame;
pub mod heap;
pub mod paging;
pub mod vm;
pub mod uaccess;
pub mod vmalloc;

pub const PAGE_SIZE: usize = 4096;
pub const PHYS_OFFSET: u64 = 0xffff_8000_0000_0000;
pub const KVMA: u64 = 0xffff_ffff_8000_0000;
pub const USER_END: u64 = 0x0000_8000_0000_0000;

#[inline(always)]
pub fn p2v(pa: u64) -> u64 { pa + PHYS_OFFSET }
#[inline(always)]
pub fn v2p(va: u64) -> u64 {
    if va >= KVMA { va - KVMA } else { va - PHYS_OFFSET }
}
#[inline(always)]
pub fn page_ptr(pfn: usize) -> *mut u8 { p2v((pfn as u64) << 12) as *mut u8 }

unsafe extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}
pub fn kernel_phys_range() -> (u64, u64) {
    unsafe { (v2p(&__kernel_start as *const u8 as u64), v2p(&__kernel_end as *const u8 as u64)) }
}
