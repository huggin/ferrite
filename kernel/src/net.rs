//! Sockets: AF_UNIX first (not yet implemented).
use crate::errno::*;
pub fn dispatch(_nr: u64, a: [u64; 6]) -> KResult<i64> {
    let _ = a;
    Err(EAFNOSUPPORT)
}
