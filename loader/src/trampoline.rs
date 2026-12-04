//! Leave UEFI's 64-bit long mode and enter the kernel's PVH entry point.
//!
//! The PVH boot ABI (xen/include/public/arch-x86/hvm/start_info.h) starts the
//! kernel in 32-bit protected mode: paging off, interrupts off, CS a flat
//! 32-bit code segment, DS/ES/SS flat 32-bit data segments, EBX = physical
//! address of `hvm_start_info`, CR0 = PE|ET, CR4 = 0.
//!
//! UEFI hands us 64-bit long mode with paging on and an identity map of all
//! memory. Leaving long mode (Intel SDM vol. 3, 10.8.5.4 "Switching Out of
//! IA-32e Mode Operation") goes:
//!   1. switch to compatibility mode: far transfer to a 32-bit code segment;
//!   2. clear CR0.PG, which turns paging off and clears EFER.LMA; the code
//!      doing it must sit on an identity-mapped page;
//!   3. clear EFER.LME.
//! The blob below is copied to a page below 4 GiB (so its addresses fit in 32
//! bits and are identity-mapped) and runs from there. It carries its own GDT
//! and a small stack in the same page.

use core::arch::global_asm;

global_asm!(
    r#"
.section .text
.balign 16
.global ferrite_tramp_start
ferrite_tramp_start:
.code64
    /* In: rdi = this page's physical address (< 4 GiB), rsi = start_info,
       rdx = PVH entry. Interrupts are already off; do it again anyway. */
    cli
    cld

    /* CR4.PCIDE must be clear before CR0.PG can be cleared (MOV to CR0
       faults otherwise); some firmware enables PCIDs. */
    mov %cr4, %rax
    and $~(1 << 17), %rax
    mov %rax, %cr4

    /* Point the GDTR in this page at the GDT in this page and load it. */
    lea (tramp_gdt - ferrite_tramp_start)(%rdi), %rax
    mov %rax, (tramp_gdtr + 2 - ferrite_tramp_start)(%rdi)
    lgdt (tramp_gdtr - ferrite_tramp_start)(%rdi)

    /* Stack at the top of this page, so it stays valid below 4 GiB. */
    lea 4096(%rdi), %rsp

    /* Park the arguments in registers that survive the mode switch:
       ebx = start_info (the PVH ABI wants it there), ebp = entry. */
    mov %esi, %ebx
    mov %edx, %ebp

    /* Far return into the 32-bit code segment (selector 0x10): CS.L=0,
       CS.D=1 with EFER.LMA still set is compatibility mode. */
    lea (tramp_compat - ferrite_tramp_start)(%rdi), %rax
    pushq $0x10
    push %rax
    lretq

.code32
tramp_compat:
    /* Flat 32-bit data segments (selector 0x18) everywhere. */
    mov $0x18, %eax
    mov %eax, %ds
    mov %eax, %es
    mov %eax, %fs
    mov %eax, %gs
    mov %eax, %ss

    /* Paging off. This page is identity-mapped, so the next instruction is
       fetched from the same physical address. EFER.LMA drops to 0 here. */
    mov %cr0, %eax
    and $0x7fffffff, %eax
    mov %eax, %cr0

    /* EFER.LME off: we are now in plain 32-bit protected mode. */
    mov $0xc0000080, %ecx
    rdmsr
    and $~(1 << 8), %eax
    wrmsr

    /* PVH ABI register state: CR4 = 0, CR0 = PE | ET. */
    xor %eax, %eax
    mov %eax, %cr4
    mov $0x11, %eax
    mov %eax, %cr0

    /* Enter the kernel: EBX = start_info, everything else is scratch. */
    mov %ebp, %eax
    xor %ecx, %ecx
    xor %edx, %edx
    xor %esi, %esi
    xor %edi, %edi
    xor %ebp, %ebp
    jmp *%eax

.balign 16
tramp_gdt:
    .quad 0                      /* 0x00 null */
    .quad 0x00af9a000000ffff     /* 0x08 64-bit code (unused) */
    .quad 0x00cf9a000000ffff     /* 0x10 32-bit code, base 0, limit 4 GiB */
    .quad 0x00cf92000000ffff     /* 0x18 32-bit data, base 0, limit 4 GiB */
tramp_gdtr:
    .word tramp_gdtr - tramp_gdt - 1
    .quad 0                      /* base, patched at run time */
.global ferrite_tramp_end
ferrite_tramp_end:
.code64
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static ferrite_tramp_start: u8;
    static ferrite_tramp_end: u8;
}

/// The position-independent blob that `enter` copies below 4 GiB.
pub fn blob() -> &'static [u8] {
    unsafe {
        let s = &raw const ferrite_tramp_start;
        let e = &raw const ferrite_tramp_end;
        core::slice::from_raw_parts(s, e as usize - s as usize)
    }
}

/// Copy the blob to `page` (an identity-mapped, executable page below 4 GiB)
/// and jump to it. Must be called after ExitBootServices with interrupts off.
pub unsafe fn enter(page: u64, start_info: u32, entry: u32) -> ! {
    let b = blob();
    assert!(b.len() <= 3072, "trampoline blob too big");
    unsafe {
        core::ptr::copy_nonoverlapping(b.as_ptr(), page as *mut u8, b.len());
        core::arch::asm!(
            "jmp {page}",
            page = in(reg) page,
            in("rdi") page,
            in("rsi") start_info as u64,
            in("rdx") entry as u64,
            options(noreturn),
        )
    }
}
