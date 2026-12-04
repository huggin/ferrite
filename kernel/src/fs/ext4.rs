//! Minimal modern extent-only `ext4` filesystem driver (read-only + `mmap`/`execve`).
//!
//! Designed without legacy `buffer_head` layers or `ext2` indirect-block cruft:
//! - Superblock (`offset 1024`, magic `0xEF53`), 32/64-byte Block Group Descriptors.
//! - 64-bit Extent Tree binary-search traversal (`eh_magic == 0xF30A`, depth 0..5),
//!   handling sparse holes and unwritten extents (`ee_len > 32768`), plus direct-block
//!   fallback for small non-extent inodes.
//! - Linear & HTree directory scanning (`ext4_dir_entry_2`), fast inline & block symlinks.
//! - Bounded per-mount block cache + `get_page()` support so ELF binaries and libraries
//!   can be `mmap()`'d and executed directly off NVMe or USB disks.
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use crate::blk::BlockDevice;
use crate::errno::*;
use crate::fs::{self, DirEntry, File, Inode, IoBuf, Stat, DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK, DT_UNKNOWN, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use crate::mm::{frame, p2v};
use crate::sync::SpinLock;

const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
const EXT4_EH_MAGIC: u16 = 0xF30A;
const EXT4_INCOMPAT_64BIT: u32 = 0x0080;
const CACHE_MAX_BLOCKS: usize = 512; // 2 MiB at 4 KiB blocks

#[inline]
fn u16_le(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
#[inline]
fn u32_le(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

struct Ext4Fs {
    dev: Arc<dyn BlockDevice>,
    dev_id: u64,
    block_size: usize,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    desc_size: usize,
    is_64bit: bool,
    gdt_block: u64,
    cache: SpinLock<BTreeMap<u64, Arc<[u8]>>>,
    inodes: SpinLock<BTreeMap<u32, Arc<Ext4Inode>>>,
}

impl Ext4Fs {
    fn read_bytes_raw(&self, byte_off: u64, dst: &mut [u8]) -> KResult<()> {
        let bs = self.dev.block_size() as u64;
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

    fn read_block(&self, blk: u64) -> KResult<Arc<[u8]>> {
        if let Some(b) = self.cache.lock().get(&blk) {
            return Ok(b.clone());
        }
        let mut buf = vec![0u8; self.block_size];
        self.read_bytes_raw(blk * self.block_size as u64, &mut buf)?;
        let arc: Arc<[u8]> = Arc::from(buf);
        let mut c = self.cache.lock();
        if c.len() >= CACHE_MAX_BLOCKS {
            if let Some(&first) = c.keys().next() {
                c.remove(&first);
            }
        }
        c.insert(blk, arc.clone());
        Ok(arc)
    }

    fn inode_table_block(&self, group: u32) -> KResult<u64> {
        let byte_off = self.gdt_block * self.block_size as u64 + (group as u64) * (self.desc_size as u64);
        let blk = byte_off / self.block_size as u64;
        let off = (byte_off % self.block_size as u64) as usize;
        let b = self.read_block(blk)?;
        let lo = u32_le(&b, off + 8) as u64;
        let hi = if self.is_64bit && self.desc_size >= 64 {
            u32_le(&b, off + 40) as u64
        } else {
            0
        };
        Ok(lo | (hi << 32))
    }

    fn load_inode(self: &Arc<Self>, ino: u32) -> KResult<Arc<Ext4Inode>> {
        if ino == 0 { return Err(ENOENT); }
        if let Some(cached) = self.inodes.lock().get(&ino) {
            return Ok(cached.clone());
        }
        let group = (ino - 1) / self.inodes_per_group;
        let idx = ((ino - 1) % self.inodes_per_group) as u64;
        let tbl_blk = self.inode_table_block(group)?;
        let byte_off = tbl_blk * self.block_size as u64 + idx * self.inode_size as u64;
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
            pages: SpinLock::new(BTreeMap::new()),
        });
        self.inodes.lock().insert(ino, node.clone());
        Ok(node)
    }
}

struct Ext4Inode {
    fs: Arc<Ext4Fs>,
    ino: u32,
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
    pages: SpinLock<BTreeMap<u64, usize>>,
}

impl Drop for Ext4Inode {
    fn drop(&mut self) {
        for &pfn in self.pages.lock().values() {
            frame::put(pfn);
        }
    }
}

impl Ext4Inode {
    /// Resolve logical block `lblock` to `Some(physical_block)` or `None` (sparse/unwritten hole).
    fn resolve_block(&self, lblock: u32) -> KResult<Option<u64>> {
        if (self.flags & EXT4_EXTENTS_FL) != 0 {
            self.resolve_extent(lblock)
        } else {
            // Direct-block fallback for tiny non-extent inodes (0..12)
            if (lblock as usize) < 12 {
                let b = u32_le(&self.i_block, (lblock as usize) * 4) as u64;
                Ok(if b == 0 { None } else { Some(b) })
            } else {
                Err(EOPNOTSUPP)
            }
        }
    }

    /// Iterative descent through the ext4 extent tree (`eh_magic == 0xF30A`).
    fn resolve_extent(&self, lblock: u32) -> KResult<Option<u64>> {
        let mut node_buf: Vec<u8> = self.i_block.to_vec();
        loop {
            if node_buf.len() < 12 { return Err(EIO); }
            let magic = u16_le(&node_buf, 0);
            let entries = u16_le(&node_buf, 2) as usize;
            let depth = u16_le(&node_buf, 6);
            if magic != EXT4_EH_MAGIC { return Err(EIO); }
            if entries == 0 { return Ok(None); }
            if 12 + entries * 12 > node_buf.len() { return Err(EIO); }

            if depth == 0 {
                // Binary search leaf `ext4_extent` array
                let mut lo = 0usize;
                let mut hi = entries;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let off = 12 + mid * 12;
                    let ee_block = u32_le(&node_buf, off);
                    let raw_len = u16_le(&node_buf, off + 4);
                    let unwritten = raw_len > 32768;
                    let len = if unwritten { (raw_len - 32768) as u32 } else { raw_len as u32 };
                    if lblock < ee_block {
                        hi = mid;
                    } else if lblock >= ee_block.saturating_add(len) {
                        lo = mid + 1;
                    } else {
                        if unwritten { return Ok(None); }
                        let start_hi = u16_le(&node_buf, off + 6) as u64;
                        let start_lo = u32_le(&node_buf, off + 8) as u64;
                        let phys = (start_hi << 32) | start_lo;
                        return Ok(Some(phys + (lblock - ee_block) as u64));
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
                let ei_block = u32_le(&node_buf, 12 + mid * 12);
                if ei_block <= lblock {
                    chosen = Some(mid);
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let Some(idx) = chosen else { return Ok(None) };
            let off = 12 + idx * 12;
            let leaf_lo = u32_le(&node_buf, off + 4) as u64;
            let leaf_hi = u16_le(&node_buf, off + 8) as u64;
            let child_blk = (leaf_hi << 32) | leaf_lo;
            node_buf = self.fs.read_block(child_blk)?.to_vec();
        }
    }

    fn read_slice(&self, off: u64, dst: &mut [u8]) -> KResult<usize> {
        if off >= self.size || dst.is_empty() { return Ok(0); }
        let want = dst.len().min((self.size - off) as usize);
        let bs = self.fs.block_size as u64;
        let mut done = 0usize;
        while done < want {
            let cur = off + done as u64;
            let lblock = (cur / bs) as u32;
            let in_blk = (cur % bs) as usize;
            let take = (want - done).min(self.fs.block_size - in_blk);
            match self.resolve_block(lblock)? {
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
        let bs = self.fs.block_size as u64;
        let nblks = self.size.div_ceil(bs);
        for lblk in 0..nblks {
            let Some(pblk) = self.resolve_block(lblk as u32)? else { continue };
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
}

impl Inode for Ext4Inode {
    fn stat(&self) -> Stat {
        Stat {
            dev: self.fs.dev_id,
            ino: self.ino as u64,
            mode: self.mode,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            size: self.size,
            blksize: self.fs.block_size as u32,
            blocks: self.blocks,
            atime: (self.atime, 0),
            mtime: (self.mtime, 0),
            ctime: (self.ctime, 0),
        }
    }

    fn read_at(&self, off: u64, buf: &mut IoBuf, _file: Option<&File>) -> KResult<usize> {
        if self.is_dir() { return Err(EISDIR); }
        if off >= self.size || buf.len() == 0 { return Ok(0); }
        let want = buf.len().min((self.size - off) as usize);
        let mut tmp = vec![0u8; want.min(64 * 1024)];
        let mut done = 0usize;
        while done < want {
            let chunk = (want - done).min(tmp.len());
            let n = self.read_slice(off + done as u64, &mut tmp[..chunk])?;
            if n == 0 { break; }
            buf.put(done, &tmp[..n])?;
            done += n;
        }
        Ok(done)
    }

    fn get_page(&self, idx: u64) -> KResult<usize> {
        if let Some(&pfn) = self.pages.lock().get(&idx) {
            frame::get(pfn);
            return Ok(pfn);
        }
        let pfn = frame::alloc_zeroed().ok_or(ENOMEM)?;
        let dst = unsafe { core::slice::from_raw_parts_mut(p2v((pfn as u64) << 12) as *mut u8, 4096) };
        if let Err(e) = self.read_slice(idx * 4096, dst) {
            frame::free_pages(pfn, 0);
            return Err(e);
        }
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

    fn lookup(&self, name: &[u8]) -> KResult<Arc<dyn Inode>> {
        if (self.mode & S_IFMT) != S_IFDIR { return Err(ENOTDIR); }
        let entries = self.scan_dir()?;
        for e in entries {
            if e.name == name {
                return Ok(self.fs.load_inode(e.ino as u32)? as Arc<dyn Inode>);
            }
        }
        Err(ENOENT)
    }

    fn readdir(&self, pos: u64) -> KResult<Option<(DirEntry, u64)>> {
        if (self.mode & S_IFMT) != S_IFDIR { return Err(ENOTDIR); }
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
        if (self.mode & S_IFMT) != S_IFLNK { return Err(EINVAL); }
        if self.blocks == 0 && self.size <= 60 {
            Ok(self.i_block[..self.size as usize].to_vec())
        } else {
            let mut out = vec![0u8; self.size as usize];
            let n = self.read_slice(0, &mut out)?;
            out.truncate(n);
            Ok(out)
        }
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
    let log_bs = u32_le(&sb, 24);
    if log_bs > 6 { return Err(EINVAL); }
    let block_size = 1024usize << log_bs;
    let blocks_per_group = u32_le(&sb, 32);
    let inodes_per_group = u32_le(&sb, 40);
    if blocks_per_group == 0 || inodes_per_group == 0 { return Err(EINVAL); }
    let rev = u32_le(&sb, 76);
    let inode_size = if rev >= 1 { u16_le(&sb, 88) as usize } else { 128 };
    let incompat = u32_le(&sb, 96);
    let is_64bit = (incompat & EXT4_INCOMPAT_64BIT) != 0;
    let raw_desc_sz = if is_64bit { u16_le(&sb, 254) as usize } else { 32 };
    let desc_size = if raw_desc_sz >= 32 { raw_desc_sz } else { 32 };
    let gdt_block = if block_size == 1024 { 2 } else { 1 };

    let fs = Arc::new(Ext4Fs {
        dev,
        dev_id: fs::alloc_ino(),
        block_size,
        blocks_per_group,
        inodes_per_group,
        inode_size: inode_size.max(128),
        desc_size,
        is_64bit,
        gdt_block,
        cache: SpinLock::new(BTreeMap::new()),
        inodes: SpinLock::new(BTreeMap::new()),
    });
    let root = fs.load_inode(2)?;
    Ok(root as Arc<dyn Inode>)
}
