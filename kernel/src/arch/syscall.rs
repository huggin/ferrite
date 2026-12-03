//! SYSCALL/SYSRET entry. Builds a TrapFrame identical to the trap path; the
//! exit takes SYSRET when rcx/r11 still match rip/rflags (the common case) and
//! IRET otherwise (signal delivery, sigreturn, execve).
use core::arch::global_asm;
use super::cpu::*;
use super::gdt::{KCS, UCS32};

global_asm!(r#"
.text
.global syscall_entry
syscall_entry:
    swapgs
    mov %rsp, %gs:16
    mov %gs:8, %rsp
    push $0x2b
    push %gs:16
    push %r11
    push $0x33
    push %rcx
    push %rax          /* err slot = orig_rax */
    push $-1           /* vector = -1 marks a syscall frame */
    push %rdi
    push %rsi
    push %rdx
    push %rcx
    push %rax
    push %r8
    push %r9
    push %r10
    push %r11
    push %rbx
    push %rbp
    push %r12
    push %r13
    push %r14
    push %r15
    mov %rsp, %rdi
    call syscall_handler
    /* returns with interrupts disabled */
    mov 136(%rsp), %rcx   /* rip */
    cmp %rcx, 88(%rsp)    /* frame.rcx */
    jne 9f
    mov 152(%rsp), %r11   /* rflags */
    cmp %r11, 48(%rsp)    /* frame.r11 */
    jne 9f
    cmpq $0x33, 144(%rsp)
    jne 9f
    shr $47, %rcx
    jnz 9f
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rbp
    pop %rbx
    pop %r11
    pop %r10
    pop %r9
    pop %r8
    pop %rax
    pop %rcx
    pop %rdx
    pop %rsi
    pop %rdi
    mov 40(%rsp), %rsp    /* frame.rsp, 40 bytes above frame.vector */
    swapgs
    sysretq
9:  jmp trap_return
"#, options(att_syntax));

unsafe extern "C" { fn syscall_entry(); }

pub fn init() {
    unsafe {
        wrmsr(MSR_LSTAR, syscall_entry as usize as u64);
        // STAR[47:32] = kernel CS, STAR[63:48] = user base (CS32): sysret CS = +16, SS = +8
        wrmsr(MSR_STAR, ((UCS32 as u64) << 48) | ((KCS as u64) << 32));
        // mask IF, TF, DF, AC, NT on entry
        wrmsr(MSR_SFMASK, (1 << 9) | (1 << 8) | (1 << 10) | (1 << 18) | (1 << 14));
    }
}
