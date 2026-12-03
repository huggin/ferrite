//! NVIDIA's RM core (nv-kernel.o from NVIDIA's open GPU kernel modules,
//! built by scripts/fetch-nvidia.sh) hosted directly in ferrite. `os` holds
//! the OS-interface functions the core imports; anything not yet written is
//! a weak stub that names itself and panics.
use core::ffi::c_void;

pub mod os;
pub mod glue;

core::arch::global_asm!(include_str!(concat!(env!("OUT_DIR"), "/nv_stubs.s")), options(att_syntax));

// Retpoline thunks the core was compiled against. Raptor Lake has eIBRS, so
// a plain indirect jump is what Linux itself patches these to.
core::arch::global_asm!(r#"
.text
.irp reg, rax, rbx, rcx, rdx, rsi, rdi, rbp, r8, r9, r10, r11, r12, r13, r14, r15
.globl __x86_indirect_thunk_\reg
__x86_indirect_thunk_\reg:
    jmp *%\reg
.endr
"#, options(att_syntax));

#[unsafe(no_mangle)]
extern "C" fn nv_missing(name: *const u8) -> ! {
    let mut n = 0;
    while unsafe { *name.add(n) } != 0 { n += 1; }
    let s = core::str::from_utf8(unsafe { core::slice::from_raw_parts(name, n) }).unwrap_or("?");
    panic!("nvidia: RM core called unimplemented import {s}");
}

unsafe extern "C" {
    fn rm_init_rm(sp: *mut c_void) -> u8;
}

pub fn init() {
    let ok = unsafe { rm_init_rm(core::ptr::null_mut()) };
    crate::println!("nvidia: rm_init_rm -> {}", ok != 0);
}
