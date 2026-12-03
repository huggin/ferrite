//! User memory access with exception fixups. All copies go through one
//! `rep movsb` (FSRM on Raptor Lake makes it the fastest copy for every size);
//! a fault on it is resolved by the page-fault handler or turned into EFAULT.
use alloc::vec::Vec;
use core::arch::global_asm;
use crate::errno::*;
use super::USER_END;

global_asm!(r#"
.text
.global uaccess_copy
uaccess_copy:
    mov %rdx, %rcx
    stac
.global uaccess_insn
uaccess_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_fixup
uaccess_fixup:
    clac
    mov %rcx, %rax
    ret

/* u32 compare-exchange on user memory: (ptr, expected, new) -> old in eax, rdx=0 ok / 1 fault */
.global uaccess_cmpxchg32
uaccess_cmpxchg32:
    mov %esi, %eax
    xor %ecx, %ecx
    stac
.global uaccess_cmpxchg_insn
uaccess_cmpxchg_insn:
    lock cmpxchg %edx, (%rdi)
    clac
    mov %rcx, %rdx
    ret
.global uaccess_cmpxchg_fixup
uaccess_cmpxchg_fixup:
    clac
    mov $1, %edx
    ret
"#, options(att_syntax));

unsafe extern "C" {
    fn uaccess_copy(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_cmpxchg32(p: *mut u32, expected: u32, new: u32) -> u128;
    static uaccess_insn: u8;
    static uaccess_fixup: u8;
    static uaccess_cmpxchg_insn: u8;
    static uaccess_cmpxchg_fixup: u8;
}

/// If a kernel-mode fault happened inside a user-copy instruction, return the fixup address.
pub fn fixup_for(rip: u64) -> Option<u64> {
    unsafe {
        if rip == &uaccess_insn as *const u8 as u64 { return Some(&uaccess_fixup as *const u8 as u64) }
        if rip == &uaccess_cmpxchg_insn as *const u8 as u64 { return Some(&uaccess_cmpxchg_fixup as *const u8 as u64) }
    }
    None
}

#[inline]
pub fn check(addr: u64, len: usize) -> KResult<()> {
    match addr.checked_add(len as u64) {
        Some(e) if e <= USER_END => Ok(()),
        _ => Err(EFAULT),
    }
}

pub fn copy_from_user(dst: &mut [u8], src: u64) -> KResult<()> {
    check(src, dst.len())?;
    if dst.is_empty() { return Ok(()) }
    if unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) } != 0 { return Err(EFAULT) }
    Ok(())
}
pub fn copy_to_user(dst: u64, src: &[u8]) -> KResult<()> {
    check(dst, src.len())?;
    if src.is_empty() { return Ok(()) }
    if unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), src.len()) } != 0 { return Err(EFAULT) }
    Ok(())
}
/// Zero user memory.
pub fn clear_user(dst: u64, mut len: usize) -> KResult<()> {
    static ZERO: [u8; 4096] = [0; 4096];
    let mut d = dst;
    while len > 0 {
        let n = len.min(4096);
        copy_to_user(d, &ZERO[..n])?;
        d += n as u64; len -= n;
    }
    Ok(())
}

pub fn read<T: Copy>(addr: u64) -> KResult<T> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    let b = unsafe { core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>()) };
    copy_from_user(b, addr)?;
    Ok(unsafe { v.assume_init() })
}
pub fn write<T: Copy>(addr: u64, v: &T) -> KResult<()> {
    let b = unsafe { core::slice::from_raw_parts(v as *const T as *const u8, core::mem::size_of::<T>()) };
    copy_to_user(addr, b)
}
pub fn cmpxchg32(addr: u64, expected: u32, new: u32) -> KResult<u32> {
    check(addr, 4)?;
    if addr & 3 != 0 { return Err(EINVAL) }
    let r = unsafe { uaccess_cmpxchg32(addr as *mut u32, expected, new) };
    if (r >> 64) as u64 != 0 { return Err(EFAULT) }
    Ok(r as u32)
}

/// Read a NUL-terminated string (without the NUL), at most `max` bytes.
pub fn read_cstr(addr: u64, max: usize) -> KResult<Vec<u8>> {
    // common case: short string within one page, one exact allocation
    let mut buf = [0u8; 256];
    let n = (4096 - (addr & 4095) as usize).min(buf.len());
    copy_from_user(&mut buf[..n], addr)?;
    if let Some(z) = buf[..n].iter().position(|&b| b == 0) { return Ok(buf[..z].to_vec()) }
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(&buf[..n]);
    let mut a = addr + n as u64;
    loop {
        let to_page = 4096 - (a & 4095) as usize;
        let n = to_page.min(buf.len());
        copy_from_user(&mut buf[..n], a)?;
        if let Some(z) = buf[..n].iter().position(|&b| b == 0) {
            out.extend_from_slice(&buf[..z]);
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max { return Err(ENAMETOOLONG) }
        a += n as u64;
    }
}

/// Read a NULL-terminated array of string pointers (argv/envp).
pub fn read_strv(addr: u64) -> KResult<Vec<Vec<u8>>> {
    let mut v = Vec::new();
    if addr == 0 { return Ok(v) }
    let mut total = 0;
    for i in 0.. {
        let p: u64 = read(addr + i * 8)?;
        if p == 0 { break }
        let s = read_cstr(p, 128 * 1024)?;
        total += s.len() + 1;
        if total > 2 * 1024 * 1024 { return Err(E2BIG) }
        v.push(s);
    }
    Ok(v)
}
