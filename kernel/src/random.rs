//! Kernel CSPRNG: ChaCha20 keyed from RDSEED/RDRAND at boot, fast-key-erasure.
use crate::sync::SpinLock;

struct Rng { key: [u32; 8], ctr: u64 }
static RNG: SpinLock<Rng> = SpinLock::new(Rng { key: [0; 8], ctr: 0 });

fn rdrand() -> u64 {
    let mut v: u64 = 0;
    for _ in 0..32 {
        let ok: u8;
        unsafe { core::arch::asm!("rdrand {}; setc {}", out(reg) v, out(reg_byte) ok) };
        if ok != 0 { return v }
    }
    v ^ crate::arch::cpu::rdtsc()
}

pub fn init() {
    let mut r = RNG.lock();
    for i in 0..4 { let v = rdrand(); r.key[2 * i] = v as u32; r.key[2 * i + 1] = (v >> 32) as u32; }
}

#[inline(always)]
fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]); s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]); s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]); s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]); s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn block(key: &[u32; 8], ctr: u64) -> [u32; 16] {
    let mut s = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574, key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7], ctr as u32, (ctr >> 32) as u32, 0, 0];
    let init = s;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12); qr(&mut s, 1, 5, 9, 13); qr(&mut s, 2, 6, 10, 14); qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15); qr(&mut s, 1, 6, 11, 12); qr(&mut s, 2, 7, 8, 13); qr(&mut s, 3, 4, 9, 14);
    }
    for i in 0..16 { s[i] = s[i].wrapping_add(init[i]); }
    s
}

pub fn fill(out: &mut [u8]) {
    let mut r = RNG.lock();
    let mut off = 0;
    while off < out.len() {
        let b = block(&r.key, r.ctr);
        r.ctr += 1;
        let bytes: [u8; 64] = unsafe { core::mem::transmute(b) };
        let n = (out.len() - off).min(64);
        out[off..off + n].copy_from_slice(&bytes[..n]);
        off += n;
    }
    // fast key erasure
    let k = block(&r.key, r.ctr);
    r.ctr += 1;
    r.key.copy_from_slice(&k[..8]);
}
