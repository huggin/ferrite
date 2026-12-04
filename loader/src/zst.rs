//! zstd initramfs support: ferrite's cpio unpacker (kernel/src/fs/cpio.rs)
//! only takes an uncompressed newc archive, and a toolchain rootfs of 2+ GB
//! does not fit the ESP uncompressed. So the loader decompresses
//! `initramfs.cpio.zst` before ExitBootServices and hands the kernel the
//! plain cpio, exactly as if it had been read from `initramfs.cpio`.
//!
//! Output goes straight into pages from AllocatePages. If every frame header
//! carries its content size (zstd writes it when compressing a file, not when
//! compressing a pipe) the buffer is allocated once at the right size;
//! otherwise it starts at 4x the compressed size and doubles, copying, when
//! full. Multiple concatenated frames (pzstd, `cat a.zst b.zst`) and
//! skippable frames are handled; each frame's checksum is verified when
//! present.

use crate::{PAGE, alloc_pages_prefer_low, free_pages};
use alloc::format;
use alloc::string::String;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use ruzstd::io::Read;

/// Physically contiguous output buffer in firmware pages.
struct PageBuf {
    pa: u64,
    cap: usize,
}

impl PageBuf {
    fn new(cap: usize) -> Result<Self, String> {
        let cap = cap.max(PAGE as usize).next_multiple_of(PAGE as usize);
        Ok(PageBuf { pa: alloc_pages_prefer_low(cap / PAGE as usize, "initramfs")?, cap })
    }
    fn slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.pa as *mut u8, self.cap) }
    }
    /// Double the capacity, keeping the first `len` bytes.
    fn grow(&mut self, len: usize) -> Result<(), String> {
        let mut n = PageBuf::new(self.cap * 2)?;
        unsafe { core::ptr::copy_nonoverlapping(self.pa as *const u8, n.slice().as_mut_ptr(), len) };
        free_pages(self.pa, self.cap / PAGE as usize);
        *self = n;
        Ok(())
    }
}

/// Sum of the frames' declared content sizes, or None if any frame does not
/// declare one. Walks frame and block headers only (no decoding).
fn declared_size(mut d: &[u8]) -> Option<u64> {
    let mut total = 0u64;
    while !d.is_empty() {
        if d.len() < 8 { return None }
        let magic = u32::from_le_bytes(d[..4].try_into().unwrap());
        if magic & 0xffff_fff0 == 0x184d_2a50 {
            // skippable frame: magic, u32 length, payload
            let len = u32::from_le_bytes(d[4..8].try_into().unwrap()) as usize;
            d = d.get(8 + len..)?;
            continue;
        }
        if magic != 0xfd2f_b528 { return None }
        let fhd = d[4];
        let fcs_flag = fhd >> 6;
        let single = fhd & 0x20 != 0;
        let checksum = fhd & 0x04 != 0;
        let did_len = [0usize, 1, 2, 4][(fhd & 3) as usize];
        let fcs_len = match (fcs_flag, single) { (0, false) => return None, (0, true) => 1, (1, _) => 2, (2, _) => 4, _ => 8 };
        let mut o = 5 + usize::from(!single) + did_len;
        let f = d.get(o..o + fcs_len)?;
        let mut fcs = 0u64;
        for (i, b) in f.iter().enumerate() { fcs |= (*b as u64) << (8 * i) }
        if fcs_len == 2 { fcs += 256 }
        total += fcs;
        o += fcs_len;
        // blocks: 3-byte header (last:1, type:2, size:21); RLE blocks carry one byte
        loop {
            let h = d.get(o..o + 3)?;
            let h = h[0] as u32 | (h[1] as u32) << 8 | (h[2] as u32) << 16;
            let body = match (h >> 1) & 3 { 1 => 1, 3 => return None, _ => (h >> 3) as usize };
            o += 3 + body;
            if h & 1 != 0 { break }
        }
        if checksum { o += 4 }
        d = d.get(o..)?;
    }
    Some(total)
}

/// Decompress `src` into fresh pages; returns (physical address, length).
pub fn decompress(src: &[u8]) -> Result<(u64, u64), String> {
    let declared = declared_size(src);
    let initial = match declared {
        Some(n) => n as usize,
        None => src.len().saturating_mul(4),
    };
    let mut out = PageBuf::new(initial)?;
    let mut len = 0usize;
    let mut fd = FrameDecoder::new();
    let mut s: &[u8] = src;
    let mut frames = 0;
    while !s.is_empty() {
        match fd.reset(&mut s) {
            Ok(()) => {}
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                s = s.get(length as usize..).ok_or("truncated skippable frame")?;
                continue;
            }
            Err(e) => return Err(format!("zstd frame {frames} header: {e:?}")),
        }
        loop {
            fd.decode_blocks(&mut s, BlockDecodingStrategy::UptoBytes(8 << 20))
                .map_err(|e| format!("zstd frame {frames}: {e:?}"))?;
            // drain everything the decoder can hand out
            loop {
                if len == out.cap { out.grow(len)? }
                let n = fd.read(&mut out.slice()[len..]).map_err(|e| format!("zstd drain: {e:?}"))?;
                if n == 0 { break }
                len += n;
            }
            if fd.is_finished() && fd.can_collect() == 0 { break }
        }
        if let (Some(want), Some(got)) = (fd.get_checksum_from_data(), fd.get_calculated_checksum()) {
            if want != got { return Err(format!("zstd frame {frames}: checksum mismatch (corrupt file?)")) }
        }
        frames += 1;
    }
    if let Some(n) = declared {
        if n as usize != len { return Err(format!("zstd: frames declare {n} bytes but decode to {len}")) }
    }
    Ok((out.pa, len as u64))
}
