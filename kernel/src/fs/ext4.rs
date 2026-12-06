//! Minimal modern extent-only `ext4` filesystem driver (read-write + `mmap`/`execve`).
//!
//! Designed without legacy `buffer_head` layers, `ext2` indirect-block writes, or
//! JBD2 journal complexity:
//! - Superblock (`offset 1024`, magic `0xEF53`), 32/64-byte Block Group Descriptors.
//! - 64-bit Extent Tree binary-search traversal (`eh_magic == 0xF30A`, depth 0..5),
//!   contiguous block allocation, extent merging, and clean promotion from depth 0
//!   (inline `i_block`, up to 4 extents) to depth 1 (external leaf blocks + splits).
//! - Full read-write `write_at`, `truncate`, `create` (regular files & directories),
//!   `unlink`/`rmdir`, `symlink`, and inode metadata updates on clean unchecksummed
//!   ext4 (`mkfs.ext4 -O ^has_journal,^metadata_csum`). Filesystems with
//!   `METADATA_CSUM` or dirty `INCOMPAT_RECOVER` mount read-only (`EROFS` on writes)
//!   so existing checksummed/journaled disks remain safe for read + direct ELF exec.
//! - Bounded per-mount block cache + coherent `get_page()` page cache for `mmap`/`execve`.
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::blk::BlockDevice;
use crate::errno::*;
use crate::fs::{
    self, jbd2, DirEntry, File, Inode, IoBuf, IoSrc, Stat, DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK,
    DT_REG, DT_SOCK, DT_UNKNOWN, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};
use crate::mm::{frame, p2v};
use crate::sync::{SleepMutex, SpinLock};

const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const EXT4_INDEX_FL: u32 = 0x0000_1000;
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_EH_MAGIC: u16 = 0xF30A;

const EXT4_COMPAT_HAS_JOURNAL: u32 = 0x0004;
const EXT4_INCOMPAT_RECOVER: u32 = 0x0004;
const EXT4_INCOMPAT_64BIT: u32 = 0x0080;

const EXT4_RO_COMPAT_EXTRA_ISIZE: u32 = 0x0040;
const EXT4_RO_COMPAT_METADATA_CSUM: u32 = 0x0400;

const EXT4_BG_INODE_UNINIT: u16 = 0x0001;
const EXT4_BG_BLOCK_UNINIT: u16 = 0x0002;

const EXT4_FT_REG_FILE: u8 = 1;
const EXT4_FT_DIR: u8 = 2;
const EXT4_FT_CHRDEV: u8 = 3;
const EXT4_FT_BLKDEV: u8 = 4;
const EXT4_FT_FIFO: u8 = 5;
const EXT4_FT_SOCK: u8 = 6;
const EXT4_FT_SYMLINK: u8 = 7;

fn mode_to_ft(mode: u32) -> u8 {
    match mode & S_IFMT {
        S_IFREG => EXT4_FT_REG_FILE,
        S_IFDIR => EXT4_FT_DIR,
        S_IFLNK => EXT4_FT_SYMLINK,
        crate::fs::S_IFCHR => EXT4_FT_CHRDEV,
        crate::fs::S_IFBLK => EXT4_FT_BLKDEV,
        crate::fs::S_IFIFO => EXT4_FT_FIFO,
        crate::fs::S_IFSOCK => EXT4_FT_SOCK,
        _ => 0,
    }
}

const COMPOUND_TX_MAX_BLKS: usize = 128; // auto-commit compound JBD2 tx at 128 dirty metadata blocks (512 KiB)
const COMPOUND_TX_MAX_NS: u64 = 1_000_000_000; // max 1 s dirty metadata age before auto-commit
const DIRTY_DATA_MAX_BLKS: usize = 2048; // flush deferred data=ordered writes at 8 MiB
const READAHEAD_PAGES: u32 = 64; // 256 KiB contiguous demand-paging readahead (= NVMe max_io)
const DENTRY_CACHE_MAX: usize = 4096; // max cached dentries (positive + negative) per directory
const EXT4_MAX_INIT_EXTENT: u32 = 32768;

/// Zero-heap-allocation, refcounted physical-page block buffer (`len <= 4096`).
/// Backed directly by a single order-0 frame with intrusive atomic refcount (`frame::get`/`put`),
/// hitting the lock-free per-CPU PCP cache and halving block cache RAM vs `Arc<[u8]>`.
struct BlockBuf {
    pfn: usize,
    len: u16,
}

impl BlockBuf {
    #[inline]
    fn from_slice(data: &[u8]) -> KResult<Self> {
        debug_assert!(data.len() <= 4096);
        let pfn = frame::alloc_page().ok_or(ENOMEM)?;
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), p2v((pfn as u64) << 12) as *mut u8, data.len());
        }
        Ok(Self { pfn, len: data.len() as u16 })
    }
    #[inline]
    fn new_uninit(len: usize) -> KResult<Self> {
        debug_assert!(len <= 4096);
        let pfn = frame::alloc_page().ok_or(ENOMEM)?;
        Ok(Self { pfn, len: len as u16 })
    }
    #[inline]
    fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(p2v((self.pfn as u64) << 12) as *const u8, self.len as usize) }
    }
    #[inline]
    fn as_mut_slice_unique(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(p2v((self.pfn as u64) << 12) as *mut u8, self.len as usize) }
    }
}

impl core::ops::Deref for BlockBuf {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] { self.as_slice() }
}

impl Clone for BlockBuf {
    #[inline]
    fn clone(&self) -> Self {
        frame::get(self.pfn);
        Self { pfn: self.pfn, len: self.len }
    }
}

impl Drop for BlockBuf {
    #[inline]
    fn drop(&mut self) {
        frame::put(self.pfn);
    }
}

/// Uninitialized contiguous physical-page staging buffer (up to 256 KiB) for
/// NVMe/user I/O where every byte is overwritten before reading (skips `rep stosb`).
struct RawChunk {
    pfn: usize,
    order: usize,
    len: usize,
}

impl RawChunk {
    fn new(len: usize) -> KResult<Self> {
        let pages = len.div_ceil(4096).max(1);
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let pfn = frame::alloc_pages(order).ok_or(ENOMEM)?;
        Ok(Self { pfn, order, len })
    }
    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(p2v((self.pfn as u64) << 12) as *mut u8, self.len) }
    }
}

impl Drop for RawChunk {
    fn drop(&mut self) {
        frame::free_pages(self.pfn, self.order);
    }
}

#[derive(Default)]
struct BlockCache {
    map: BTreeMap<u64, BlockBuf>,
    fifo: VecDeque<u64>,
}

#[inline]
fn u16_le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
#[inline]
fn u32_le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
#[inline]
fn put_u16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
#[inline]
fn put_u32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
#[inline]
fn dir_rec_len(name_len: usize) -> usize { (8 + name_len + 3) & !3 }
#[inline]
fn current_owner() -> (u32, u32) {
    if crate::arch::gdt::percpu().current != 0 {
        let c = crate::task::current().proc.creds();
        (c.euid, c.egid)
    } else {
        (0, 0)
    }
}
#[inline]
fn now_sec() -> i64 { (crate::time::realtime() / 1_000_000_000) as i64 }

#[derive(Clone, Copy)]
struct GroupDesc {
    block_bitmap: u64,
    inode_bitmap: u64,
    inode_table: u64,
    free_blocks: u32,
    free_inodes: u32,
    used_dirs: u32,
    flags: u16,
    itable_unused: u32,
}

#[derive(Clone, Copy)]
struct Extent {
    ee_block: u32,
    ee_len_raw: u16, // > 32768 means unwritten
    ee_start: u64,
}

impl Extent {
    #[inline]
    fn unwritten(self) -> bool { self.ee_len_raw > 32768 }
    #[inline]
    fn len(self) -> u32 {
        if self.unwritten() { (self.ee_len_raw - 32768) as u32 } else { self.ee_len_raw as u32 }
    }
}

#[derive(Clone, Copy)]
struct ExtentIdx {
    ei_block: u32,
    ei_leaf: u64,
}

fn init_empty_extent_root(i_block: &mut [u8; 60]) {
    i_block.fill(0);
    put_u16(i_block, 0, EXT4_EH_MAGIC);
    put_u16(i_block, 2, 0); // eh_entries
    put_u16(i_block, 4, 4); // eh_max
    put_u16(i_block, 6, 0); // eh_depth
    put_u32(i_block, 8, 0); // eh_generation
}

fn parse_leaf_extents(buf: &[u8]) -> KResult<Vec<Extent>> {
    if buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC || u16_le(buf, 6) != 0 {
        return Err(EIO);
    }
    let entries = u16_le(buf, 2) as usize;
    if 12 + entries * 12 > buf.len() { return Err(EIO); }
    let mut out = Vec::with_capacity(entries + 1);
    for i in 0..entries {
        let o = 12 + i * 12;
        let ee_block = u32_le(buf, o);
        let ee_len_raw = u16_le(buf, o + 4);
        let start_hi = u16_le(buf, o + 6) as u64;
        let start_lo = u32_le(buf, o + 8) as u64;
        out.push(Extent { ee_block, ee_len_raw, ee_start: (start_hi << 32) | start_lo });
    }
    Ok(out)
}

fn write_leaf_extents(buf: &mut [u8], exts: &[Extent], max_entries: u16) {
    buf.fill(0);
    put_u16(buf, 0, EXT4_EH_MAGIC);
    put_u16(buf, 2, exts.len() as u16);
    put_u16(buf, 4, max_entries);
    put_u16(buf, 6, 0);
    put_u32(buf, 8, 0);
    for (i, e) in exts.iter().enumerate() {
        let o = 12 + i * 12;
        put_u32(buf, o, e.ee_block);
        put_u16(buf, o + 4, e.ee_len_raw);
        put_u16(buf, o + 6, ((e.ee_start >> 32) & 0xffff) as u16);
        put_u32(buf, o + 8, (e.ee_start & 0xffff_ffff) as u32);
    }
}

fn parse_index_entries(buf: &[u8]) -> KResult<Vec<ExtentIdx>> {
    if buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC { return Err(EIO); }
    let entries = u16_le(buf, 2) as usize;
    if 12 + entries * 12 > buf.len() { return Err(EIO); }
    let mut out = Vec::with_capacity(entries + 1);
    for i in 0..entries {
        let o = 12 + i * 12;
        let ei_block = u32_le(buf, o);
        let leaf_lo = u32_le(buf, o + 4) as u64;
        let leaf_hi = u16_le(buf, o + 8) as u64;
        out.push(ExtentIdx { ei_block, ei_leaf: (leaf_hi << 32) | leaf_lo });
    }
    Ok(out)
}

fn write_index_entries(buf: &mut [u8], idxs: &[ExtentIdx], max_entries: u16, depth: u16) {
    buf.fill(0);
    put_u16(buf, 0, EXT4_EH_MAGIC);
    put_u16(buf, 2, idxs.len() as u16);
    put_u16(buf, 4, max_entries);
    put_u16(buf, 6, depth);
    put_u32(buf, 8, 0);
    for (i, e) in idxs.iter().enumerate() {
        let o = 12 + i * 12;
        put_u32(buf, o, e.ei_block);
        put_u32(buf, o + 4, (e.ei_leaf & 0xffff_ffff) as u32);
        put_u16(buf, o + 8, ((e.ei_leaf >> 32) & 0xffff) as u16);
        put_u16(buf, o + 10, 0);
    }
}

fn merge_or_insert_extent(exts: &mut Vec<Extent>, new_ext: Extent) {
    let ins = exts.partition_point(|e| e.ee_block < new_ext.ee_block);
    // Try merging with preceding extent
    if ins > 0 {
        let prev = exts[ins - 1];
        if !prev.unwritten()
            && prev.ee_block.saturating_add(prev.len()) == new_ext.ee_block
            && prev.ee_start.saturating_add(prev.len() as u64) == new_ext.ee_start
            && prev.len() + new_ext.len() <= EXT4_MAX_INIT_EXTENT
        {
            exts[ins - 1].ee_len_raw = (prev.len() + new_ext.len()) as u16;
            // Also check if this bridges cleanly into `exts[ins]`
            if ins < exts.len() {
                let merged = exts[ins - 1];
                let next = exts[ins];
                if !next.unwritten()
                    && merged.ee_block.saturating_add(merged.len()) == next.ee_block
                    && merged.ee_start.saturating_add(merged.len() as u64) == next.ee_start
                    && merged.len() + next.len() <= EXT4_MAX_INIT_EXTENT
                {
                    exts[ins - 1].ee_len_raw = (merged.len() + next.len()) as u16;
                    exts.remove(ins);
                }
            }
            return;
        }
    }
    // Try merging with following extent
    if ins < exts.len() {
        let next = exts[ins];
        if !next.unwritten()
            && new_ext.ee_block.saturating_add(new_ext.len()) == next.ee_block
            && new_ext.ee_start.saturating_add(new_ext.len() as u64) == next.ee_start
            && new_ext.len() + next.len() <= EXT4_MAX_INIT_EXTENT
        {
            exts[ins].ee_block = new_ext.ee_block;
            exts[ins].ee_start = new_ext.ee_start;
            exts[ins].ee_len_raw = (new_ext.len() + next.len()) as u16;
            return;
        }
    }
    exts.insert(ins, new_ext);
}

#[derive(Default)]
struct TxState {
    op_active: bool,
    op_dirty: BTreeMap<u64, Vec<u8>>,
    op_freed: Vec<u64>,
    pending_dirty: BTreeMap<u64, Vec<u8>>,
    pending_freed: BTreeSet<u64>,
    pending_since_ns: u64,
    dirty_data: BTreeMap<u64, BlockBuf>,
    committed_meta: BTreeMap<u64, BlockBuf>,
}

static MOUNTED_EXT4: SpinLock<Vec<Weak<Ext4Fs>>> = SpinLock::new(Vec::new());

/// Flush all mounted journaled ext4 filesystems (committing any open compound
/// JBD2 transaction). When `clear_recover` is true (clean unmount / shutdown /
/// reboot / kexec), also checkpoints the journal and clears `EXT4_INCOMPAT_RECOVER`
/// in the superblock so Linux `e2fsck` sees a cleanly unmounted volume.
/// Returns `true` if at least one writable ext4 filesystem was flushed.
pub fn sync_all(clear_recover: bool) -> bool {
    let live: Vec<Arc<Ext4Fs>> = {
        let mut m = MOUNTED_EXT4.lock();
        m.retain(|w| w.strong_count() > 0);
        m.iter().filter_map(|w| w.upgrade()).collect()
    };
    let mut flushed_any = false;
    for fs in live {
        if fs.read_only { continue; }
        let _mg = fs.meta_lock.lock();
        let target = fs.dirty_gen.load(Ordering::Acquire);
        let (committed, _flushed_data) = fs.flush_pending_locked(clear_recover).unwrap_or((false, false));
        if clear_recover {
            if let Some(j) = fs.journal.lock().as_mut() {
                if j.checkpoint().is_ok() {
                    fs.tx.lock().committed_meta.clear();
                }
            }
            if fs.recover_set.load(Ordering::Relaxed) {
                if fs.set_incompat_recover(false).is_ok() {
                    fs.recover_set.store(false, Ordering::Relaxed);
                }
            }
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        } else if !committed {
            // Data-only fsync/sync with no pending metadata: single NVMe flush suffices
            let _ = fs.dev.flush();
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        } else {
            // commit_tx() already issued durable NVMe flush barriers
            fs.synced_gen.fetch_max(target, Ordering::Release);
            flushed_any = true;
        }
    }
    flushed_any
}

struct Ext4Fs {
    dev: Arc<dyn BlockDevice>,
    dev_id: u64,
    block_size: usize,
    blocks_count: u64,
    inodes_count: u32,
    first_data_block: u32,
    first_ino: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    num_groups: u32,
    inode_size: usize,
    extra_isize: u16,
    desc_size: usize,
    is_64bit: bool,
    read_only: bool,
    journaled: bool,
    gdt_block: u64,
    next_alloc_group: AtomicU32,
    next_alloc_inode_group: AtomicU32,
    dirty_gen: AtomicU64,
    synced_gen: AtomicU64,
    recover_set: AtomicBool,
    meta_lock: SleepMutex<()>,
    journal: SleepMutex<Option<jbd2::Journal>>,
    tx: SpinLock<TxState>,
    cache: SpinLock<BlockCache>,
    cache_max_blocks: usize,
    inodes: SpinLock<BTreeMap<u32, Arc<Ext4Inode>>>,
}

impl Ext4Fs {
    #[inline]
    fn sectors_per_block(&self) -> u64 { (self.block_size / 512) as u64 }

    #[inline]
    fn next_dirty_gen(&self) -> u64 {
        self.dirty_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn read_bytes_raw(&self, byte_off: u64, dst: &mut [u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        if byte_off % bs == 0 && (dst.len() as u64) % bs == 0 {
            return self.dev.read_blocks(byte_off / bs, dst);
        }
        let mut done = 0usize;
        let mut sec_buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < dst.len() {
            let cur = byte_off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = dst.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(sec_buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            self.dev.read_blocks(lba, &mut sec_buf[..io_len])?;
            let copy = rem.min(io_len - in_sec);
            dst[done..done + copy].copy_from_slice(&sec_buf[in_sec..in_sec + copy]);
            done += copy;
        }
        Ok(())
    }

    fn write_bytes_raw(&self, byte_off: u64, src: &[u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
        if byte_off % bs == 0 && (src.len() as u64) % bs == 0 {
            return self.dev.write_blocks(byte_off / bs, src);
        }
        let mut done = 0usize;
        let mut sec_buf = vec![0u8; (64 * 1024).max(bs as usize)];
        while done < src.len() {
            let cur = byte_off + done as u64;
            let lba = cur / bs;
            let in_sec = (cur % bs) as usize;
            let rem = src.len() - done;
            let nsec = ((in_sec + rem + bs as usize - 1) / bs as usize).min(sec_buf.len() / bs as usize);
            let io_len = nsec * bs as usize;
            let copy = rem.min(io_len - in_sec);
            if in_sec != 0 || (in_sec + copy) != io_len {
                self.dev.read_blocks(lba, &mut sec_buf[..io_len])?;
            }
            sec_buf[in_sec..in_sec + copy].copy_from_slice(&src[done..done + copy]);
            self.dev.write_blocks(lba, &sec_buf[..io_len])?;
            done += copy;
        }
        Ok(())
    }

    fn cache_insert_locked(&self, c: &mut BlockCache, blk: u64, buf: BlockBuf) {
        if let Some(slot) = c.map.get_mut(&blk) {
            *slot = buf;
            return;
        }
        let mut spins = 0usize;
        while c.map.len() >= self.cache_max_blocks {
            let Some(k) = c.fifo.pop_front() else {
                // Fallback if fifo ever emptied out of sync
                if let Some(&v) = c.map.keys().next_back() { c.map.remove(&v); } else { break; }
                break;
            };
            if k < 256 && spins < 256 {
                // Keep low metadata blocks (superblock, GDT, group-0 bitmaps) resident
                if c.map.contains_key(&k) {
                    c.fifo.push_back(k);
                }
                spins += 1;
                continue;
            }
            if c.map.remove(&k).is_some() {
                break;
            }
        }
        c.map.insert(blk, buf);
        c.fifo.push_back(blk);
    }

    fn cache_insert(&self, blk: u64, buf: BlockBuf) {
        let mut c = self.cache.lock();
        self.cache_insert_locked(&mut c, blk, buf);
    }

    /// Overlay any buffered `dirty_data` blocks onto a freshly read disk buffer covering `[start_blk, start_blk + nblks)`.
    fn overlay_dirty_data(&self, start_blk: u64, nblks: usize, buf: &mut [u8]) {
        let bs = self.block_size;
        let tx = self.tx.lock();
        if tx.dirty_data.is_empty() { return; }
        let end_blk = start_blk + nblks as u64;
        for (&blk, dbuf) in tx.dirty_data.range(start_blk..end_blk) {
            let off = ((blk - start_blk) as usize) * bs;
            buf[off..off + bs].copy_from_slice(dbuf);
        }
    }

    fn read_block(&self, blk: u64) -> KResult<BlockBuf> {
        // Always serve uncommitted JBD2 metadata and buffered dirty data before cache or disk.
        {
            let tx = self.tx.lock();
            if tx.op_active {
                if let Some(b) = tx.op_dirty.get(&blk) {
                    return BlockBuf::from_slice(b);
                }
            }
            if let Some(b) = tx.pending_dirty.get(&blk) {
                return BlockBuf::from_slice(b);
            }
            if let Some(b) = tx.dirty_data.get(&blk) {
                return Ok(b.clone());
            }
        }
        if let Some(b) = self.cache.lock().map.get(&blk) {
            return Ok(b.clone());
        }
        // Check deferred uncheckpointed JBD2 metadata only on cache miss (zero cost on hit)
        if let Some(b) = self.tx.lock().committed_meta.get(&blk) {
            self.cache_insert(blk, b.clone());
            return Ok(b.clone());
        }
        let _ps = crate::prof::span(crate::prof::P::Ext4ReadMiss);
        let mut buf = BlockBuf::new_uninit(self.block_size)?;
        self.read_bytes_raw(blk * self.block_size as u64, buf.as_mut_slice_unique())?;
        self.cache_insert(blk, buf.clone());
        Ok(buf)
    }

    /// Modify a metadata block in place when inside an active JBD2 op (`tx.op_active`),
    /// avoiding redundant 4 KiB allocations and copies on repeated superblock/GDT/inode edits.
    fn modify_block(&self, blk: u64, f: impl FnOnce(&mut [u8]) -> KResult<()>) -> KResult<()> {
        if self.journaled {
            // Fast path: already in `tx.op_dirty` -> mutate in place (0 allocs, 0 copies)
            let existing = {
                let mut tx = self.tx.lock();
                if tx.op_active {
                    if let Some(buf) = tx.op_dirty.get_mut(&blk) {
                        f(buf)?;
                        return Ok(());
                    }
                    // Clone from pending_dirty if present (still 0 disk/cache lock)
                    tx.pending_dirty.get(&blk).cloned()
                } else {
                    None
                }
            };
            if let Some(mut buf) = existing {
                f(&mut buf)?;
                self.tx.lock().op_dirty.insert(blk, buf);
                return Ok(());
            }
            // First touch in this compound tx: read once, mutate, store in `op_dirty`
            let mut buf = self.read_block(blk)?.to_vec();
            f(&mut buf)?;
            return self.write_block(blk, &buf);
        }
        let mut buf = self.read_block(blk)?.to_vec();
        f(&mut buf)?;
        self.write_block_direct(blk, &buf)
    }

    /// Immediate unbuffered single-block write (for superblock flags and non-journaled mounts).
    fn write_block_direct(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        self.write_bytes_raw(blk * self.block_size as u64, data)?;
        self.cache_insert(blk, BlockBuf::from_slice(data)?);
        Ok(())
    }

    /// Flush all deferred `data=ordered` file data blocks to NVMe in coalesced contiguous
    /// runs (up to 256 KiB per command). Caller MUST hold `meta_lock`.
    fn flush_dirty_data_locked(&self) -> KResult<bool> {
        let entries: Vec<(u64, BlockBuf)> = {
            let tx = self.tx.lock();
            if tx.dirty_data.is_empty() { return Ok(false); }
            tx.dirty_data.iter().map(|(&k, v)| (k, v.clone())).collect()
        };
        let bs = self.block_size;
        let max_run = ((256 * 1024) / bs).max(1);
        let mut run_buf: Vec<u8> = Vec::new();
        let mut i = 0usize;
        while i < entries.len() {
            let start_blk = entries[i].0;
            let mut j = i + 1;
            while j < entries.len() && entries[j].0 == start_blk + (j - i) as u64 && (j - i) < max_run {
                j += 1;
            }
            if j == i + 1 {
                self.write_bytes_raw(start_blk * bs as u64, &entries[i].1)?;
            } else {
                run_buf.clear();
                run_buf.reserve((j - i) * bs);
                for k in i..j {
                    run_buf.extend_from_slice(&entries[k].1);
                }
                self.write_bytes_raw(start_blk * bs as u64, &run_buf)?;
            }
            i = j;
        }
        let mut tx = self.tx.lock();
        for (blk, _) in entries {
            tx.dirty_data.remove(&blk);
        }
        Ok(true)
    }

    /// File data block write (caller holds `meta_lock`): on journaled mounts, buffers
    /// in RAM (`dirty_data`) and flushes in coalesced runs BEFORE any JBD2 metadata
    /// commit (`data=ordered`), discarding dead writes automatically on `unlink`/`truncate`.
    fn write_data_block(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        if !self.journaled {
            return self.write_block_direct(blk, data);
        }
        let arc = BlockBuf::from_slice(data)?;
        self.cache_insert(blk, arc.clone());
        let need_flush = {
            let mut tx = self.tx.lock();
            tx.dirty_data.insert(blk, arc);
            tx.dirty_data.len() >= DIRTY_DATA_MAX_BLKS
        };
        if need_flush {
            self.flush_dirty_data_locked()?;
        }
        Ok(())
    }

    /// Multi-block contiguous data write (`data.len() == count * block_size`, up to 256 KiB).
    /// Large writes (>= 64 KiB) stream directly to NVMe (one command, zero extra staging copy)
    /// while populating the block cache OUTSIDE the cache SpinLock; smaller writes buffer in
    /// `dirty_data` for coalescing.
    fn write_data_run(&self, start_blk: u64, data: &[u8]) -> KResult<()> {
        let bs = self.block_size;
        if data.is_empty() || data.len() % bs != 0 { return Err(EINVAL); }
        let nblks = data.len() / bs;
        // Allocate & copy pfn-backed BlockBufs OUTSIDE the cache SpinLock
        let mut bufs: Vec<BlockBuf> = Vec::with_capacity(nblks);
        for i in 0..nblks {
            bufs.push(BlockBuf::from_slice(&data[i * bs..(i + 1) * bs])?);
        }
        if !self.journaled || nblks >= 16 {
            if self.journaled {
                let mut tx = self.tx.lock();
                if !tx.dirty_data.is_empty() {
                    for i in 0..nblks {
                        tx.dirty_data.remove(&(start_blk + i as u64));
                    }
                }
            }
            self.write_bytes_raw(start_blk * bs as u64, data)?;
            let mut c = self.cache.lock();
            for (i, b) in bufs.into_iter().enumerate() {
                self.cache_insert_locked(&mut c, start_blk + i as u64, b);
            }
            return Ok(());
        }
        let need_flush = {
            let mut c = self.cache.lock();
            let mut tx = self.tx.lock();
            for (i, b) in bufs.into_iter().enumerate() {
                let blk = start_blk + i as u64;
                self.cache_insert_locked(&mut c, blk, b.clone());
                tx.dirty_data.insert(blk, b);
            }
            tx.dirty_data.len() >= DIRTY_DATA_MAX_BLKS
        };
        if need_flush {
            self.flush_dirty_data_locked()?;
        }
        Ok(())
    }

    /// Metadata block write: buffered in the active JBD2 transaction when
    /// journaling is enabled (skipping redundant cache updates until commit),
    /// otherwise written directly to disk.
    fn write_block(&self, blk: u64, data: &[u8]) -> KResult<()> {
        if data.len() != self.block_size { return Err(EINVAL); }
        {
            let mut tx = self.tx.lock();
            if tx.op_active {
                tx.op_dirty.insert(blk, data.to_vec());
                return Ok(());
            }
        }
        self.write_block_direct(blk, data)
    }

    fn set_incompat_recover(&self, enable: bool) -> KResult<()> {
        let sb_blk = 1024u64 / self.block_size as u64;
        let sb_off = (1024u64 % self.block_size as u64) as usize;
        let mut blk_buf = self.read_block(sb_blk)?.to_vec();
        let sb = &mut blk_buf[sb_off..sb_off + 1024];
        let mut incompat = u32_le(sb, 96);
        let new_incompat = if enable { incompat | EXT4_INCOMPAT_RECOVER } else { incompat & !EXT4_INCOMPAT_RECOVER };
        if new_incompat != incompat {
            incompat = new_incompat;
            put_u32(sb, 96, incompat);
            self.write_block_direct(sb_blk, &blk_buf)?;
            self.dev.flush()?;
        }
        Ok(())
    }

    /// Flush deferred `data=ordered` file data blocks and commit any buffered compound
    /// JBD2 transaction to disk (caller holds `meta_lock`).
    /// Returns `Ok((committed_jbd2, flushed_data))`.
    fn flush_pending_locked(&self, checkpoint_now: bool) -> KResult<(bool, bool)> {
        let flushed_data = self.flush_dirty_data_locked()?;
        let (dirty, freed) = {
            let tx = self.tx.lock();
            if tx.pending_dirty.is_empty() {
                return Ok((false, flushed_data));
            }
            (tx.pending_dirty.clone(), tx.pending_freed.clone())
        };
        let commit_res = {
            let mut jg = self.journal.lock();
            if let Some(j) = jg.as_mut() {
                // Only checkpoint on freed blocks if any freed block was actually journaled
                // (metadata block); ordinary unlinked file data blocks are never in the journal.
                let need_cp = checkpoint_now
                    || freed.iter().any(|&b| j.is_journaled(b) || dirty.contains_key(&b));
                j.commit_tx(&dirty, need_cp)
            } else {
                Ok(true)
            }
        };
        // Prepare cached BlockBufs for committed metadata outside the locks
        let mut cached_meta: Vec<(u64, BlockBuf)> = Vec::new();
        if commit_res.is_ok() {
            cached_meta.reserve(dirty.len());
            for (&blk, data) in &dirty {
                if let Ok(b) = BlockBuf::from_slice(data) {
                    cached_meta.push((blk, b));
                }
            }
        }
        let did_cp = match commit_res {
            Ok(cp) => cp,
            Err(e) => {
                {
                    let mut tx = self.tx.lock();
                    tx.pending_dirty.clear();
                    tx.pending_freed.clear();
                    tx.pending_since_ns = 0;
                }
                for &blk in dirty.keys() { self.invalidate_block(blk); }
                return Err(e);
            }
        };
        {
            let mut c = self.cache.lock();
            for (blk, b) in &cached_meta {
                self.cache_insert_locked(&mut c, *blk, b.clone());
            }
        }
        {
            let mut tx = self.tx.lock();
            tx.pending_dirty.clear();
            tx.pending_freed.clear();
            tx.pending_since_ns = 0;
            if did_cp {
                tx.committed_meta.clear();
            } else {
                for (blk, b) in cached_meta {
                    tx.committed_meta.insert(blk, b);
                }
            }
        }
        Ok((true, flushed_data))
    }

    /// Run a metadata mutation inside an atomic JBD2 compound transaction (caller holds `meta_lock`).
    /// Failed ops roll back cleanly without disturbing previously merged ops; completed ops
    /// batch into the open compound transaction and auto-commit on size/age thresholds or sync/fsync.
    fn with_tx<R>(&self, f: impl FnOnce() -> KResult<R>) -> KResult<R> {
        if self.journal.lock().is_none() {
            return f();
        }
        if !self.recover_set.load(Ordering::Relaxed) {
            self.set_incompat_recover(true)?;
            self.recover_set.store(true, Ordering::Relaxed);
        }
        {
            let mut tx = self.tx.lock();
            tx.op_active = true;
            tx.op_dirty.clear();
            tx.op_freed.clear();
        }
        let res = f();
        match res {
            Ok(v) => {
                let now = crate::time::now();
                let should_commit = {
                    let mut tx = self.tx.lock();
                    tx.op_active = false;
                    let op_dirty = core::mem::take(&mut tx.op_dirty);
                    let op_freed = core::mem::take(&mut tx.op_freed);
                    if !op_dirty.is_empty() {
                        if tx.pending_dirty.is_empty() {
                            tx.pending_since_ns = now;
                        }
                        tx.pending_dirty.extend(op_dirty);
                    }
                    for b in op_freed {
                        tx.pending_freed.insert(b);
                    }
                    !tx.pending_dirty.is_empty()
                        && (tx.pending_dirty.len() >= COMPOUND_TX_MAX_BLKS
                            || now.saturating_sub(tx.pending_since_ns) >= COMPOUND_TX_MAX_NS)
                };
                if should_commit {
                    self.flush_pending_locked(false)?;
                }
                Ok(v)
            }
            Err(e) => {
                // Roll back only the aborted operation's dirty metadata (cache was untouched)
                let mut tx = self.tx.lock();
                tx.op_active = false;
                tx.op_dirty.clear();
                tx.op_freed.clear();
                Err(e)
            }
        }
    }

    /// Collect all physical extents of an extent-tree inode (used to map journal inode 8).
    fn collect_inode_extents(&self, ino: u32) -> KResult<Vec<jbd2::JournalExtent>> {
        if ino == 0 || ino > self.inodes_count { return Err(ENOENT); }
        let group = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(group)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * self.inode_size as u64;
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let raw = self.read_block(blk)?;
        if off + 128 > raw.len() { return Err(EIO); }
        let d = &raw[off..off + 128];
        let flags = u32_le(d, 32);
        if (flags & EXT4_EXTENTS_FL) == 0 {
            return Err(EOPNOTSUPP);
        }
        let mut i_block = [0u8; 60];
        i_block.copy_from_slice(&d[40..100]);
        let mut out = Vec::new();
        self.collect_extent_node(&i_block, &mut out, 0)?;
        out.sort_by_key(|e| e.logical);
        Ok(out)
    }

    fn collect_extent_node(&self, buf: &[u8], out: &mut Vec<jbd2::JournalExtent>, level: usize) -> KResult<()> {
        if level > 6 || buf.len() < 12 || u16_le(buf, 0) != EXT4_EH_MAGIC {
            return Err(EIO);
        }
        let depth = u16_le(buf, 6);
        if depth == 0 {
            for e in parse_leaf_extents(buf)? {
                out.push(jbd2::JournalExtent {
                    logical: e.ee_block,
                    phys: e.ee_start,
                    len: e.len(),
                });
            }
            return Ok(());
        }
        for idx in parse_index_entries(buf)? {
            let child = self.read_block(idx.ei_leaf)?;
            self.collect_extent_node(&child, out, level + 1)?;
        }
        Ok(())
    }

    fn invalidate_block(&self, blk: u64) {
        self.cache.lock().map.remove(&blk);
    }

    fn read_gdt(&self, group: u32) -> KResult<GroupDesc> {
        let byte_off = self.gdt_block * self.block_size as u64 + (group as u64) * (self.desc_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let b = self.read_block(blk)?;
        let has_hi = self.is_64bit && self.desc_size >= 64;
        let block_bitmap = (u32_le(&b, off) as u64) | if has_hi { (u32_le(&b, off + 32) as u64) << 32 } else { 0 };
        let inode_bitmap = (u32_le(&b, off + 4) as u64) | if has_hi { (u32_le(&b, off + 36) as u64) << 32 } else { 0 };
        let inode_table = (u32_le(&b, off + 8) as u64) | if has_hi { (u32_le(&b, off + 40) as u64) << 32 } else { 0 };
        let free_blocks = (u16_le(&b, off + 12) as u32) | if has_hi { (u16_le(&b, off + 44) as u32) << 16 } else { 0 };
        let free_inodes = (u16_le(&b, off + 14) as u32) | if has_hi { (u16_le(&b, off + 46) as u32) << 16 } else { 0 };
        let used_dirs = (u16_le(&b, off + 16) as u32) | if has_hi { (u16_le(&b, off + 48) as u32) << 16 } else { 0 };
        let flags = u16_le(&b, off + 18);
        let itable_unused = (u16_le(&b, off + 28) as u32) | if has_hi { (u16_le(&b, off + 50) as u32) << 16 } else { 0 };
        Ok(GroupDesc { block_bitmap, inode_bitmap, inode_table, free_blocks, free_inodes, used_dirs, flags, itable_unused })
    }

    fn write_gdt(&self, group: u32, gd: &GroupDesc) -> KResult<()> {
        let byte_off = self.gdt_block * self.block_size as u64 + (group as u64) * (self.desc_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let has_hi = self.is_64bit && self.desc_size >= 64;
        self.modify_block(blk, |b| {
            put_u16(b, off + 12, (gd.free_blocks & 0xffff) as u16);
            put_u16(b, off + 14, (gd.free_inodes & 0xffff) as u16);
            put_u16(b, off + 16, (gd.used_dirs & 0xffff) as u16);
            put_u16(b, off + 18, gd.flags);
            put_u16(b, off + 28, (gd.itable_unused & 0xffff) as u16);
            if has_hi {
                put_u16(b, off + 44, ((gd.free_blocks >> 16) & 0xffff) as u16);
                put_u16(b, off + 46, ((gd.free_inodes >> 16) & 0xffff) as u16);
                put_u16(b, off + 48, ((gd.used_dirs >> 16) & 0xffff) as u16);
                put_u16(b, off + 50, ((gd.itable_unused >> 16) & 0xffff) as u16);
            }
            Ok(())
        })
    }

    fn adjust_sb_counts(&self, delta_blocks: i64, delta_inodes: i64) -> KResult<()> {
        let sb_blk = 1024u64 / self.block_size as u64;
        let sb_off = (1024u64 % self.block_size as u64) as usize;
        let is_64 = self.is_64bit;
        self.modify_block(sb_blk, |blk_buf| {
            let sb = &mut blk_buf[sb_off..sb_off + 1024];
            if delta_blocks != 0 {
                let cur_lo = u32_le(sb, 12) as u64;
                let cur_hi = if is_64 { u32_le(sb, 344) as u64 } else { 0 };
                let cur = cur_lo | (cur_hi << 32);
                let next = if delta_blocks < 0 {
                    cur.saturating_sub((-delta_blocks) as u64)
                } else {
                    cur.saturating_add(delta_blocks as u64)
                };
                put_u32(sb, 12, (next & 0xffff_ffff) as u32);
                if is_64 {
                    put_u32(sb, 344, ((next >> 32) & 0xffff_ffff) as u32);
                }
            }
            if delta_inodes != 0 {
                let cur = u32_le(sb, 16) as u64;
                let next = if delta_inodes < 0 {
                    cur.saturating_sub((-delta_inodes) as u64)
                } else {
                    cur.saturating_add(delta_inodes as u64)
                };
                put_u32(sb, 16, next as u32);
            }
            Ok(())
        })
    }

    /// Allocate a contiguous run of `1..=want` physical blocks (caller holds `meta_lock`).
    /// Never reallocates blocks freed in an uncommitted compound JBD2 transaction
    /// (preserves `data=ordered` crash safety); flushes & retries once if needed.
    fn alloc_blocks(&self, want: u32) -> KResult<(u64, u32)> {
        let _ps = crate::prof::span(crate::prof::P::Ext4AllocBlk);
        if want == 0 { return Err(EINVAL); }
        for attempt in 0..2 {
            let start_g = self.next_alloc_group.load(Ordering::Relaxed) % self.num_groups.max(1);
            for step in 0..self.num_groups {
                let g = (start_g + step) % self.num_groups;
                let mut gd = self.read_gdt(g)?;
                if gd.free_blocks == 0 { continue; }
                let group_start = self.first_data_block as u64 + (g as u64) * (self.blocks_per_group as u64);
                if group_start >= self.blocks_count { continue; }
                let group_blocks = ((self.blocks_count - group_start).min(self.blocks_per_group as u64)) as usize;
                let mut bmp = if (gd.flags & EXT4_BG_BLOCK_UNINIT) != 0 {
                    vec![0u8; self.block_size]
                } else {
                    self.read_block(gd.block_bitmap)?.to_vec()
                };

                // Mask out blocks freed in the open compound tx during scan only
                let group_end = group_start + group_blocks as u64;
                let mut scan_copy: Option<Vec<u8>> = None;
                {
                    let tx = self.tx.lock();
                    let has_p = tx.pending_freed.range(group_start..group_end).next().is_some();
                    let has_o = tx.op_freed.iter().any(|&b| b >= group_start && b < group_end);
                    if has_p || has_o {
                        let mut s = bmp.clone();
                        for &b in tx.pending_freed.range(group_start..group_end) {
                            let bit = (b - group_start) as usize;
                            s[bit / 8] |= 1u8 << (bit % 8);
                        }
                        for &b in &tx.op_freed {
                            if b >= group_start && b < group_end {
                                let bit = (b - group_start) as usize;
                                s[bit / 8] |= 1u8 << (bit % 8);
                            }
                        }
                        scan_copy = Some(s);
                    }
                }
                let scan_bmp: &[u8] = scan_copy.as_deref().unwrap_or(&bmp);

                // Find first 0 bit in `0..group_blocks`
                let mut first_bit = None;
                let full_bytes = group_blocks / 8;
                for byte_i in 0..full_bytes {
                    if scan_bmp[byte_i] != 0xff {
                        let tz = (!scan_bmp[byte_i]).trailing_zeros() as usize;
                        first_bit = Some(byte_i * 8 + tz);
                        break;
                    }
                }
                if first_bit.is_none() {
                    for bit in (full_bytes * 8)..group_blocks {
                        if (scan_bmp[bit / 8] & (1u8 << (bit % 8))) == 0 {
                            first_bit = Some(bit);
                            break;
                        }
                    }
                }
                let Some(start_bit) = first_bit else { continue };

                // Extend contiguous run up to `want`
                let max_end = group_blocks.min(start_bit + want as usize);
                let mut end_bit = start_bit;
                while end_bit < max_end && (scan_bmp[end_bit / 8] & (1u8 << (end_bit % 8))) == 0 {
                    end_bit += 1;
                }
                let got = (end_bit - start_bit) as u32;
                if got == 0 { continue; }
                for bit in start_bit..end_bit {
                    bmp[bit / 8] |= 1u8 << (bit % 8);
                }

                self.write_block(gd.block_bitmap, &bmp)?;
                gd.free_blocks = gd.free_blocks.saturating_sub(got);
                gd.flags &= !EXT4_BG_BLOCK_UNINIT;
                self.write_gdt(g, &gd)?;
                self.adjust_sb_counts(-(got as i64), 0)?;
                self.next_alloc_group.store(g, Ordering::Relaxed);
                return Ok((group_start + start_bit as u64, got));
            }
            if attempt == 0 && !self.tx.lock().pending_freed.is_empty() {
                let _ = self.flush_pending_locked(true)?;
                continue;
            }
            break;
        }
        Err(ENOSPC)
    }

    /// Free `count` physical blocks starting at `start` (caller holds `meta_lock`).
    fn free_blocks(&self, mut start: u64, mut count: u32) -> KResult<()> {
        while count > 0 {
            if start < self.first_data_block as u64 || start >= self.blocks_count {
                return Err(EINVAL);
            }
            let rel = start - self.first_data_block as u64;
            let g = (rel / self.blocks_per_group as u64) as u32;
            let bit = (rel % self.blocks_per_group as u64) as u32;
            let n = count.min(self.blocks_per_group - bit);

            let mut gd = self.read_gdt(g)?;
            let mut bmp = self.read_block(gd.block_bitmap)?.to_vec();
            let mut freed = 0u32;
            let mut freed_blks = Vec::new();
            for b in bit..(bit + n) {
                let bi = (b / 8) as usize;
                let mask = 1u8 << (b % 8);
                let pblk = start + (b - bit) as u64;
                if (bmp[bi] & mask) != 0 {
                    bmp[bi] &= !mask;
                    freed += 1;
                    freed_blks.push(pblk);
                }
                self.invalidate_block(pblk);
            }
            if freed > 0 {
                {
                    let mut tx = self.tx.lock();
                    for &pblk in &freed_blks {
                        tx.dirty_data.remove(&pblk);
                    }
                    if tx.op_active { tx.op_freed.extend(freed_blks); }
                }
                self.write_block(gd.block_bitmap, &bmp)?;
                gd.free_blocks = gd.free_blocks.saturating_add(freed);
                self.write_gdt(g, &gd)?;
                self.adjust_sb_counts(freed as i64, 0)?;
            }
            start += n as u64;
            count -= n;
        }
        Ok(())
    }

    /// Allocate a free inode number and zero its on-disk inode slot (caller holds `meta_lock`).
    fn alloc_inode(&self, is_dir: bool) -> KResult<u32> {
        let start_g = self.next_alloc_inode_group.load(Ordering::Relaxed) % self.num_groups.max(1);
        for step in 0..self.num_groups {
            let g = (start_g + step) % self.num_groups;
            let mut gd = self.read_gdt(g)?;
            if gd.free_inodes == 0 { continue; }
            let mut bmp = if (gd.flags & EXT4_BG_INODE_UNINIT) != 0 {
                vec![0u8; self.block_size]
            } else {
                self.read_block(gd.inode_bitmap)?.to_vec()
            };
            let min_bit = if g == 0 { self.first_ino.saturating_sub(1) as usize } else { 0 };
            let max_bit = self.inodes_per_group as usize;
            let mut found = None;
            for bit in min_bit..max_bit {
                let ino = g * self.inodes_per_group + bit as u32 + 1;
                if ino > self.inodes_count { break; }
                if (bmp[bit / 8] & (1u8 << (bit % 8))) == 0 {
                    bmp[bit / 8] |= 1u8 << (bit % 8);
                    found = Some((bit as u32, ino));
                    break;
                }
            }
            let Some((idx, ino)) = found else { continue };

            self.write_block(gd.inode_bitmap, &bmp)?;
            gd.free_inodes = gd.free_inodes.saturating_sub(1);
            if is_dir {
                gd.used_dirs = gd.used_dirs.saturating_add(1);
            }
            gd.flags &= !EXT4_BG_INODE_UNINIT;
            let used_limit = self.inodes_per_group.saturating_sub(gd.itable_unused);
            if idx >= used_limit {
                gd.itable_unused = self.inodes_per_group.saturating_sub(idx + 1);
            }
            self.write_gdt(g, &gd)?;
            self.adjust_sb_counts(0, -1)?;

            // Zero the entire on-disk inode slot before initialization
            let byte_off = gd.inode_table * self.block_size as u64 + (idx as u64) * (self.inode_size as u64);
            let blk = byte_off / self.block_size as u64;
            let off = (byte_off % self.block_size as u64) as usize;
            let mut raw = self.read_block(blk)?.to_vec();
            raw[off..off + self.inode_size].fill(0);
            self.write_block(blk, &raw)?;
            self.next_alloc_inode_group.store(g, Ordering::Relaxed);
            return Ok(ino);
        }
        Err(ENOSPC)
    }

    /// Free an inode: clear disk slot + set `i_dtime`, clear inode bitmap, update GDT & superblock.
    fn free_inode(&self, ino: u32, is_dir: bool) -> KResult<()> {
        if ino < self.first_ino || ino > self.inodes_count { return Err(EINVAL); }
        let g = (ino - 1) / self.inodes_per_group;
        let idx = (ino - 1) % self.inodes_per_group;
        let mut gd = self.read_gdt(g)?;

        // Clear inode fields on disk and set non-zero i_dtime so e2fsck is happy
        let byte_off = gd.inode_table * self.block_size as u64 + (idx as u64) * (self.inode_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let mut raw = self.read_block(blk)?.to_vec();
        raw[off..off + self.inode_size].fill(0);
        put_u32(&mut raw, off + 20, now_sec().max(1) as u32); // i_dtime
        self.write_block(blk, &raw)?;

        // Clear inode bitmap bit
        let mut bmp = self.read_block(gd.inode_bitmap)?.to_vec();
        let bi = (idx / 8) as usize;
        let mask = 1u8 << (idx % 8);
        if (bmp[bi] & mask) != 0 {
            bmp[bi] &= !mask;
            self.write_block(gd.inode_bitmap, &bmp)?;
            gd.free_inodes = gd.free_inodes.saturating_add(1);
            if is_dir {
                gd.used_dirs = gd.used_dirs.saturating_sub(1);
            }
            self.write_gdt(g, &gd)?;
            self.adjust_sb_counts(0, 1)?;
        }
        self.inodes.lock().remove(&ino);
        Ok(())
    }

    fn write_inode_disk(&self, ino: u32, m: &InodeMeta) -> KResult<()> {
        let g = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(g)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * (self.inode_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let isz = self.inode_size;
        let extra = self.extra_isize;
        self.modify_block(blk, |raw| {
            if off + 128 > raw.len() { return Err(EIO); }
            let d = &mut raw[off..off + isz];
            put_u16(d, 0, (m.mode & 0xffff) as u16);
            put_u16(d, 2, (m.uid & 0xffff) as u16);
            put_u32(d, 4, (m.size & 0xffff_ffff) as u32);
            put_u32(d, 8, m.atime as u32);
            put_u32(d, 12, m.ctime as u32);
            put_u32(d, 16, m.mtime as u32);
            put_u32(d, 20, 0); // i_dtime == 0 for live inodes
            put_u16(d, 24, (m.gid & 0xffff) as u16);
            put_u16(d, 26, (m.nlink & 0xffff) as u16);
            put_u32(d, 28, (m.blocks & 0xffff_ffff) as u32);
            put_u32(d, 32, m.flags);
            d[40..100].copy_from_slice(&m.i_block);
            if (m.mode & S_IFMT) == S_IFREG {
                put_u32(d, 108, ((m.size >> 32) & 0xffff_ffff) as u32);
            }
            put_u16(d, 120, ((m.uid >> 16) & 0xffff) as u16);
            put_u16(d, 122, ((m.gid >> 16) & 0xffff) as u16);
            if isz > 128 && extra > 0 && u16_le(d, 128) == 0 {
                put_u16(d, 128, extra);
            }
            Ok(())
        })
    }

    fn load_inode(self: &Arc<Self>, ino: u32) -> KResult<Arc<Ext4Inode>> {
        if ino == 0 || ino > self.inodes_count { return Err(ENOENT); }
        if let Some(cached) = self.inodes.lock().get(&ino) {
            return Ok(cached.clone());
        }
        let group = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_gdt(group)?;
        let byte_off = gd.inode_table * self.block_size as u64 + idx * self.inode_size as u64;
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let raw = self.read_block(blk)?;
        if off + 128 > raw.len() { return Err(EIO); }
        let d = &raw[off..off + 128];

        let mode = u16_le(d, 0) as u32;
        let uid = (u16_le(d, 2) as u32) | ((u16_le(d, 120) as u32) << 16);
        let size_lo = u32_le(d, 4) as u64;
        let atime = u32_le(d, 8) as i64;
        let ctime = u32_le(d, 12) as i64;
        let mtime = u32_le(d, 16) as i64;
        let gid = (u16_le(d, 24) as u32) | ((u16_le(d, 122) as u32) << 16);
        let nlink = u16_le(d, 26) as u32;
        let blocks = u32_le(d, 28) as u64;
        let flags = u32_le(d, 32);
        let size_hi = if (mode & S_IFMT) == S_IFREG { u32_le(d, 108) as u64 } else { 0 };
        let size = size_lo | (size_hi << 32);
        let mut i_block = [0u8; 60];
        i_block.copy_from_slice(&d[40..100]);

        let node = Arc::new(Ext4Inode {
            fs: self.clone(),
            ino,
            inner: SpinLock::new(InodeMeta {
                mode,
                uid,
                gid,
                nlink,
                size,
                blocks,
                flags,
                atime,
                mtime,
                ctime,
                i_block,
            }),
            pages: SpinLock::new(BTreeMap::new()),
            dentries: SpinLock::new(BTreeMap::new()),
            dirty_gen: AtomicU64::new(0),
        });
        let mut map = self.inodes.lock();
        if let Some(existing) = map.get(&ino) {
            return Ok(existing.clone());
        }
        map.insert(ino, node.clone());
        Ok(node)
    }

    fn free_extent_node(&self, node_buf: &[u8]) -> KResult<()> {
        if node_buf.len() < 12 || u16_le(node_buf, 0) != EXT4_EH_MAGIC { return Err(EIO); }
        let entries = u16_le(node_buf, 2) as usize;
        let depth = u16_le(node_buf, 6);
        if 12 + entries * 12 > node_buf.len() { return Err(EIO); }
        if depth == 0 {
            for i in 0..entries {
                let o = 12 + i * 12;
                let raw_len = u16_le(node_buf, o + 4);
                let len = if raw_len > 32768 { (raw_len - 32768) as u32 } else { raw_len as u32 };
                let start_hi = u16_le(node_buf, o + 6) as u64;
                let start_lo = u32_le(node_buf, o + 8) as u64;
                let phys = (start_hi << 32) | start_lo;
                if len > 0 {
                    self.free_blocks(phys, len)?;
                }
            }
        } else {
            for i in 0..entries {
                let o = 12 + i * 12;
                let leaf_lo = u32_le(node_buf, o + 4) as u64;
                let leaf_hi = u16_le(node_buf, o + 8) as u64;
                let child_blk = (leaf_hi << 32) | leaf_lo;
                let child_buf = self.read_block(child_blk)?;
                self.free_extent_node(&child_buf)?;
                self.free_blocks(child_blk, 1)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct InodeMeta {
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    size: u64,
    blocks: u64,
    flags: u32,
    atime: i64,
    mtime: i64,
    ctime: i64,
    i_block: [u8; 60],
}

struct Ext4Inode {
    fs: Arc<Ext4Fs>,
    ino: u32,
    inner: SpinLock<InodeMeta>,
    pages: SpinLock<BTreeMap<u64, usize>>,
    /// Per-directory positive + negative dentry cache (`name -> Some(ino) | None`).
    dentries: SpinLock<BTreeMap<Vec<u8>, Option<u32>>>,
    /// Generation of the most recent uncommitted mutation on this inode.
    dirty_gen: AtomicU64,
}

impl Drop for Ext4Inode {
    fn drop(&mut self) {
        for &pfn in self.pages.lock().values() {
            frame::put(pfn);
        }
    }
}

impl Ext4Inode {
    #[inline]
    fn meta_copy(&self) -> InodeMeta { self.inner.lock().clone() }

    #[inline]
    fn mark_dirty(&self) {
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
    }

    #[inline]
    fn dentry_set(&self, name: &[u8], val: Option<u32>) {
        let mut d = self.dentries.lock();
        if let Some(slot) = d.get_mut(name) {
            *slot = val;
            return;
        }
        if d.len() >= DENTRY_CACHE_MAX {
            d.clear();
        }
        d.insert(name.to_vec(), val);
    }

    #[inline]
    fn dentry_remove(&self, name: &[u8]) {
        self.dentries.lock().remove(name);
    }

    fn resolve_block_from(&self, flags: u32, i_block: &[u8; 60], lblock: u32) -> KResult<Option<u64>> {
        Ok(self.resolve_run_from(flags, i_block, lblock, 1)?.map(|(p, _)| p))
    }

    /// Resolve `lblock` and return `(phys_block, contiguous_blocks)` clamped to `max_blks`.
    fn resolve_run_from(&self, flags: u32, i_block: &[u8; 60], lblock: u32, max_blks: u32) -> KResult<Option<(u64, u32)>> {
        if (flags & EXT4_EXTENTS_FL) != 0 {
            self.resolve_extent_run(i_block, lblock, max_blks)
        } else if (lblock as usize) < 12 {
            let b = u32_le(i_block, (lblock as usize) * 4) as u64;
            Ok(if b == 0 { None } else { Some((b, 1)) })
        } else {
            Err(EOPNOTSUPP)
        }
    }

    /// Iterative descent through the ext4 extent tree (`eh_magic == 0xF30A`),
    /// returning `(phys_start, contiguous_run_len)` clamped to `max_blks`.
    /// Zero heap allocations at every tree depth.
    fn resolve_extent_run(&self, root_block: &[u8; 60], lblock: u32, max_blks: u32) -> KResult<Option<(u64, u32)>> {
        let mut owned: Option<BlockBuf> = None;
        loop {
            let node_buf: &[u8] = owned.as_deref().unwrap_or(root_block);
            if node_buf.len() < 12 { return Err(EIO); }
            let magic = u16_le(node_buf, 0);
            let entries = u16_le(node_buf, 2) as usize;
            let depth = u16_le(node_buf, 6);
            if magic != EXT4_EH_MAGIC { return Err(EIO); }
            if entries == 0 { return Ok(None); }
            if 12 + entries * 12 > node_buf.len() { return Err(EIO); }

            if depth == 0 {
                let mut lo = 0usize;
                let mut hi = entries;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let off = 12 + mid * 12;
                    let ee_block = u32_le(node_buf, off);
                    let raw_len = u16_le(node_buf, off + 4);
                    let unwritten = raw_len > 32768;
                    let len = if unwritten { (raw_len - 32768) as u32 } else { raw_len as u32 };
                    if lblock < ee_block {
                        hi = mid;
                    } else if lblock >= ee_block.saturating_add(len) {
                        lo = mid + 1;
                    } else {
                        if unwritten { return Ok(None); }
                        let start_hi = u16_le(node_buf, off + 6) as u64;
                        let start_lo = u32_le(node_buf, off + 8) as u64;
                        let phys = (start_hi << 32) | start_lo;
                        let delta = lblock - ee_block;
                        let avail = (len - delta).min(max_blks.max(1));
                        return Ok(Some((phys + delta as u64, avail)));
                    }
                }
                return Ok(None);
            }

            // Internal index node: find largest `ei_block <= lblock`
            let mut chosen: Option<usize> = None;
            let mut lo = 0usize;
            let mut hi = entries;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let ei_block = u32_le(node_buf, 12 + mid * 12);
                if ei_block <= lblock {
                    chosen = Some(mid);
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let Some(idx) = chosen else { return Ok(None) };
            let off = 12 + idx * 12;
            let leaf_lo = u32_le(node_buf, off + 4) as u64;
            let leaf_hi = u16_le(node_buf, off + 8) as u64;
            let child_blk = (leaf_hi << 32) | leaf_lo;
            owned = Some(self.fs.read_block(child_blk)?);
        }
    }

    /// Insert `(lblock, pblock, count)` into `meta`'s extent tree (caller holds `fs.meta_lock`).
    /// Supports `eh_depth == 0` (up to 4 extents), clean promotion to `eh_depth == 1` when >4
    /// extents are needed, and depth-1 leaf splits (up to 4 external leaf blocks).
    fn insert_extent_locked(&self, meta: &mut InodeMeta, lblock: u32, pblock: u64, count: u16) -> KResult<()> {
        if (meta.flags & EXT4_EXTENTS_FL) == 0 {
            if meta.blocks == 0 {
                init_empty_extent_root(&mut meta.i_block);
                meta.flags |= EXT4_EXTENTS_FL;
            } else {
                return Err(EOPNOTSUPP);
            }
        }
        let magic = u16_le(&meta.i_block, 0);
        if magic != EXT4_EH_MAGIC { return Err(EIO); }
        let depth = u16_le(&meta.i_block, 6);
        let new_ext = Extent { ee_block: lblock, ee_len_raw: count, ee_start: pblock };
        let leaf_max = (self.fs.block_size - 12) / 12;

        if depth == 0 {
            let mut exts = parse_leaf_extents(&meta.i_block)?;
            merge_or_insert_extent(&mut exts, new_ext);
            if exts.len() <= 4 {
                write_leaf_extents(&mut meta.i_block, &exts, 4);
                return Ok(());
            }
            // Promote depth 0 -> depth 1: move all 5 extents into a newly allocated leaf block
            let (leaf_blk, _) = self.fs.alloc_blocks(1)?;
            let mut leaf_buf = vec![0u8; self.fs.block_size];
            write_leaf_extents(&mut leaf_buf, &exts, leaf_max as u16);
            if let Err(e) = self.fs.write_block(leaf_blk, &leaf_buf) {
                let _ = self.fs.free_blocks(leaf_blk, 1);
                return Err(e);
            }
            meta.blocks += self.fs.sectors_per_block();
            let idx = [ExtentIdx { ei_block: exts[0].ee_block, ei_leaf: leaf_blk }];
            write_index_entries(&mut meta.i_block, &idx, 4, 1);
            return Ok(());
        }

        if depth == 1 {
            let mut idxs = parse_index_entries(&meta.i_block)?;
            if idxs.is_empty() { return Err(EIO); }
            let mut ci = 0usize;
            for (i, e) in idxs.iter().enumerate() {
                if e.ei_block <= lblock { ci = i; } else { break; }
            }
            let leaf_blk = idxs[ci].ei_leaf;
            let raw_leaf = self.fs.read_block(leaf_blk)?;
            let mut exts = parse_leaf_extents(&raw_leaf)?;
            merge_or_insert_extent(&mut exts, new_ext);

            if exts.len() <= leaf_max {
                let mut leaf_buf = vec![0u8; self.fs.block_size];
                write_leaf_extents(&mut leaf_buf, &exts, leaf_max as u16);
                self.fs.write_block(leaf_blk, &leaf_buf)?;
                if idxs[ci].ei_block != exts[0].ee_block {
                    idxs[ci].ei_block = exts[0].ee_block;
                    write_index_entries(&mut meta.i_block, &idxs, 4, 1);
                }
                return Ok(());
            }

            // Leaf full: split into two leaves if root index has space (< 4)
            if idxs.len() >= 4 { return Err(EFBIG); }
            let mid = exts.len() / 2;
            let right = exts.split_off(mid);
            let (new_leaf_blk, _) = self.fs.alloc_blocks(1)?;
            let mut left_buf = vec![0u8; self.fs.block_size];
            let mut right_buf = vec![0u8; self.fs.block_size];
            write_leaf_extents(&mut left_buf, &exts, leaf_max as u16);
            write_leaf_extents(&mut right_buf, &right, leaf_max as u16);
            if let Err(e) = self.fs.write_block(new_leaf_blk, &right_buf) {
                let _ = self.fs.free_blocks(new_leaf_blk, 1);
                return Err(e);
            }
            self.fs.write_block(leaf_blk, &left_buf)?;
            meta.blocks += self.fs.sectors_per_block();
            idxs[ci].ei_block = exts[0].ee_block;
            idxs.insert(ci + 1, ExtentIdx { ei_block: right[0].ee_block, ei_leaf: new_leaf_blk });
            write_index_entries(&mut meta.i_block, &idxs, 4, 1);
            return Ok(());
        }

        Err(EOPNOTSUPP)
    }

    fn free_all_extents_locked(&self, meta: &mut InodeMeta) -> KResult<()> {
        if (meta.flags & EXT4_EXTENTS_FL) != 0 {
            if u16_le(&meta.i_block, 0) == EXT4_EH_MAGIC {
                self.fs.free_extent_node(&meta.i_block)?;
            }
        } else {
            for i in 0..12 {
                let b = u32_le(&meta.i_block, i * 4) as u64;
                if b != 0 {
                    let _ = self.fs.free_blocks(b, 1);
                }
            }
        }
        init_empty_extent_root(&mut meta.i_block);
        meta.flags |= EXT4_EXTENTS_FL;
        meta.blocks = 0;
        Ok(())
    }

    fn clear_all_pages(&self) {
        let mut pages = self.pages.lock();
        for &pfn in pages.values() {
            frame::put(pfn);
        }
        pages.clear();
    }

    fn sync_pages_write(&self, off: u64, data: &[u8]) {
        if data.is_empty() { return; }
        let pages = self.pages.lock();
        if pages.is_empty() { return; }
        let mut done = 0usize;
        while done < data.len() {
            let cur = off + done as u64;
            let pg = cur / 4096;
            let in_pg = (cur % 4096) as usize;
            let take = (data.len() - done).min(4096 - in_pg);
            if let Some(&pfn) = pages.get(&pg) {
                let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                dst[in_pg..in_pg + take].copy_from_slice(&data[done..done + take]);
            }
            done += take;
        }
    }

    fn trim_pages_to(&self, new_len: u64) {
        let mut pages = self.pages.lock();
        let keep_pages = new_len.div_ceil(4096);
        let to_remove: Vec<u64> = pages.keys().copied().filter(|&k| k >= keep_pages).collect();
        for k in to_remove {
            if let Some(pfn) = pages.remove(&k) {
                frame::put(pfn);
            }
        }
        let rem = (new_len % 4096) as usize;
        if rem != 0 {
            if let Some(&pfn) = pages.get(&(new_len / 4096)) {
                let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                dst[rem..].fill(0);
            }
        }
    }

    fn read_slice(&self, off: u64, dst: &mut [u8]) -> KResult<usize> {
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        if off >= size || dst.is_empty() { return Ok(0); }
        let want = dst.len().min((size - off) as usize);
        let bs = self.fs.block_size;
        let max_io_blks = ((256 * 1024) / bs).max(1) as u32;
        let mut done = 0usize;
        while done < want {
            let cur = off + done as u64;
            let lblock = (cur / bs as u64) as u32;
            let in_blk = (cur % bs as u64) as usize;
            let rem = want - done;

            if in_blk == 0 && rem >= bs {
                let want_blks = (rem / bs).min(max_io_blks as usize) as u32;
                match self.resolve_run_from(flags, &i_block, lblock, want_blks)? {
                    Some((pblk, run)) if run > 1 => {
                        let nblks = run as usize;
                        // Fast path: check if the whole run is already in block cache (one lock)
                        let all_cached = {
                            let c = self.fs.cache.lock();
                            let mut hit = true;
                            for i in 0..nblks {
                                if let Some(b) = c.map.get(&(pblk + i as u64)) {
                                    dst[done + i * bs..done + (i + 1) * bs].copy_from_slice(b);
                                } else {
                                    hit = false;
                                    break;
                                }
                            }
                            hit
                        };
                        let bytes = nblks * bs;
                        if !all_cached {
                            self.fs.read_bytes_raw(pblk * bs as u64, &mut dst[done..done + bytes])?;
                            self.fs.overlay_dirty_data(pblk, nblks, &mut dst[done..done + bytes]);
                            let mut bufs: Vec<BlockBuf> = Vec::with_capacity(nblks);
                            for i in 0..nblks {
                                bufs.push(BlockBuf::from_slice(&dst[done + i * bs..done + (i + 1) * bs])?);
                            }
                            let mut c = self.fs.cache.lock();
                            for (i, b) in bufs.into_iter().enumerate() {
                                self.fs.cache_insert_locked(&mut c, pblk + i as u64, b);
                            }
                        }
                        done += bytes;
                        continue;
                    }
                    Some((pblk, _)) => {
                        let b = self.fs.read_block(pblk)?;
                        dst[done..done + bs].copy_from_slice(&b);
                        done += bs;
                        continue;
                    }
                    None => {
                        dst[done..done + bs].fill(0);
                        done += bs;
                        continue;
                    }
                }
            }

            let take = rem.min(bs - in_blk);
            match self.resolve_block_from(flags, &i_block, lblock)? {
                Some(pblk) => {
                    let b = self.fs.read_block(pblk)?;
                    dst[done..done + take].copy_from_slice(&b[in_blk..in_blk + take]);
                }
                None => dst[done..done + take].fill(0),
            }
            done += take;
        }
        Ok(done)
    }

    fn scan_dir(&self) -> KResult<Vec<DirEntry>> {
        let mut out = Vec::new();
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        let bs = self.fs.block_size as u64;
        let nblks = size.div_ceil(bs);
        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(flags, &i_block, lblk as u32)? else { continue };
            let b = self.fs.read_block(pblk)?;
            let mut off = 0usize;
            while off + 8 <= b.len() {
                let ino = u32_le(&b, off);
                let rec_len = u16_le(&b, off + 4) as usize;
                let name_len = b[off + 6] as usize;
                let ftype = b[off + 7];
                if rec_len < 8 || off + rec_len > b.len() { break; }
                if ino != 0 && name_len > 0 && off + 8 + name_len <= b.len() {
                    let name = b[off + 8..off + 8 + name_len].to_vec();
                    if name != b"." && name != b".." {
                        let typ = match ftype {
                            1 => DT_REG,
                            2 => DT_DIR,
                            3 => DT_CHR,
                            4 => DT_BLK,
                            5 => DT_FIFO,
                            6 => DT_SOCK,
                            7 => DT_LNK,
                            _ => DT_UNKNOWN,
                        };
                        out.push(DirEntry { ino: ino as u64, typ, name });
                    }
                }
                off += rec_len;
            }
        }
        Ok(out)
    }

    /// Find a directory entry by name using an explicit `InodeMeta` snapshot
    /// (safe mid-transaction after `dir_add_entry_locked` has mutated `meta`),
    /// returning `(child_ino, pblk, entry_off, prev_off_in_block)`.
    fn find_dir_entry_from(&self, meta: &InodeMeta, target: &[u8]) -> KResult<Option<(u32, u64, usize, Option<usize>)>> {
        let bs = self.fs.block_size as u64;
        let nblks = meta.size.div_ceil(bs);
        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, lblk as u32)? else { continue };
            let b = self.fs.read_block(pblk)?;
            let mut off = 0usize;
            let mut prev: Option<usize> = None;
            while off + 8 <= b.len() {
                let ino = u32_le(&b, off);
                let rec_len = u16_le(&b, off + 4) as usize;
                let name_len = b[off + 6] as usize;
                if rec_len < 8 || off + rec_len > b.len() { break; }
                if ino != 0 && name_len == target.len() && off + 8 + name_len <= b.len() {
                    if &b[off + 8..off + 8 + name_len] == target {
                        return Ok(Some((ino, pblk, off, prev)));
                    }
                }
                prev = Some(off);
                off += rec_len;
            }
        }
        Ok(None)
    }

    /// Find a directory entry by name (including `.` or `..`), returning
    /// `(child_ino, pblk, entry_off, prev_off_in_block)`.
    fn find_dir_entry(&self, target: &[u8]) -> KResult<Option<(u32, u64, usize, Option<usize>)>> {
        let meta = self.meta_copy();
        self.find_dir_entry_from(&meta, target)
    }

    /// Unlink a single directory entry at `(pblk, entry_off, prev_off)` on disk.
    fn dir_remove_entry_at(&self, pblk: u64, entry_off: usize, prev_off: Option<usize>) -> KResult<()> {
        let mut b = self.fs.read_block(pblk)?.to_vec();
        let rec_len = u16_le(&b, entry_off + 4);
        if let Some(poff) = prev_off {
            let prev_len = u16_le(&b, poff + 4);
            put_u16(&mut b, poff + 4, prev_len + rec_len);
        } else {
            put_u32(&mut b, entry_off, 0); // zero inode, keep rec_len tiling valid
        }
        self.fs.write_block(pblk, &b)
    }

    /// Insert `(child_ino, name, ftype)` into this directory (caller holds `fs.meta_lock`).
    fn dir_add_entry_locked(&self, meta: &mut InodeMeta, child_ino: u32, name: &[u8], ftype: u8) -> KResult<()> {
        let bs = self.fs.block_size;
        let need = dir_rec_len(name.len());
        let nblks = meta.size.div_ceil(bs as u64);

        // Clear HTree index flag on mutation so directory stays a valid linear dir for e2fsck.
        meta.flags &= !EXT4_INDEX_FL;

        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, lblk as u32)? else { continue };
            let mut b = self.fs.read_block(pblk)?.to_vec();
            let mut off = 0usize;
            while off + 8 <= bs {
                let ino = u32_le(&b, off);
                let rec_len = u16_le(&b, off + 4) as usize;
                let nlen = b[off + 6] as usize;
                if rec_len < 8 || (rec_len & 3) != 0 || off + rec_len > bs { break; }

                if ino == 0 && rec_len >= need {
                    put_u32(&mut b, off, child_ino);
                    b[off + 6] = name.len() as u8;
                    b[off + 7] = ftype;
                    b[off + 8..off + 8 + name.len()].copy_from_slice(name);
                    return self.fs.write_block(pblk, &b);
                }
                if ino != 0 {
                    let actual = dir_rec_len(nlen);
                    let slack = rec_len.saturating_sub(actual);
                    if slack >= need {
                        put_u16(&mut b, off + 4, actual as u16);
                        let new_off = off + actual;
                        put_u32(&mut b, new_off, child_ino);
                        put_u16(&mut b, new_off + 4, slack as u16);
                        b[new_off + 6] = name.len() as u8;
                        b[new_off + 7] = ftype;
                        b[new_off + 8..new_off + 8 + name.len()].copy_from_slice(name);
                        return self.fs.write_block(pblk, &b);
                    }
                }
                off += rec_len;
            }
        }

        // No space in existing blocks: allocate a new directory block
        let (pblk, _) = self.fs.alloc_blocks(1)?;
        let mut b = vec![0u8; bs];
        put_u32(&mut b, 0, child_ino);
        put_u16(&mut b, 4, bs as u16);
        b[6] = name.len() as u8;
        b[7] = ftype;
        b[8..8 + name.len()].copy_from_slice(name);
        if let Err(e) = self.fs.write_block(pblk, &b) {
            let _ = self.fs.free_blocks(pblk, 1);
            return Err(e);
        }
        if let Err(e) = self.insert_extent_locked(meta, nblks as u32, pblk, 1) {
            let _ = self.fs.free_blocks(pblk, 1);
            return Err(e);
        }
        meta.blocks += self.fs.sectors_per_block();
        meta.size = (nblks + 1) * (bs as u64);
        Ok(())
    }
}

impl Inode for Ext4Inode {
    fn stat(&self) -> Stat {
        let m = self.inner.lock();
        Stat {
            dev: self.fs.dev_id,
            ino: self.ino as u64,
            mode: m.mode,
            nlink: m.nlink,
            uid: m.uid,
            gid: m.gid,
            rdev: 0,
            size: m.size,
            blksize: self.fs.block_size as u32,
            blocks: m.blocks,
            atime: (m.atime, 0),
            mtime: (m.mtime, 0),
            ctime: (m.ctime, 0),
        }
    }

    fn fs_magic(&self) -> u64 { EXT4_SUPER_MAGIC as u64 }

    fn fs_stats(&self) -> Option<crate::fs::FsStats> {
        let fs = &self.fs;
        let sb_blk = 1024u64 / fs.block_size as u64;
        let sb_off = (1024u64 % fs.block_size as u64) as usize;
        let blk = fs.read_block(sb_blk).ok()?;
        let sb = &blk[sb_off..sb_off + 1024];
        let bfree_lo = u32_le(sb, 12) as u64;
        let bfree_hi = if fs.is_64bit { u32_le(sb, 344) as u64 } else { 0 };
        let bfree = bfree_lo | (bfree_hi << 32);
        let ffree = u32_le(sb, 16) as u64;
        Some(crate::fs::FsStats { bsize: fs.block_size as u64, blocks: fs.blocks_count, bfree, files: fs.inodes_count as u64, ffree, read_only: fs.read_only })
    }

    fn parent(&self) -> Option<Arc<dyn Inode>> {
        if !self.is_dir() { return None; }
        let (ino, _, _, _) = self.find_dir_entry(b"..").ok()??;
        self.fs.load_inode(ino).ok().map(|n| n as Arc<dyn Inode>)
    }

    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4ReadAt);
        if self.is_dir() { return Err(EISDIR); }
        let (size, flags, i_block) = {
            let m = self.inner.lock();
            (m.size, m.flags, m.i_block)
        };
        if off >= size || buf.len() == 0 { return Ok(0); }
        let want = buf.len().min((size - off) as usize);

        // Coherent path when file has active mmap pages (rare for streaming reads)
        let has_pages = !self.pages.lock().is_empty();
        if has_pages {
            let mut tmp = vec![0u8; want.min(256 * 1024)];
            let mut done = 0usize;
            while done < want {
                let chunk = (want - done).min(tmp.len());
                let cur_off = off + done as u64;
                let n = self.read_slice(cur_off, &mut tmp[..chunk])?;
                if n == 0 { break; }
                {
                    let pages = self.pages.lock();
                    if !pages.is_empty() {
                        let mut pos = 0usize;
                        while pos < n {
                            let abs = cur_off + pos as u64;
                            let pg = abs / 4096;
                            let in_pg = (abs % 4096) as usize;
                            let take = (n - pos).min(4096 - in_pg);
                            if let Some(&pfn) = pages.get(&pg) {
                                let src = unsafe { core::slice::from_raw_parts(p2v((pfn as u64) << 12) as *const u8, 4096) };
                                tmp[pos..pos + take].copy_from_slice(&src[in_pg..in_pg + take]);
                            }
                            pos += take;
                        }
                    }
                }
                buf.put(done, &tmp[..n])?;
                done += n;
            }
            return Ok(done);
        }

        // Fast zero-double-copy path: copy directly from cached `BlockBuf`s into `IoBuf`
        // without allocating/zeroing an intermediate 256 KiB staging buffer.
        static ZERO_PAGE: [u8; 4096] = [0u8; 4096];
        let bs = self.fs.block_size;
        let max_io_blks = ((256 * 1024) / bs).max(1) as u32;
        let mut miss_buf: Vec<u8> = Vec::new();
        let mut done = 0usize;

        while done < want {
            let cur = off + done as u64;
            let lblock = (cur / bs as u64) as u32;
            let in_blk = (cur % bs as u64) as usize;
            let rem = want - done;

            if in_blk == 0 && rem >= bs {
                let want_blks = (rem / bs).min(max_io_blks as usize) as u32;
                match self.resolve_run_from(flags, &i_block, lblock, want_blks)? {
                    Some((pblk, run)) if run > 1 => {
                        let nblks = run as usize;
                        // Grab Arc refs under lock, then copy directly to user outside lock
                        let mut cached: [Option<BlockBuf>; 64] = [const { None }; 64];
                        let n_check = nblks.min(64);
                        let all_hit = {
                            let c = self.fs.cache.lock();
                            let mut ok = true;
                            for i in 0..n_check {
                                if let Some(b) = c.map.get(&(pblk + i as u64)) {
                                    cached[i] = Some(b.clone());
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            ok
                        };
                        if all_hit {
                            for i in 0..n_check {
                                let b = cached[i].as_ref().unwrap();
                                buf.put(done, b)?;
                                done += bs;
                            }
                            continue;
                        }
                        // Cache miss: single contiguous NVMe read + cache insert + direct copy
                        let bytes = n_check * bs;
                        if miss_buf.len() < bytes {
                            miss_buf.resize(bytes, 0);
                        }
                        self.fs.read_bytes_raw(pblk * bs as u64, &mut miss_buf[..bytes])?;
                        self.fs.overlay_dirty_data(pblk, n_check, &mut miss_buf[..bytes]);
                        let mut bufs: Vec<BlockBuf> = Vec::with_capacity(n_check);
                        for i in 0..n_check {
                            bufs.push(BlockBuf::from_slice(&miss_buf[i * bs..(i + 1) * bs])?);
                        }
                        {
                            let mut c = self.fs.cache.lock();
                            for (i, b) in bufs.into_iter().enumerate() {
                                self.fs.cache_insert_locked(&mut c, pblk + i as u64, b);
                            }
                        }
                        buf.put(done, &miss_buf[..bytes])?;
                        done += bytes;
                        continue;
                    }
                    Some((pblk, _)) => {
                        let b = self.fs.read_block(pblk)?;
                        buf.put(done, &b)?;
                        done += bs;
                        continue;
                    }
                    None => {
                        let mut zrem = bs;
                        while zrem > 0 {
                            let step = zrem.min(ZERO_PAGE.len());
                            buf.put(done, &ZERO_PAGE[..step])?;
                            done += step;
                            zrem -= step;
                        }
                        continue;
                    }
                }
            }

            let take = rem.min(bs - in_blk);
            match self.resolve_block_from(flags, &i_block, lblock)? {
                Some(pblk) => {
                    let b = self.fs.read_block(pblk)?;
                    buf.put(done, &b[in_blk..in_blk + take])?;
                }
                None => {
                    let mut zrem = take;
                    while zrem > 0 {
                        let step = zrem.min(ZERO_PAGE.len());
                        buf.put(done, &ZERO_PAGE[..step])?;
                        done += step;
                        zrem -= step;
                    }
                    continue;
                }
            }
            done += take;
        }
        Ok(done)
    }

    fn write_at(&self, off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4WriteAt);
        if self.fs.read_only { return Err(EROFS); }
        if self.is_dir() { return Err(EISDIR); }
        let total = src.len();
        if total == 0 { return Ok(0); }

        let bs = self.fs.block_size;
        let max_io_blks = ((256 * 1024) / bs).max(1) as u32;
        let mut stack_buf = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
        let mut heap_chunk: Option<RawChunk> = if total > 4096 {
            Some(RawChunk::new(total.min(256 * 1024))?)
        } else {
            None
        };
        let kbuf: &mut [u8] = match heap_chunk.as_mut() {
            Some(rc) => rc.as_mut_slice(),
            None => unsafe { core::slice::from_raw_parts_mut(stack_buf.as_mut_ptr() as *mut u8, total) },
        };
        let mut written = 0usize;

        while written < total {
            let chunk_len = (total - written).min(kbuf.len());
            // Copy from user/kernel source BEFORE acquiring meta_lock
            src.get(written, &mut kbuf[..chunk_len])?;
            let chunk = &kbuf[..chunk_len];
            let chunk_off = off + written as u64;

            let _mg = self.fs.meta_lock.lock();
            let meta = self.fs.with_tx(|| {
                let mut meta = self.meta_copy();
                let mut pos = 0usize;
                while pos < chunk_len {
                    let cur_off = chunk_off + pos as u64;
                    let lblock = (cur_off / bs as u64) as u32;
                    let in_blk = (cur_off % bs as u64) as usize;
                    let rem = chunk_len - pos;

                    let want_blks = if in_blk == 0 && rem >= bs { (rem / bs).min(max_io_blks as usize) as u32 } else { 1 };
                    if let Some((pblk, run)) = self.resolve_run_from(meta.flags, &meta.i_block, lblock, want_blks)? {
                        if in_blk == 0 && rem >= bs {
                            let bytes = (run as usize) * bs;
                            self.fs.write_data_run(pblk, &chunk[pos..pos + bytes])?;
                            pos += bytes;
                        } else {
                            let take = rem.min(bs - in_blk);
                            let mut b = self.fs.read_block(pblk)?.to_vec();
                            b[in_blk..in_blk + take].copy_from_slice(&chunk[pos..pos + take]);
                            self.fs.write_data_block(pblk, &b)?;
                            pos += take;
                        }
                    } else {
                        // Count consecutive unallocated logical blocks covered by this chunk
                        let max_run = ((in_blk + rem + bs - 1) / bs).min(EXT4_MAX_INIT_EXTENT as usize) as u32;
                        let mut run_want = 1u32;
                        while run_want < max_run {
                            if self.resolve_block_from(meta.flags, &meta.i_block, lblock + run_want)?.is_some() {
                                break;
                            }
                            run_want += 1;
                        }
                        let (pblk, got) = self.fs.alloc_blocks(run_want)?;
                        let write_res: KResult<()> = (|| {
                            let mut bi = 0usize;
                            while bi < got as usize {
                                let cur_in = if bi == 0 { in_blk } else { 0 };
                                let cur_rem = chunk_len - pos;
                                if cur_in == 0 && cur_rem >= bs {
                                    let full_blks = (cur_rem / bs).min(got as usize - bi).min(max_io_blks as usize);
                                    let bytes = full_blks * bs;
                                    self.fs.write_data_run(pblk + bi as u64, &chunk[pos..pos + bytes])?;
                                    pos += bytes;
                                    bi += full_blks;
                                } else {
                                    let take = cur_rem.min(bs - cur_in);
                                    let mut b = vec![0u8; bs];
                                    b[cur_in..cur_in + take].copy_from_slice(&chunk[pos..pos + take]);
                                    self.fs.write_data_block(pblk + bi as u64, &b)?;
                                    pos += take;
                                    bi += 1;
                                }
                            }
                            self.insert_extent_locked(&mut meta, lblock, pblk, got as u16)
                        })();
                        if let Err(e) = write_res {
                            let _ = self.fs.free_blocks(pblk, got);
                            return Err(e);
                        }
                        meta.blocks += (got as u64) * self.fs.sectors_per_block();
                    }
                }

                let now = now_sec();
                let end_off = chunk_off + chunk_len as u64;
                if end_off > meta.size { meta.size = end_off; }
                meta.mtime = now;
                meta.ctime = now;
                self.fs.write_inode_disk(self.ino, &meta)?;
                Ok(meta)
            })?;
            *self.inner.lock() = meta;
            self.mark_dirty();
            self.sync_pages_write(chunk_off, chunk);
            drop(_mg);

            written += chunk_len;
        }
        Ok(written)
    }

    fn truncate(&self, len: u64) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        if self.is_dir() { return Err(EISDIR); }
        let _mg = self.fs.meta_lock.lock();
        let (meta, cleared_all, trimmed) = self.fs.with_tx(|| {
            let mut meta = self.meta_copy();
            let now = now_sec();

            if len == 0 {
                self.free_all_extents_locked(&mut meta)?;
                meta.size = 0;
                meta.mtime = now;
                meta.ctime = now;
                self.fs.write_inode_disk(self.ino, &meta)?;
                return Ok((meta, true, false));
            }

            let mut trimmed = false;
            if len < meta.size {
                let bs = self.fs.block_size as u64;
                // Zero tail of the new last partial block if allocated (`data=ordered`)
                let tail = (len % bs) as usize;
                if tail != 0 {
                    let last_lblk = (len / bs) as u32;
                    if let Some(pblk) = self.resolve_block_from(meta.flags, &meta.i_block, last_lblk)? {
                        let mut b = self.fs.read_block(pblk)?.to_vec();
                        b[tail..].fill(0);
                        self.fs.write_data_block(pblk, &b)?;
                    }
                }
                // Trim completely unused tail extents in depth-0 trees
                let keep_blks = len.div_ceil(bs) as u32;
                if (meta.flags & EXT4_EXTENTS_FL) != 0
                    && u16_le(&meta.i_block, 0) == EXT4_EH_MAGIC
                    && u16_le(&meta.i_block, 6) == 0
                {
                    let mut exts = parse_leaf_extents(&meta.i_block)?;
                    let mut kept = Vec::with_capacity(exts.len());
                    let mut freed_blks = 0u64;
                    for mut e in exts.drain(..) {
                        if e.ee_block >= keep_blks {
                            self.fs.free_blocks(e.ee_start, e.len())?;
                            freed_blks += e.len() as u64;
                        } else if e.ee_block + e.len() > keep_blks {
                            let new_l = keep_blks - e.ee_block;
                            let drop_l = e.len() - new_l;
                            self.fs.free_blocks(e.ee_start + new_l as u64, drop_l)?;
                            freed_blks += drop_l as u64;
                            e.ee_len_raw = if e.unwritten() { (new_l + 32768) as u16 } else { new_l as u16 };
                            kept.push(e);
                        } else {
                            kept.push(e);
                        }
                    }
                    if freed_blks > 0 {
                        write_leaf_extents(&mut meta.i_block, &kept, 4);
                        meta.blocks = meta.blocks.saturating_sub(freed_blks * self.fs.sectors_per_block());
                    }
                }
                trimmed = true;
            }

            meta.size = len;
            meta.mtime = now;
            meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &meta)?;
            Ok((meta, false, trimmed))
        })?;
        *self.inner.lock() = meta;
        self.mark_dirty();
        if cleared_all {
            self.clear_all_pages();
        } else if trimmed {
            self.trim_pages_to(len);
        }
        Ok(())
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        let _ps = crate::prof::span(crate::prof::P::Ext4GetPage);
        if let Some(&pfn) = self.pages.lock().get(&idx) {
            frame::get(pfn);
            return Ok(pfn);
        }
        let pfn = if self.fs.block_size == 4096 {
            let (size, flags, i_block) = {
                let m = self.inner.lock();
                (m.size, m.flags, m.i_block)
            };
            let byte_off = idx * 4096;
            if byte_off >= size {
                frame::alloc_zeroed().ok_or(ENOMEM)?
            } else {
                let valid = ((size - byte_off) as usize).min(4096);
                let lblock = idx as u32;
                let file_blks = size.div_ceil(4096) as u32;
                let want_ra = (file_blks.saturating_sub(lblock)).min(READAHEAD_PAGES).max(1);
                match self.resolve_run_from(flags, &i_block, lblock, want_ra)? {
                    Some((pblk, run)) => {
                        // Fast path: check block cache / dirty_data for target block first
                        let cached = {
                            let tx = self.fs.tx.lock();
                            tx.dirty_data.get(&pblk).cloned()
                        }.or_else(|| self.fs.cache.lock().map.get(&pblk).cloned());
                        let pfn = if valid == 4096 {
                            frame::alloc_page().ok_or(ENOMEM)?
                        } else {
                            frame::alloc_zeroed().ok_or(ENOMEM)?
                        };
                        let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
                        if let Some(blk) = cached {
                            dst[..valid].copy_from_slice(&blk[..valid]);
                        } else if run > 1 {
                            // Cold demand-paging miss: read up to 256 KiB contiguous extent in one NVMe op,
                            // using uninitialized RawChunk (skips 256 KiB zero-fill) and preparing BlockBufs
                            // OUTSIDE cache SpinLock so all CPUs scale cleanly.
                            let nblks = run as usize;
                            let mut ra_chunk = match RawChunk::new(nblks * 4096) {
                                Ok(rc) => rc,
                                Err(e) => {
                                    frame::free_pages(pfn, 0);
                                    return Err(e);
                                }
                            };
                            let ra_buf = ra_chunk.as_mut_slice();
                            if let Err(e) = self.fs.read_bytes_raw(pblk * 4096, ra_buf) {
                                frame::free_pages(pfn, 0);
                                return Err(e);
                            }
                            self.fs.overlay_dirty_data(pblk, nblks, ra_buf);
                            dst[..valid].copy_from_slice(&ra_buf[..valid]);
                            let mut bufs: Vec<(u64, BlockBuf)> = Vec::with_capacity(nblks);
                            for i in 0..nblks {
                                if let Ok(bb) = BlockBuf::from_slice(&ra_buf[i * 4096..(i + 1) * 4096]) {
                                    bufs.push((pblk + i as u64, bb));
                                }
                            }
                            let mut c = self.fs.cache.lock();
                            for (b, bb) in bufs {
                                if !c.map.contains_key(&b) {
                                    self.fs.cache_insert_locked(&mut c, b, bb);
                                }
                            }
                        } else {
                            let blk = match self.fs.read_block(pblk) {
                                Ok(b) => b,
                                Err(e) => {
                                    frame::free_pages(pfn, 0);
                                    return Err(e);
                                }
                            };
                            dst[..valid].copy_from_slice(&blk[..valid]);
                        }
                        pfn
                    }
                    None => frame::alloc_zeroed().ok_or(ENOMEM)?,
                }
            }
        } else {
            let pfn = frame::alloc_zeroed().ok_or(ENOMEM)?;
            let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
            if let Err(e) = self.read_slice(idx * 4096, dst) {
                frame::free_pages(pfn, 0);
                return Err(e);
            }
            pfn
        };
        let mut pages = self.pages.lock();
        if let Some(&existing) = pages.get(&idx) {
            frame::free_pages(pfn, 0);
            frame::get(existing);
            return Ok(existing);
        }
        pages.insert(idx, pfn);
        frame::get(pfn); // caller ref + cache ref
        Ok(pfn)
    }

    fn writeback_pages(&self, pages: &[(u64, usize)]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Writeback);
        if self.fs.read_only || pages.is_empty() { return Ok(()); }
        let file_size = self.meta_copy().size;
        if file_size == 0 { return Ok(()); }

        let mut sorted: Vec<(u64, usize)> = pages.to_vec();
        sorted.sort_unstable_by_key(|&(idx, _)| idx);
        sorted.dedup_by_key(|p| p.0);

        // Coalesce consecutive dirty pages into <=256 KiB writes (clips cleanly to file_size)
        let mut i = 0usize;
        let mut buf = Vec::with_capacity(256 * 1024);
        while i < sorted.len() {
            let start_idx = sorted[i].0;
            let start_off = start_idx.saturating_mul(4096);
            if start_off >= file_size { break; }

            buf.clear();
            let mut cur_idx = start_idx;
            while i < sorted.len() && sorted[i].0 == cur_idx && buf.len() < 256 * 1024 {
                let page_off = cur_idx.saturating_mul(4096);
                if page_off >= file_size { break; }
                let take = ((file_size - page_off) as usize).min(4096);
                let src = unsafe { core::slice::from_raw_parts(p2v((sorted[i].1 as u64) << 12) as *const u8, take) };
                buf.extend_from_slice(src);
                cur_idx += 1;
                i += 1;
            }
            if !buf.is_empty() {
                self.write_at(start_off, &IoSrc::K(&buf), None)?;
            }
        }
        Ok(())
    }

    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Lookup);
        if !self.is_dir() { return Err(ENOTDIR); }
        if let Some(&cached) = self.dentries.lock().get(name) {
            return match cached {
                Some(ino) => Ok(self.fs.load_inode(ino)? as Arc<dyn Inode>),
                None => Err(ENOENT),
            };
        }
        let found = self.find_dir_entry(name)?.map(|(ino, _, _, _)| ino);
        self.dentry_set(name, found);
        match found {
            Some(ino) => Ok(self.fs.load_inode(ino)? as Arc<dyn Inode>),
            None => Err(ENOENT),
        }
    }

    fn create(&self, name: &[u8], mode: u32, _rdev: u64) -> KResult<Arc<dyn Inode>> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Create);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." {
            return Err(EINVAL);
        }
        let kind = match mode & S_IFMT {
            0 => S_IFREG,
            S_IFREG => S_IFREG,
            S_IFDIR => S_IFDIR,
            _ => return Err(EOPNOTSUPP),
        };
        let is_dir = kind == S_IFDIR;
        let full_mode = kind | (mode & 0o7777);

        let _mg = self.fs.meta_lock.lock();
        let (child_ino, child_meta, parent_meta) = self.fs.with_tx(|| {
            if self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }

            let child_ino = self.fs.alloc_inode(is_dir)?;
            let now = now_sec();
            let (uid, gid) = current_owner();
            let mut child_meta = InodeMeta {
                mode: full_mode,
                uid,
                gid,
                nlink: if is_dir { 2 } else { 1 },
                size: 0,
                blocks: 0,
                flags: EXT4_EXTENTS_FL,
                atime: now,
                mtime: now,
                ctime: now,
                i_block: [0u8; 60],
            };
            init_empty_extent_root(&mut child_meta.i_block);

            let mut alloc_dir_blk = None;
            if is_dir {
                let bs = self.fs.block_size;
                let (dir_blk, _) = match self.fs.alloc_blocks(1) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = self.fs.free_inode(child_ino, true);
                        return Err(e);
                    }
                };
                alloc_dir_blk = Some(dir_blk);
                let mut dbuf = vec![0u8; bs];
                // `.` entry
                put_u32(&mut dbuf, 0, child_ino);
                put_u16(&mut dbuf, 4, 12);
                dbuf[6] = 1;
                dbuf[7] = EXT4_FT_DIR;
                dbuf[8] = b'.';
                // `..` entry
                put_u32(&mut dbuf, 12, self.ino);
                put_u16(&mut dbuf, 16, (bs - 12) as u16);
                dbuf[18] = 2;
                dbuf[19] = EXT4_FT_DIR;
                dbuf[20] = b'.';
                dbuf[21] = b'.';
                if let Err(e) = self.fs.write_block(dir_blk, &dbuf) {
                    let _ = self.fs.free_blocks(dir_blk, 1);
                    let _ = self.fs.free_inode(child_ino, true);
                    return Err(e);
                }
                let exts = [Extent { ee_block: 0, ee_len_raw: 1, ee_start: dir_blk }];
                write_leaf_extents(&mut child_meta.i_block, &exts, 4);
                child_meta.size = bs as u64;
                child_meta.blocks = self.fs.sectors_per_block();
            }

            if let Err(e) = self.fs.write_inode_disk(child_ino, &child_meta) {
                if let Some(b) = alloc_dir_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, is_dir);
                return Err(e);
            }

            let mut parent_meta = self.meta_copy();
            let ftype = if is_dir { EXT4_FT_DIR } else { EXT4_FT_REG_FILE };
            if let Err(e) = self.dir_add_entry_locked(&mut parent_meta, child_ino, name, ftype) {
                if let Some(b) = alloc_dir_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, is_dir);
                return Err(e);
            }
            if is_dir {
                parent_meta.nlink = parent_meta.nlink.saturating_add(1);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;
            Ok((child_ino, child_meta, parent_meta))
        })?;
        *self.inner.lock() = parent_meta;
        self.dentry_set(name, Some(child_ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);

        let child = Arc::new(Ext4Inode {
            fs: self.fs.clone(),
            ino: child_ino,
            inner: SpinLock::new(child_meta),
            pages: SpinLock::new(BTreeMap::new()),
            dentries: SpinLock::new(BTreeMap::new()),
            dirty_gen: AtomicU64::new(g),
        });
        self.fs.inodes.lock().insert(child_ino, child.clone());
        Ok(child as Arc<dyn Inode>)
    }

    fn symlink(&self, name: &[u8], target: &[u8]) -> KResult<Arc<dyn Inode>> {
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." || target.is_empty() {
            return Err(EINVAL);
        }

        let _mg = self.fs.meta_lock.lock();
        let (child_ino, child_meta, parent_meta) = self.fs.with_tx(|| {
            if self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }
            let child_ino = self.fs.alloc_inode(false)?;
            let now = now_sec();
            let (uid, gid) = current_owner();
            let mut child_meta = InodeMeta {
                mode: S_IFLNK | 0o777,
                uid,
                gid,
                nlink: 1,
                size: target.len() as u64,
                blocks: 0,
                flags: 0,
                atime: now,
                mtime: now,
                ctime: now,
                i_block: [0u8; 60],
            };

            let mut alloc_blk = None;
            if target.len() <= 60 {
                child_meta.i_block[..target.len()].copy_from_slice(target);
            } else {
                let bs = self.fs.block_size;
                if target.len() > bs {
                    let _ = self.fs.free_inode(child_ino, false);
                    return Err(ENAMETOOLONG);
                }
                let (blk, _) = match self.fs.alloc_blocks(1) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = self.fs.free_inode(child_ino, false);
                        return Err(e);
                    }
                };
                alloc_blk = Some(blk);
                let mut buf = vec![0u8; bs];
                buf[..target.len()].copy_from_slice(target);
                if let Err(e) = self.fs.write_block(blk, &buf) {
                    let _ = self.fs.free_blocks(blk, 1);
                    let _ = self.fs.free_inode(child_ino, false);
                    return Err(e);
                }
                child_meta.flags = EXT4_EXTENTS_FL;
                let exts = [Extent { ee_block: 0, ee_len_raw: 1, ee_start: blk }];
                write_leaf_extents(&mut child_meta.i_block, &exts, 4);
                child_meta.blocks = self.fs.sectors_per_block();
            }

            if let Err(e) = self.fs.write_inode_disk(child_ino, &child_meta) {
                if let Some(b) = alloc_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, false);
                return Err(e);
            }

            let mut parent_meta = self.meta_copy();
            if let Err(e) = self.dir_add_entry_locked(&mut parent_meta, child_ino, name, EXT4_FT_SYMLINK) {
                if let Some(b) = alloc_blk { let _ = self.fs.free_blocks(b, 1); }
                let _ = self.fs.free_inode(child_ino, false);
                return Err(e);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;
            Ok((child_ino, child_meta, parent_meta))
        })?;
        *self.inner.lock() = parent_meta;
        self.dentry_set(name, Some(child_ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);

        let child = Arc::new(Ext4Inode {
            fs: self.fs.clone(),
            ino: child_ino,
            inner: SpinLock::new(child_meta),
            pages: SpinLock::new(BTreeMap::new()),
            dentries: SpinLock::new(BTreeMap::new()),
            dirty_gen: AtomicU64::new(g),
        });
        self.fs.inodes.lock().insert(child_ino, child.clone());
        Ok(child as Arc<dyn Inode>)
    }

    fn unlink(&self, name: &[u8], dir: bool) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Unlink);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name == b"." || name == b".." { return Err(EINVAL); }

        let _mg = self.fs.meta_lock.lock();
        let (parent_meta, child, child_meta, unlinked) = self.fs.with_tx(|| {
            let Some((child_ino, pblk, entry_off, prev_off)) = self.find_dir_entry(name)? else {
                return Err(ENOENT);
            };
            let child = self.fs.load_inode(child_ino)?;
            let child_is_dir = child.is_dir();
            if dir && !child_is_dir { return Err(ENOTDIR); }
            if !dir && child_is_dir { return Err(EISDIR); }
            if dir && !child.scan_dir()?.is_empty() {
                return Err(ENOTEMPTY);
            }

            // Remove directory entry from `pblk`
            self.dir_remove_entry_at(pblk, entry_off, prev_off)?;

            let now = now_sec();
            let mut parent_meta = self.meta_copy();
            parent_meta.flags &= !EXT4_INDEX_FL;
            if dir {
                parent_meta.nlink = parent_meta.nlink.saturating_sub(1);
            }
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;

            // Update child link count and reclaim extents + inode if nlink drops to 0
            let mut child_meta = child.meta_copy();
            child_meta.nlink = if dir { 0 } else { child_meta.nlink.saturating_sub(1) };
            let unlinked = child_meta.nlink == 0;
            if unlinked {
                if child_meta.blocks > 0 {
                    child.free_all_extents_locked(&mut child_meta)?;
                }
                child_meta.size = 0;
                self.fs.free_inode(child_ino, dir)?;
            } else {
                child_meta.ctime = now;
                self.fs.write_inode_disk(child_ino, &child_meta)?;
            }
            Ok((parent_meta, child, child_meta, unlinked))
        })?;
        *self.inner.lock() = parent_meta;
        *child.inner.lock() = child_meta;
        self.dentry_set(name, None);
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
        child.dirty_gen.store(g, Ordering::Release);
        if unlinked {
            child.clear_all_pages();
            child.dentries.lock().clear();
        }
        Ok(())
    }

    fn link(&self, name: &[u8], target: &Arc<dyn Inode>) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') || name == b"." || name == b".." {
            return Err(EINVAL);
        }
        let tgt = target.as_any().downcast_ref::<Ext4Inode>().ok_or(EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &tgt.fs) { return Err(EXDEV); }
        if tgt.is_dir() { return Err(EPERM); }

        let _mg = self.fs.meta_lock.lock();
        let (parent_meta, tgt_meta) = self.fs.with_tx(|| {
            if self.find_dir_entry(name)?.is_some() {
                return Err(EEXIST);
            }
            let mut tgt_meta = tgt.meta_copy();
            if tgt_meta.nlink == 0 { return Err(ENOENT); }
            let ftype = mode_to_ft(tgt_meta.mode);
            let now = now_sec();

            let mut parent_meta = self.meta_copy();
            self.dir_add_entry_locked(&mut parent_meta, tgt.ino, name, ftype)?;
            parent_meta.mtime = now;
            parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &parent_meta)?;

            tgt_meta.nlink = tgt_meta.nlink.saturating_add(1);
            tgt_meta.ctime = now;
            self.fs.write_inode_disk(tgt.ino, &tgt_meta)?;
            Ok((parent_meta, tgt_meta))
        })?;
        *self.inner.lock() = parent_meta;
        *tgt.inner.lock() = tgt_meta;
        self.dentry_set(name, Some(tgt.ino));
        let g = self.fs.next_dirty_gen();
        self.dirty_gen.store(g, Ordering::Release);
        tgt.dirty_gen.store(g, Ordering::Release);
        Ok(())
    }

    fn rename(&self, old: &[u8], newdir: &Arc<dyn Inode>, new: &[u8]) -> KResult<()> {
        let _ps = crate::prof::span(crate::prof::P::Ext4Rename);
        if self.fs.read_only { return Err(EROFS); }
        if !self.is_dir() { return Err(ENOTDIR); }
        if old.is_empty() || old.len() > 255 || old.contains(&b'/') || old == b"." || old == b".."
            || new.is_empty() || new.len() > 255 || new.contains(&b'/') || new == b"." || new == b".."
        {
            return Err(EINVAL);
        }
        let nd = newdir.as_any().downcast_ref::<Ext4Inode>().ok_or(EXDEV)?;
        if !Arc::ptr_eq(&self.fs, &nd.fs) { return Err(EXDEV); }
        if !nd.is_dir() { return Err(ENOTDIR); }
        let same_dir = self.ino == nd.ino;

        let _mg = self.fs.meta_lock.lock();
        let res = self.fs.with_tx(|| {
            let Some((src_ino, _, _, _)) = self.find_dir_entry(old)? else {
                return Err(ENOENT);
            };
            if same_dir && old == new {
                return Ok(None);
            }
            let src = self.fs.load_inode(src_ino)?;
            let mut src_meta = src.meta_copy();
            let src_is_dir = (src_meta.mode & S_IFMT) == S_IFDIR;
            let src_ftype = mode_to_ft(src_meta.mode);

            // Prevent moving a directory into itself or a descendant
            if src_is_dir && !same_dir {
                let mut cur_ino = nd.ino;
                for _ in 0..256 {
                    if cur_ino == src_ino { return Err(EINVAL); }
                    if cur_ino == 2 { break; }
                    let cur = self.fs.load_inode(cur_ino)?;
                    let Some((p_ino, _, _, _)) = cur.find_dir_entry(b"..")? else { break; };
                    if p_ino == cur_ino { break; }
                    cur_ino = p_ino;
                }
            }

            let existing = nd.find_dir_entry(new)?;
            let mut dst_info: Option<(Arc<Ext4Inode>, InodeMeta, bool, bool)> = None;
            if let Some((dst_ino, _, _, _)) = existing {
                if dst_ino == src_ino {
                    return Ok(None); // POSIX: renaming two links to same inode is a no-op
                }
                let dst = self.fs.load_inode(dst_ino)?;
                let dst_meta = dst.meta_copy();
                let dst_is_dir = (dst_meta.mode & S_IFMT) == S_IFDIR;
                if src_is_dir && !dst_is_dir { return Err(ENOTDIR); }
                if !src_is_dir && dst_is_dir { return Err(EISDIR); }
                if dst_is_dir && !dst.scan_dir()?.is_empty() { return Err(ENOTEMPTY); }
                dst_info = Some((dst, dst_meta, dst_is_dir, false));
            }

            let now = now_sec();
            let mut old_parent_meta = self.meta_copy();
            let mut new_parent_meta = if same_dir { None } else { Some(nd.meta_copy()) };

            // 1. Install `new` -> `src_ino` in `nd`
            if let Some((_, dst_pblk, dst_off, _)) = existing {
                // Overwrite existing target dirent in place (atomic, no block alloc needed)
                let mut b = self.fs.read_block(dst_pblk)?.to_vec();
                put_u32(&mut b, dst_off, src_ino);
                b[dst_off + 7] = src_ftype;
                self.fs.write_block(dst_pblk, &b)?;
                if let Some(ref mut npm) = new_parent_meta {
                    npm.flags &= !EXT4_INDEX_FL;
                } else {
                    old_parent_meta.flags &= !EXT4_INDEX_FL;
                }
            } else if let Some(ref mut npm) = new_parent_meta {
                nd.dir_add_entry_locked(npm, src_ino, new, src_ftype)?;
            } else {
                self.dir_add_entry_locked(&mut old_parent_meta, src_ino, new, src_ftype)?;
            }

            // 2. Remove `old` from `self` using up-to-date metadata snapshot
            let Some((_, rm_pblk, rm_off, rm_prev)) = self.find_dir_entry_from(&old_parent_meta, old)? else {
                return Err(EIO);
            };
            self.dir_remove_entry_at(rm_pblk, rm_off, rm_prev)?;
            old_parent_meta.flags &= !EXT4_INDEX_FL;

            // 3. If moving a directory across parents, update its `..` entry
            if src_is_dir && !same_dir {
                if let Some((_, dd_pblk, dd_off, _)) = src.find_dir_entry_from(&src_meta, b"..")? {
                    let mut b = self.fs.read_block(dd_pblk)?.to_vec();
                    put_u32(&mut b, dd_off, nd.ino);
                    self.fs.write_block(dd_pblk, &b)?;
                }
            }

            // 4. Update parent nlinks and timestamps
            if src_is_dir {
                if let Some(ref mut npm) = new_parent_meta {
                    old_parent_meta.nlink = old_parent_meta.nlink.saturating_sub(1);
                    if existing.is_none() {
                        npm.nlink = npm.nlink.saturating_add(1);
                    }
                } else if existing.is_some() {
                    old_parent_meta.nlink = old_parent_meta.nlink.saturating_sub(1);
                }
            }
            old_parent_meta.mtime = now;
            old_parent_meta.ctime = now;
            self.fs.write_inode_disk(self.ino, &old_parent_meta)?;
            if let Some(ref mut npm) = new_parent_meta {
                npm.mtime = now;
                npm.ctime = now;
                self.fs.write_inode_disk(nd.ino, npm)?;
            }

            src_meta.ctime = now;
            self.fs.write_inode_disk(src_ino, &src_meta)?;

            // 5. Decrement / reclaim replaced destination inode if any
            if let Some((ref dst, ref mut dst_meta, dst_is_dir, ref mut unlinked)) = dst_info {
                dst_meta.nlink = if dst_is_dir { 0 } else { dst_meta.nlink.saturating_sub(1) };
                *unlinked = dst_meta.nlink == 0;
                if *unlinked {
                    if dst_meta.blocks > 0 {
                        dst.free_all_extents_locked(dst_meta)?;
                    }
                    dst_meta.size = 0;
                    self.fs.free_inode(dst.ino, dst_is_dir)?;
                } else {
                    dst_meta.ctime = now;
                    self.fs.write_inode_disk(dst.ino, dst_meta)?;
                }
            }

            Ok(Some((old_parent_meta, new_parent_meta, src, src_meta, dst_info)))
        })?;

        if let Some((old_parent_meta, new_parent_meta, src, src_meta, dst_info)) = res {
            let src_ino = src.ino;
            let src_is_dir = (src_meta.mode & S_IFMT) == S_IFDIR;
            *self.inner.lock() = old_parent_meta;
            if let Some(npm) = new_parent_meta {
                *nd.inner.lock() = npm;
            }
            *src.inner.lock() = src_meta;
            self.dentry_set(old, None);
            nd.dentry_set(new, Some(src_ino));
            if src_is_dir && !same_dir {
                src.dentry_remove(b"..");
            }
            let g = self.fs.next_dirty_gen();
            self.dirty_gen.store(g, Ordering::Release);
            nd.dirty_gen.store(g, Ordering::Release);
            src.dirty_gen.store(g, Ordering::Release);
            if let Some((dst, dst_meta, _, unlinked)) = dst_info {
                *dst.inner.lock() = dst_meta;
                dst.dirty_gen.store(g, Ordering::Release);
                if unlinked {
                    dst.clear_all_pages();
                    dst.dentries.lock().clear();
                }
            }
        }
        Ok(())
    }

    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if !self.is_dir() { return Err(ENOTDIR); }
        let entries = self.scan_dir()?;
        let idx = pos as usize;
        if idx >= entries.len() {
            Ok(None)
        } else {
            let e = entries.into_iter().nth(idx).unwrap();
            Ok(Some((e, pos + 1)))
        }
    }

    fn readlink(&self) -> KResult<Vec<u8>> {
        let m = self.meta_copy();
        if (m.mode & S_IFMT) != S_IFLNK { return Err(EINVAL); }
        if m.blocks == 0 && m.size <= 60 {
            Ok(m.i_block[..m.size as usize].to_vec())
        } else {
            let mut out = vec![0u8; m.size as usize];
            let n = self.read_slice(0, &mut out)?;
            out.truncate(n);
            Ok(out)
        }
    }

    fn set_mode(&self, mode: u32) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            m.mode = (m.mode & S_IFMT) | (mode & 0o7777);
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn set_owner(&self, uid: u32, gid: u32) -> KResult<()> {
        if self.fs.read_only { return Err(EROFS); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            if uid != u32::MAX { m.uid = uid; }
            if gid != u32::MAX { m.gid = gid; }
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn set_times(&self, atime: Option<(i64, i64)>, mtime: Option<(i64, i64)>) -> KResult<()> {
        if self.fs.read_only { return Ok(()); }
        let _mg = self.fs.meta_lock.lock();
        let m = self.fs.with_tx(|| {
            let mut m = self.meta_copy();
            if let Some((s, _)) = atime { m.atime = s; }
            if let Some((s, _)) = mtime { m.mtime = s; }
            m.ctime = now_sec();
            self.fs.write_inode_disk(self.ino, &m)?;
            Ok(m)
        })?;
        *self.inner.lock() = m;
        self.mark_dirty();
        Ok(())
    }

    fn sync(&self) -> KResult<()> {
        if self.fs.read_only { return Ok(()); }
        let need = self.dirty_gen.load(Ordering::Acquire);
        if need <= self.fs.synced_gen.load(Ordering::Acquire) {
            return Ok(());
        }
        let _mg = self.fs.meta_lock.lock();
        if need <= self.fs.synced_gen.load(Ordering::Acquire) {
            return Ok(());
        }
        let target = self.fs.dirty_gen.load(Ordering::Acquire);
        let (committed, _flushed_data) = self.fs.flush_pending_locked(false)?;
        if !committed {
            self.fs.dev.flush()?;
        }
        self.fs.synced_gen.fetch_max(target, Ordering::Release);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any { self }
}

/// Mount an `ext4` filesystem backed by `dev` and return its root directory inode.
pub fn mount(dev: Arc<dyn BlockDevice>) -> KResult<Arc<dyn Inode>> {
    let mut sb = [0u8; 1024];
    let bs_dev = dev.block_size() as u64;
    let lba = 1024 / bs_dev;
    let off = (1024 % bs_dev) as usize;
    let nsec = ((off + 1024 + bs_dev as usize - 1) / bs_dev as usize).max(1);
    let mut tmp = vec![0u8; nsec * bs_dev as usize];
    dev.read_blocks(lba, &mut tmp)?;
    sb.copy_from_slice(&tmp[off..off + 1024]);

    if u16_le(&sb, 56) != EXT4_SUPER_MAGIC {
        return Err(EINVAL);
    }
    let inodes_count = u32_le(&sb, 0);
    let blocks_lo = u32_le(&sb, 4) as u64;
    let first_data_block = u32_le(&sb, 20);
    let log_bs = u32_le(&sb, 24);
    if log_bs > 6 { return Err(EINVAL); }
    let block_size = 1024usize << log_bs;
    let blocks_per_group = u32_le(&sb, 32);
    let inodes_per_group = u32_le(&sb, 40);
    if blocks_per_group == 0 || inodes_per_group == 0 || inodes_count == 0 {
        return Err(EINVAL);
    }
    let rev = u32_le(&sb, 76);
    let first_ino = if rev >= 1 { u32_le(&sb, 84).max(11) } else { 11 };
    let inode_size = if rev >= 1 { (u16_le(&sb, 88) as usize).max(128) } else { 128 };
    let compat = u32_le(&sb, 92);
    let incompat = u32_le(&sb, 96);
    let ro_compat = u32_le(&sb, 100);
    let has_journal = (compat & EXT4_COMPAT_HAS_JOURNAL) != 0;
    let journal_inum = if has_journal { u32_le(&sb, 224) } else { 0 };
    let is_64bit = (incompat & EXT4_INCOMPAT_64BIT) != 0;
    let blocks_hi = if is_64bit { u32_le(&sb, 336) as u64 } else { 0 };
    let blocks_count = blocks_lo | (blocks_hi << 32);
    if blocks_count <= first_data_block as u64 { return Err(EINVAL); }
    let num_groups = (blocks_count - first_data_block as u64).div_ceil(blocks_per_group as u64) as u32;

    let raw_desc_sz = if is_64bit { u16_le(&sb, 254) as usize } else { 32 };
    let desc_size = if raw_desc_sz >= 32 { raw_desc_sz } else { 32 };
    let gdt_block = if block_size == 1024 { 2 } else { 1 };

    let extra_isize = if (ro_compat & EXT4_RO_COMPAT_EXTRA_ISIZE) != 0 && inode_size > 128 {
        let min_es = u16_le(&sb, 348);
        let want_es = u16_le(&sb, 350);
        want_es.max(min_es).min((inode_size - 128) as u16)
    } else {
        0
    };

    let dev_ro = !dev.writable(0, dev.num_blocks());
    if dev_ro { crate::println!("ext4: {} is read-only (no write grant); mounting read-only", dev.name()) }
    let csum_ro = (ro_compat & EXT4_RO_COMPAT_METADATA_CSUM) != 0;
    let needs_recover = (incompat & EXT4_INCOMPAT_RECOVER) != 0;

    let total_pages = frame::npages();
    let cache_max_blocks = if total_pages >= 1_048_576 {
        131_072 // 512 MiB block cache on >= 4 GiB RAM
    } else if total_pages >= 524_288 {
        65_536 // 256 MiB block cache on >= 2 GiB RAM
    } else if total_pages >= 131_072 {
        16_384 // 64 MiB block cache on >= 512 MiB RAM
    } else {
        2_048  // 8 MiB block cache on small VMs
    };

    let mut fs_inner = Ext4Fs {
        dev: dev.clone(),
        dev_id: fs::alloc_ino(),
        block_size,
        blocks_count,
        inodes_count,
        first_data_block,
        first_ino,
        blocks_per_group,
        inodes_per_group,
        num_groups,
        inode_size,
        extra_isize,
        desc_size,
        is_64bit,
        read_only: dev_ro || csum_ro,
        journaled: false,
        gdt_block,
        next_alloc_group: AtomicU32::new(0),
        next_alloc_inode_group: AtomicU32::new(0),
        dirty_gen: AtomicU64::new(1),
        synced_gen: AtomicU64::new(1),
        recover_set: AtomicBool::new(needs_recover),
        meta_lock: SleepMutex::new(()),
        journal: SleepMutex::new(None),
        tx: SpinLock::new(TxState::default()),
        cache: SpinLock::new(BlockCache::default()),
        cache_max_blocks,
        inodes: SpinLock::new(BTreeMap::new()),
    };

    if !fs_inner.read_only && has_journal && journal_inum != 0 {
        match fs_inner.collect_inode_extents(journal_inum)
            .and_then(|exts| jbd2::Journal::open_and_recover(dev.clone(), block_size, exts))
        {
            Ok((j, txs, blks)) => {
                if txs > 0 || needs_recover {
                    {
                        let mut c = fs_inner.cache.lock();
                        c.map.clear();
                        c.fifo.clear();
                    }
                    let _ = fs_inner.set_incompat_recover(false);
                    fs_inner.recover_set.store(false, Ordering::Relaxed);
                }
                if txs > 0 {
                    crate::println!("ext4: {} jbd2 recovered {} tx(s) ({} blocks)", dev.name(), txs, blks);
                } else {
                    crate::println!("ext4: {} jbd2 journal enabled (data=ordered)", dev.name());
                }
                *fs_inner.journal.lock() = Some(j);
                fs_inner.journaled = true;
            }
            Err(e) => {
                crate::println!("ext4: {} journal unsupported/corrupt ({:?}); mounting read-only", dev.name(), e);
                fs_inner.read_only = true;
            }
        }
    } else if needs_recover {
        fs_inner.read_only = true;
    }

    if fs_inner.read_only && !dev_ro {
        crate::println!(
            "ext4: mounting {} read-only (ro_compat={:#x}, incompat={:#x}; format with -O ^metadata_csum for R/W)",
            dev.name(), ro_compat, incompat
        );
    }

    let fs = Arc::new(fs_inner);
    if !fs.read_only && fs.journal.lock().is_some() {
        MOUNTED_EXT4.lock().push(Arc::downgrade(&fs));
    }
    let root = fs.load_inode(2)?;
    Ok(root as Arc<dyn Inode>)
}
