//! GDT/TSS/per-CPU block. Selector layout matches Linux so signal frames and
//! ptrace-visible segment values are identical:
//! 0x10 kernel CS, 0x18 kernel DS, 0x23 user32 CS, 0x2b user DS, 0x33 user CS, 0x40 TSS.
use core::arch::asm;
use super::cpu;

pub const KCS: u16 = 0x10;
pub const KDS: u16 = 0x18;
pub const UCS32: u16 = 0x23;
pub const UDS: u16 = 0x2b;
pub const UCS: u16 = 0x33;
const TSS_SEL: u16 = 0x40;

#[repr(C, packed)]
pub struct Tss {
    _r0: u32,
    pub rsp: [u64; 3],
    _r1: u64,
    pub ist: [u64; 7],
    _r2: u64,
    _r3: u16,
    iomap: u16,
}

/// Per-CPU data, reached through GS in kernel mode. Field offsets are used
/// from assembly: keep them in sync with `syscall.rs`/`trap.rs`.
#[repr(C, align(64))]
pub struct PerCpu {
    pub self_ptr: u64,      // 0
    pub kstack_top: u64,    // 8
    pub user_rsp: u64,      // 16
    pub current: u64,       // 24  *const Task
    pub cpu_id: u64,        // 32
    pub gdt: [u64; 10],
    pub tss: Tss,
}

static mut BSP: PerCpu = PerCpu {
    self_ptr: 0, kstack_top: 0, user_rsp: 0, current: 0, cpu_id: 0,
    gdt: [0; 10],
    tss: Tss { _r0: 0, rsp: [0; 3], _r1: 0, ist: [0; 7], _r2: 0, _r3: 0, iomap: 104 },
};
static mut DF_STACK: [u8; 16384] = [0; 16384];

#[inline(always)]
pub fn percpu() -> &'static mut PerCpu {
    let p: u64;
    unsafe { asm!("mov {}, gs:[0]", out(reg) p, options(nostack, preserves_flags, readonly)) };
    unsafe { &mut *(p as *mut PerCpu) }
}

/// Direct single-instruction load of `PerCpu::current` at `gs:[24]` (no `self_ptr` chase).
#[inline(always)]
pub fn current_ptr() -> u64 {
    let p: u64;
    unsafe { asm!("mov {}, gs:[24]", out(reg) p, options(nostack, preserves_flags, readonly)) };
    p
}

pub fn init_bsp() {
    unsafe {
        let pc = &mut *core::ptr::addr_of_mut!(BSP);
        pc.self_ptr = pc as *mut _ as u64;
        let g = &mut pc.gdt;
        g[0] = 0;
        g[1] = 0x00cf9a000000ffff; // 0x08 kernel32 (unused)
        g[2] = 0x00af9a000000ffff; // 0x10 kernel CS64
        g[3] = 0x00cf92000000ffff; // 0x18 kernel DS
        g[4] = 0x00cffa000000ffff; // 0x20 user CS32
        g[5] = 0x00cff2000000ffff; // 0x28 user DS
        g[6] = 0x00affa000000ffff; // 0x30 user CS64
        g[7] = 0;
        let tss = &pc.tss as *const Tss as u64;
        let lim = (core::mem::size_of::<Tss>() - 1) as u64;
        g[8] = (lim & 0xffff) | ((tss & 0xffffff) << 16) | (0x89 << 40) | ((tss >> 24) & 0xff) << 56;
        g[9] = tss >> 32;
        pc.tss.ist[0] = core::ptr::addr_of!(DF_STACK) as u64 + 16384;
        #[repr(C, packed)]
        struct Desc { lim: u16, base: u64 }
        let d = Desc { lim: (10 * 8 - 1) as u16, base: g.as_ptr() as u64 };
        asm!("lgdt [{}]", in(reg) &d, options(nostack));
        asm!(
            "push {cs}", "lea {t}, [rip + 2f]", "push {t}", "retfq", "2:",
            "mov ds, {ds:x}", "mov es, {ds:x}", "mov ss, {ds:x}",
            cs = in(reg) KCS as u64, t = out(reg) _, ds = in(reg) KDS as u64,
        );
        asm!("ltr {:x}", in(reg) TSS_SEL, options(nostack));
        // fs/gs selectors 0, GS base -> per-CPU
        asm!("mov fs, {0:x}", "mov gs, {0:x}", in(reg) 0u64, options(nostack));
        cpu::wrmsr(cpu::MSR_GS_BASE, pc as *mut _ as u64);
        cpu::wrmsr(cpu::MSR_KERNEL_GS_BASE, 0);
    }
}

pub fn set_kernel_stack(top: u64) {
    let pc = percpu();
    pc.kstack_top = top;
    pc.tss.rsp[0] = top;
}
