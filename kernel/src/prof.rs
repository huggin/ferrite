//! Cycle counters for named code spans, for finding where time goes.
//! Compiled in only with `--features prof` (otherwise every call is empty),
//! and printed to the console at reboot or poweroff.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const ON: bool = cfg!(feature = "prof");

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum P {
    Send, Recv, Blocked, Poll, IfacePoll, PollWake, Softirq, SchedPre, SchedPost, Wake,
    UdpRecvCopy, TcpRecvCopy, TcpSendCopy, RecvFlush, SendFlush, Mask, Preempt, Respin, LoopTx, LoopRx, PollDelay, NicTx, NicRx,
}
const NAMES: [&str; 23] = [
    "inet send", "inet recv", "  blocked in recv/send", "poll", "  iface.poll", "  wake sockets", "softirq poll",
    "schedule before switch", "schedule after switch", "sched::wake", "udp recv copy", "tcp recv copy", "tcp send copy",
    "flush after recv", "flush after send", "socket poll mask", "preempt on return to user", "woken, condition still false", "loop frame build (tx)", "loop frame process (rx)", "poll_delay", "nic frames sent (bytes in ns column)", "nic frames received (bytes)",
];
static CYC: [AtomicU64; 23] = [const { AtomicU64::new(0) }; 23];
static CNT: [AtomicU64; 23] = [const { AtomicU64::new(0) }; 23];
/// TSC when the outgoing task entered switch_stack.
pub static SWITCH_AT: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn tsc() -> u64 { if ON { crate::arch::cpu::rdtsc() } else { 0 } }

#[inline(always)]
pub fn add(p: P, cyc: u64) {
    if ON {
        CYC[p as usize].fetch_add(cyc, Relaxed);
        CNT[p as usize].fetch_add(1, Relaxed);
    }
}

pub struct Span(P, u64);
#[inline(always)]
pub fn span(p: P) -> Span { Span(p, tsc()) }
impl Drop for Span {
    #[inline(always)]
    fn drop(&mut self) { if ON { add(self.0, tsc() - self.1) } }
}

pub fn dump() {
    if !ON { return }
    let khz = crate::time::tsc_khz().max(1);
    crate::println!("prof: span, calls, total ms, ns per call");
    for i in 0..NAMES.len() {
        let (c, n) = (CYC[i].load(Relaxed), CNT[i].load(Relaxed));
        if n == 0 { continue }
        crate::println!("prof: {:28} {:>10} {:>9} {:>8}", NAMES[i], n, c / khz, c * 1_000_000 / khz / n);
    }
}
