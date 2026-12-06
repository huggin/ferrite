//! Linux Seccomp-BPF (`seccomp(2)`, `PR_SET_SECCOMP`, `PR_GET_SECCOMP`,
//! `PR_SET_NO_NEW_PRIVS`, `PR_GET_NO_NEW_PRIVS`).
//!
//! Zero-overhead hot path: unsandboxed tasks have `seccomp_mode == 0` (single
//! relaxed load on `Task` already in L1, predicted not-taken branch).

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::arch::trap::TrapFrame;
use crate::errno::*;
use crate::mm::uaccess;
use crate::ns::{ns_capable, CAP_SYS_ADMIN};
use crate::task::{current, current_arc, process, signal};

// ---- Linux UAPI constants (<linux/seccomp.h>, <linux/filter.h>) ----

pub const SECCOMP_MODE_DISABLED: u8 = 0;
pub const SECCOMP_MODE_STRICT: u8 = 1;
pub const SECCOMP_MODE_FILTER: u8 = 2;

pub const SECCOMP_SET_MODE_STRICT: u32 = 0;
pub const SECCOMP_SET_MODE_FILTER: u32 = 1;
pub const SECCOMP_GET_ACTION_AVAIL: u32 = 2;
pub const SECCOMP_GET_NOTIF_SIZES: u32 = 3;

pub const SECCOMP_FILTER_FLAG_TSYNC: u32 = 1 << 0;
pub const SECCOMP_FILTER_FLAG_LOG: u32 = 1 << 1;
pub const SECCOMP_FILTER_FLAG_SPEC_ALLOW: u32 = 1 << 2;
pub const SECCOMP_FILTER_FLAG_NEW_LISTENER: u32 = 1 << 3;
pub const SECCOMP_FILTER_FLAG_TSYNC_ESRCH: u32 = 1 << 4;

pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
pub const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;
pub const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
pub const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

pub const SECCOMP_RET_ACTION_FULL: u32 = 0xffff_0000;
pub const SECCOMP_RET_DATA: u32 = 0x0000_ffff;

pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
pub const SYS_SECCOMP: i32 = 1;

const BPF_MAXINSNS: usize = 4096;
const BPF_MEMWORDS: usize = 16;

// Classic BPF classes & ops
const BPF_LD: u16 = 0x00;
const BPF_LDX: u16 = 0x01;
const BPF_ST: u16 = 0x02;
const BPF_STX: u16 = 0x03;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;
const BPF_MISC: u16 = 0x07;

const BPF_W: u16 = 0x00;
const BPF_IMM: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_MEM: u16 = 0x60;
const BPF_LEN: u16 = 0x80;

const BPF_ADD: u16 = 0x00;
const BPF_SUB: u16 = 0x10;
const BPF_MUL: u16 = 0x20;
const BPF_DIV: u16 = 0x30;
const BPF_OR: u16 = 0x40;
const BPF_AND: u16 = 0x50;
const BPF_LSH: u16 = 0x60;
const BPF_RSH: u16 = 0x70;
const BPF_NEG: u16 = 0x80;
const BPF_MOD: u16 = 0x90;
const BPF_XOR: u16 = 0xa0;

const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGT: u16 = 0x20;
const BPF_JGE: u16 = 0x30;
const BPF_JSET: u16 = 0x40;

const BPF_K: u16 = 0x00;
const BPF_X: u16 = 0x08;
const BPF_A: u16 = 0x10;

const BPF_TAX: u16 = 0x00;
const BPF_TXA: u16 = 0x80;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BpfInsn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFprog {
    len: u16,
    _pad: [u16; 3],
    filter: u64,
}

/// Immutable, shareable filter chain node (COW across `fork`/`clone`).
pub struct SeccompFilter {
    pub prog: Box<[BpfInsn]>,
    pub prev: Option<Arc<SeccompFilter>>,
}

impl SeccompFilter {
    /// True if `ancestor` is `None` or appears in `self`'s chain (for TSYNC).
    pub fn is_descendant_of(mut cur: Option<&Arc<SeccompFilter>>, ancestor: Option<&Arc<SeccompFilter>>) -> bool {
        let Some(anc) = ancestor else { return true; };
        while let Some(node) = cur {
            if Arc::ptr_eq(node, anc) {
                return true;
            }
            cur = node.prev.as_ref();
        }
        false
    }
}

/// Validate a classic BPF seccomp program per Linux `seccomp_check_filter`.
pub fn validate_bpf(prog: &[BpfInsn]) -> KResult<()> {
    let n = prog.len();
    if n == 0 || n > BPF_MAXINSNS {
        return Err(EINVAL);
    }
    for (i, insn) in prog.iter().enumerate() {
        let class = insn.code & 0x07;
        match class {
            BPF_LD => {
                let size = insn.code & 0x18;
                let mode = insn.code & 0xe0;
                if size != BPF_W {
                    return Err(EINVAL);
                }
                match mode {
                    BPF_ABS => {
                        // struct seccomp_data is 64 bytes; accesses must be 4-byte aligned and in-bounds
                        if (insn.k & 3) != 0 || insn.k >= 64 {
                            return Err(EINVAL);
                        }
                    }
                    BPF_IMM | BPF_LEN => {}
                    BPF_MEM => {
                        if (insn.k as usize) >= BPF_MEMWORDS {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_LDX => {
                let size = insn.code & 0x18;
                let mode = insn.code & 0xe0;
                if size != BPF_W {
                    return Err(EINVAL);
                }
                match mode {
                    BPF_IMM | BPF_LEN => {}
                    BPF_MEM => {
                        if (insn.k as usize) >= BPF_MEMWORDS {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_ST | BPF_STX => {
                if insn.code != class || (insn.k as usize) >= BPF_MEMWORDS {
                    return Err(EINVAL);
                }
            }
            BPF_ALU => {
                let op = insn.code & 0xf0;
                let src = insn.code & 0x08;
                match op {
                    BPF_ADD | BPF_SUB | BPF_MUL | BPF_OR | BPF_AND | BPF_LSH | BPF_RSH | BPF_XOR => {}
                    BPF_DIV | BPF_MOD => {
                        if src == BPF_K && insn.k == 0 {
                            return Err(EINVAL);
                        }
                    }
                    BPF_NEG => {
                        if src != 0 {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_JMP => {
                let op = insn.code & 0xf0;
                match op {
                    BPF_JA => {
                        let target = (i + 1).checked_add(insn.k as usize).ok_or(EINVAL)?;
                        if target >= n {
                            return Err(EINVAL);
                        }
                    }
                    BPF_JEQ | BPF_JGT | BPF_JGE | BPF_JSET => {
                        let t = i + 1 + insn.jt as usize;
                        let f = i + 1 + insn.jf as usize;
                        if t >= n || f >= n {
                            return Err(EINVAL);
                        }
                    }
                    _ => return Err(EINVAL),
                }
            }
            BPF_RET => {
                let src = insn.code & 0x18;
                if src != BPF_K && src != BPF_A {
                    return Err(EINVAL);
                }
            }
            BPF_MISC => {
                let op = insn.code & 0xf8;
                if op != BPF_TAX && op != BPF_TXA {
                    return Err(EINVAL);
                }
            }
            _ => return Err(EINVAL),
        }
    }
    // Last instruction must be a BPF_RET so control can never fall off the end.
    if (prog[n - 1].code & 0x07) != BPF_RET {
        return Err(EINVAL);
    }
    Ok(())
}

/// Evaluate a verified classic BPF program against `seccomp_data` (16 x u32 words).
#[inline]
pub fn eval_bpf(prog: &[BpfInsn], data: &[u32; 16]) -> u32 {
    let mut a: u32 = 0;
    let mut x: u32 = 0;
    let mut mem = [0u32; BPF_MEMWORDS];
    let mut pc: usize = 0;
    while pc < prog.len() {
        let insn = prog[pc];
        pc += 1;
        match insn.code {
            // Fast common opcodes Chromium emits first
            0x20 => a = data[(insn.k >> 2) as usize],                       // BPF_LD|BPF_W|BPF_ABS
            0x06 => return insn.k,                                          // BPF_RET|BPF_K
            0x16 => return a,                                               // BPF_RET|BPF_A
            0x05 => pc += insn.k as usize,                                  // BPF_JMP|BPF_JA
            0x15 => pc += if a == insn.k { insn.jt } else { insn.jf } as usize, // BPF_JMP|BPF_JEQ|BPF_K
            0x25 => pc += if a > insn.k { insn.jt } else { insn.jf } as usize,  // BPF_JMP|BPF_JGT|BPF_K
            0x35 => pc += if a >= insn.k { insn.jt } else { insn.jf } as usize, // BPF_JMP|BPF_JGE|BPF_K
            0x45 => pc += if (a & insn.k) != 0 { insn.jt } else { insn.jf } as usize, // BPF_JMP|BPF_JSET|BPF_K
            0x54 => a &= insn.k,                                            // BPF_ALU|BPF_AND|BPF_K
            // General classic BPF opcodes
            code => match code & 0x07 {
                BPF_LD => match code & 0xe0 {
                    BPF_IMM => a = insn.k,
                    BPF_MEM => a = mem[insn.k as usize],
                    BPF_LEN => a = 64,
                    _ => {}
                },
                BPF_LDX => match code & 0xe0 {
                    BPF_IMM => x = insn.k,
                    BPF_MEM => x = mem[insn.k as usize],
                    BPF_LEN => x = 64,
                    _ => {}
                },
                BPF_ST => mem[insn.k as usize] = a,
                BPF_STX => mem[insn.k as usize] = x,
                BPF_ALU => {
                    let rhs = if (code & 0x08) == BPF_X { x } else { insn.k };
                    match code & 0xf0 {
                        BPF_ADD => a = a.wrapping_add(rhs),
                        BPF_SUB => a = a.wrapping_sub(rhs),
                        BPF_MUL => a = a.wrapping_mul(rhs),
                        BPF_DIV => {
                            if rhs == 0 { return SECCOMP_RET_KILL_THREAD; }
                            a /= rhs;
                        }
                        BPF_MOD => {
                            if rhs == 0 { return SECCOMP_RET_KILL_THREAD; }
                            a %= rhs;
                        }
                        BPF_OR => a |= rhs,
                        BPF_AND => a &= rhs,
                        BPF_LSH => a = a.wrapping_shl(rhs),
                        BPF_RSH => a = a.wrapping_shr(rhs),
                        BPF_NEG => a = a.wrapping_neg(),
                        BPF_XOR => a ^= rhs,
                        _ => {}
                    }
                }
                BPF_JMP => {
                    let rhs = if (code & 0x08) == BPF_X { x } else { insn.k };
                    let cond = match code & 0xf0 {
                        BPF_JEQ => a == rhs,
                        BPF_JGT => a > rhs,
                        BPF_JGE => a >= rhs,
                        BPF_JSET => (a & rhs) != 0,
                        _ => false,
                    };
                    pc += if cond { insn.jt } else { insn.jf } as usize;
                }
                BPF_MISC => match code & 0xf8 {
                    BPF_TAX => x = a,
                    BPF_TXA => a = x,
                    _ => {}
                },
                _ => return SECCOMP_RET_KILL_THREAD,
            },
        }
    }
    SECCOMP_RET_KILL_THREAD
}

/// Severity ordering for stacked seccomp filters (smaller wins).
/// `SECCOMP_RET_KILL_PROCESS` (0x80000000) is strictly most severe (casts to i32::MIN).
#[inline]
fn action_rank(ret: u32) -> i32 {
    (ret & SECCOMP_RET_ACTION_FULL) as i32
}

/// Evaluate seccomp for the current syscall. Returns `true` to proceed with
/// normal syscall dispatch, or `false` if seccomp intercepted/handled it.
#[cold]
#[inline(never)]
pub fn check_syscall(f: &mut TrapFrame) -> bool {
    let cur = current();
    let mode = cur.seccomp_mode.load(Ordering::Acquire);
    let nr = f.err;
    if mode == SECCOMP_MODE_STRICT {
        // Linux strict mode allows ONLY read(0), write(1), exit(60), rt_sigreturn(15).
        if matches!(nr, 0 | 1 | 15 | 60) {
            return true;
        }
        process::exit_group(signal::SIGKILL as i32);
    }
    if mode != SECCOMP_MODE_FILTER {
        return true;
    }

    let head = cur.seccomp.lock().clone();
    let Some(head) = head else {
        return true;
    };

    // Build 64-byte struct seccomp_data as 16 little-endian u32 words
    let args = [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9];
    let data: [u32; 16] = [
        nr as u32,
        AUDIT_ARCH_X86_64,
        f.rip as u32,
        (f.rip >> 32) as u32,
        args[0] as u32,
        (args[0] >> 32) as u32,
        args[1] as u32,
        (args[1] >> 32) as u32,
        args[2] as u32,
        (args[2] >> 32) as u32,
        args[3] as u32,
        (args[3] >> 32) as u32,
        args[4] as u32,
        (args[4] >> 32) as u32,
        args[5] as u32,
        (args[5] >> 32) as u32,
    ];

    // Evaluate newest-to-oldest; lowest action rank wins, tie keeps newest filter's data.
    let mut best = SECCOMP_RET_ALLOW;
    let mut best_rank = action_rank(best);
    let mut node = Some(&head);
    while let Some(flt) = node {
        let r = eval_bpf(&flt.prog, &data);
        let rk = action_rank(r);
        if rk < best_rank {
            best = r;
            best_rank = rk;
        }
        node = flt.prev.as_ref();
    }

    match best & SECCOMP_RET_ACTION_FULL {
        SECCOMP_RET_ALLOW | SECCOMP_RET_LOG => true,
        SECCOMP_RET_ERRNO => {
            let e = (best & 0x0fff) as i64;
            f.rax = if e == 0 { 0 } else { (-e) as u64 };
            false
        }
        SECCOMP_RET_TRAP => {
            // Rollback syscall: leave f.rax = orig syscall nr (Chromium Trap::SigSys asserts this!)
            f.rax = nr;
            let info = signal::SigInfo {
                signo: signal::SIGSYS as i32,
                errno: (best & SECCOMP_RET_DATA) as i32,
                code: SYS_SECCOMP,
                addr: f.rip,
                syscall: nr as i32,
                arch: AUDIT_ARCH_X86_64,
                ..Default::default()
            };
            let cur_arc = current_arc();
            signal::force_seccomp_sigsys(&cur_arc, info);
            // Deliver SIGSYS immediately before returning to user space!
            crate::task::exit_to_user_fast(f, true, false);
            false
        }
        SECCOMP_RET_KILL_PROCESS => {
            process::exit_group(signal::SIGSYS as i32 | 0x80);
        }
        SECCOMP_RET_KILL_THREAD => {
            process::exit_thread(signal::SIGSYS as i32 | 0x80);
        }
        _ => {
            // Unknown return action kills thread per Linux ABI.
            process::exit_thread(signal::SIGSYS as i32 | 0x80);
        }
    }
}

/// Attach a BPF filter from user `struct sock_fprog` pointer.
/// Note: reads `sock_fprog` BEFORE checking `no_new_privs` so Chromium's
/// `seccomp(SET_MODE_FILTER, flags, NULL)` probe returns `EFAULT` as on Linux!
pub fn attach_filter(fprog_ptr: u64, flags: u32) -> KResult<i64> {
    let supported = SECCOMP_FILTER_FLAG_TSYNC
        | SECCOMP_FILTER_FLAG_LOG
        | SECCOMP_FILTER_FLAG_SPEC_ALLOW
        | SECCOMP_FILTER_FLAG_TSYNC_ESRCH;
    if flags & !supported != 0 {
        return Err(EINVAL);
    }
    if (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH) != 0 && (flags & SECCOMP_FILTER_FLAG_TSYNC) == 0 {
        return Err(EINVAL);
    }
    if fprog_ptr == 0 {
        return Err(EFAULT);
    }
    let fprog: SockFprog = uaccess::read(fprog_ptr)?;
    let cur = current();
    let has_nnp = cur.no_new_privs.load(Ordering::Acquire);
    if !has_nnp {
        let user_ns = cur.proc.user_ns();
        let keuid = cur.proc.keuid();
        let cap_eff = cur.proc.cap_eff();
        if !ns_capable(&user_ns, keuid, cap_eff, &user_ns, CAP_SYS_ADMIN) {
            return Err(EACCES);
        }
    }
    let count = fprog.len as usize;
    if count == 0 || count > BPF_MAXINSNS {
        return Err(EINVAL);
    }
    let mut raw = Vec::with_capacity(count);
    let byte_len = count * core::mem::size_of::<BpfInsn>();
    let mut bytes = alloc::vec![0u8; byte_len];
    uaccess::copy_from_user(&mut bytes, fprog.filter)?;
    for chunk in bytes.chunks_exact(8) {
        raw.push(BpfInsn {
            code: u16::from_ne_bytes([chunk[0], chunk[1]]),
            jt: chunk[2],
            jf: chunk[3],
            k: u32::from_ne_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
        });
    }
    validate_bpf(&raw)?;

    let cur_mode = cur.seccomp_mode.load(Ordering::Acquire);
    if cur_mode == SECCOMP_MODE_STRICT {
        return Err(EINVAL);
    }

    let prev = cur.seccomp.lock().clone();
    let new_flt = Arc::new(SeccompFilter {
        prog: raw.into_boxed_slice(),
        prev: prev.clone(),
    });

    if (flags & SECCOMP_FILTER_FLAG_TSYNC) != 0 {
        let threads = cur.proc.inner.lock().threads.clone();
        // Verify every sibling thread can be synced: must be mode 0 or descendant of our previous chain.
        for t in &threads {
            if t.tid == cur.tid {
                continue;
            }
            let tmode = t.seccomp_mode.load(Ordering::Acquire);
            if tmode == SECCOMP_MODE_STRICT {
                return if (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH) != 0 {
                    Err(ESRCH)
                } else {
                    Ok(t.vtid as i64)
                };
            }
            let tflt = t.seccomp.lock().clone();
            if !SeccompFilter::is_descendant_of(prev.as_ref(), tflt.as_ref()) {
                return if (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH) != 0 {
                    Err(ESRCH)
                } else {
                    Ok(t.vtid as i64)
                };
            }
        }
        // Install on all sibling threads + self.
        for t in &threads {
            if has_nnp {
                t.no_new_privs.store(true, Ordering::Release);
            }
            *t.seccomp.lock() = Some(new_flt.clone());
            t.seccomp_mode.store(SECCOMP_MODE_FILTER, Ordering::Release);
        }
    } else {
        *cur.seccomp.lock() = Some(new_flt);
        cur.seccomp_mode.store(SECCOMP_MODE_FILTER, Ordering::Release);
    }
    Ok(0)
}

pub fn set_mode_strict() -> KResult<i64> {
    let cur = current();
    let mode = cur.seccomp_mode.load(Ordering::Acquire);
    if mode != SECCOMP_MODE_DISABLED {
        return Err(EINVAL);
    }
    cur.seccomp_mode.store(SECCOMP_MODE_STRICT, Ordering::Release);
    Ok(0)
}

pub fn sys_seccomp(op: u32, flags: u32, args: u64) -> KResult<i64> {
    match op {
        SECCOMP_SET_MODE_STRICT => {
            if flags != 0 || args != 0 {
                return Err(EINVAL);
            }
            set_mode_strict()
        }
        SECCOMP_SET_MODE_FILTER => attach_filter(args, flags),
        SECCOMP_GET_ACTION_AVAIL => {
            if flags != 0 {
                return Err(EINVAL);
            }
            let action: u32 = uaccess::read(args)?;
            match action {
                SECCOMP_RET_KILL_PROCESS
                | SECCOMP_RET_KILL_THREAD
                | SECCOMP_RET_TRAP
                | SECCOMP_RET_ERRNO
                | SECCOMP_RET_LOG
                | SECCOMP_RET_ALLOW => Ok(0),
                _ => Err(EOPNOTSUPP),
            }
        }
        SECCOMP_GET_NOTIF_SIZES => Err(EOPNOTSUPP),
        _ => Err(EINVAL),
    }
}
