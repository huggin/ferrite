//! 32-bit PVH entry: build boot page tables, enter long mode, jump to `kmain`.
//!
//! Boot page tables map the first 4 GiB of physical memory three times:
//! identity (needed only until we jump high), the direct map at
//! 0xffff_8000_0000_0000, and the kernel image window at 0xffff_ffff_8000_0000.
//! `mm::paging::init` replaces them with the final kernel tables.

core::arch::global_asm!(
    r#"
.set KVMA, 0xffffffff80000000

.section .note.pvh, "a"
.balign 4
.long 4
.long 8
.long 18
.asciz "Xen"
.balign 4
.quad _pvh_start - KVMA

.section .boot.text, "ax"
.code32
.global _pvh_start
_pvh_start:
    cli
    cld
    mov %ebx, %esi
    mov $(boot_stack_top - KVMA), %esp

    /* zero .bss (boot tables and stack live outside it) */
    mov $(__bss_start - KVMA), %edi
    mov $(__bss_end - KVMA), %ecx
    sub %edi, %ecx
    xor %eax, %eax
    rep stosb

    /* 2048 x 2 MiB PD entries = 4 GiB */
    mov $(boot_pd - KVMA), %edi
    xor %ecx, %ecx
1:  mov %ecx, %eax
    shl $21, %eax
    or $0x83, %eax
    mov %eax, (%edi,%ecx,8)
    movl $0, 4(%edi,%ecx,8)
    inc %ecx
    cmp $2048, %ecx
    jb 1b

    /* CR4: PAE | PGE | OSFXSR | OSXMMEXCPT */
    mov %cr4, %eax
    or $((1<<5) | (1<<7) | (1<<9) | (1<<10)), %eax
    mov %eax, %cr4
    mov $(boot_pml4 - KVMA), %eax
    mov %eax, %cr3
    /* EFER: LME | NXE | SCE */
    mov $0xC0000080, %ecx
    rdmsr
    or $((1<<8) | (1<<11) | (1<<0)), %eax
    wrmsr
    /* CR0: PG | WP | NE | MP | PE, clear EM/TS */
    mov %cr0, %eax
    and $~((1<<2) | (1<<3)), %eax
    or $((1<<31) | (1<<16) | (1<<5) | (1<<1) | 1), %eax
    mov %eax, %cr0
    lgdt (boot_gdtr - KVMA)
    ljmp $0x10, $(long_entry - KVMA)

.code64
long_entry:
    mov $0x18, %eax
    mov %eax, %ds
    mov %eax, %es
    mov %eax, %ss
    xor %eax, %eax
    mov %eax, %fs
    mov %eax, %gs
    movabs $boot_stack_top, %rsp
    mov %esi, %edi
    xor %ebp, %ebp
    movabs $kmain, %rax
    call *%rax
2:  hlt
    jmp 2b

.section .data.boot, "aw"
.balign 4096
.global boot_pml4
boot_pml4:
    .quad boot_pdpt_low - KVMA + 3
    .fill 255, 8, 0
    .quad boot_pdpt_low - KVMA + 3
    .fill 254, 8, 0
    .quad boot_pdpt_high - KVMA + 3
boot_pdpt_low:
    .quad boot_pd - KVMA + 0x0003
    .quad boot_pd - KVMA + 0x1003
    .quad boot_pd - KVMA + 0x2003
    .quad boot_pd - KVMA + 0x3003
    .fill 508, 8, 0
boot_pdpt_high:
    .fill 510, 8, 0
    .quad boot_pd - KVMA + 0x0003
    .quad boot_pd - KVMA + 0x1003
boot_gdt:
    .quad 0
    .quad 0
    .quad 0x00af9a000000ffff
    .quad 0x00cf92000000ffff
boot_gdtr:
    .word boot_gdtr - boot_gdt - 1
    .quad boot_gdt - KVMA

.section .noinit, "aw", @nobits
.balign 4096
.global boot_pd
boot_pd:
    .skip 4096 * 4
.global boot_stack_bottom
boot_stack_bottom:
    .skip 65536
.global boot_stack_top
boot_stack_top:
.text
"#,
    options(att_syntax)
);
