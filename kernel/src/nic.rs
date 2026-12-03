//! Network cards as the IP stack sees them: Ethernet frames in and out, with
//! the card's checksum and segmentation offloads described by two flags.
use alloc::vec::Vec;
use crate::sync::SpinLock;

pub trait Nic: Sync + Send {
    fn name(&self) -> &'static str;
    fn mac(&self) -> [u8; 6];
    /// TCP/UDP checksums are left for the card on transmit and trusted on receive.
    fn csum(&self) -> bool;
    /// Largest frame `send` takes when given a TCP segment size (TSO), if supported.
    fn tso_frame(&self) -> Option<usize>;
    /// Hand the next received frame to `f`; false when none is waiting.
    fn recv(&self, f: &mut dyn FnMut(&[u8])) -> bool;
    /// Build a `len`-byte frame in place with `f` and queue it; `gso` is the
    /// TCP segment size for a frame larger than the MTU. False when the ring is full.
    fn send(&self, len: usize, gso: Option<u16>, f: &mut dyn FnMut(&mut [u8])) -> bool;
    fn has_rx(&self) -> bool;
    fn can_send(&self) -> bool;
}

static NICS: SpinLock<Vec<&'static dyn Nic>> = SpinLock::new(Vec::new());

pub fn register(n: &'static dyn Nic) { NICS.lock().push(n) }
pub fn first() -> Option<&'static dyn Nic> { NICS.lock().first().copied() }

/// Probe every driver.
pub fn probe(cmdline: &str) {
    crate::virtio_net::probe();
    crate::igc::probe(cmdline);
}

/// Where a frame's TCP/UDP header and checksum sit, for offload descriptors.
pub struct L4 {
    pub l3: usize,       // IP header offset (14)
    pub l4: usize,       // TCP/UDP header offset
    pub proto: u8,       // 6 or 17
    pub csum_off: usize, // checksum field offset within the L4 header
    pub l4_len: usize,   // L4 header + payload bytes, from the IP total length
    pub hdr_len: usize,  // Ethernet + IP + L4 header bytes (TCP: incl. options)
}

/// Parse an IPv4 TCP/UDP frame; None for anything else.
pub fn l4(frame: &[u8]) -> Option<L4> {
    if frame.len() < 34 || frame[12] != 0x08 || frame[13] != 0x00 { return None }
    let ihl = ((frame[14] & 0xf) as usize) * 4;
    let proto = frame[23];
    let l4 = 14 + ihl;
    let tot = u16::from_be_bytes([frame[16], frame[17]]) as usize;
    let (csum_off, l4h) = match proto {
        6 => { if frame.len() < l4 + 20 { return None } (16, ((frame[l4 + 12] >> 4) as usize) * 4) }
        17 => { if frame.len() < l4 + 8 { return None } (6, 8) }
        _ => return None,
    };
    Some(L4 { l3: 14, l4, proto, csum_off, l4_len: tot.saturating_sub(ihl), hdr_len: l4 + l4h })
}

/// Ones'-complement sum of big-endian 16-bit words.
pub fn sum16(b: &[u8], mut acc: u32) -> u32 {
    let mut i = 0;
    while i + 1 < b.len() { acc += u16::from_be_bytes([b[i], b[i + 1]]) as u32; i += 2; }
    if i < b.len() { acc += (b[i] as u32) << 8; }
    acc
}
pub fn fold(mut s: u32) -> u16 { while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); } s as u16 }

/// The (uncomplemented) IPv4 pseudo-header sum: addresses, protocol and `len`.
pub fn pseudo(frame: &[u8], proto: u8, len: usize) -> u16 {
    fold(sum16(&frame[26..34], 0) + proto as u32 + len as u32)
}
