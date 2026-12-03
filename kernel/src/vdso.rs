//! vDSO (time calls without entering the kernel). Not built yet: AT_SYSINFO_EHDR = 0
//! makes libc fall back to real syscalls.
use crate::errno::KResult;
use crate::mm::vm::Mm;
pub fn map(_mm: &Mm) -> KResult<u64> { Ok(0) }
