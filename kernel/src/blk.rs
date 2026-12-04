//! Generic block device layer (`/dev/sda`, `/dev/sdb`, ..., block major 8).
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, S_IFBLK};
use crate::mm::uaccess;
use crate::sync::SpinLock;

const BLKGETSIZE: u32 = 0x1260;
const BLKSSZGET: u32 = 0x1268;
const BLKBSZGET: u32 = 0x8008_1270;
const BLKGETSIZE64: u32 = 0x8008_1272;

pub trait BlockDevice: Send + Sync {
    fn name(&self) -> &str;
    fn block_size(&self) -> u32;
    fn num_blocks(&self) -> u64;
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> KResult<()>;
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> KResult<()>;
}

struct BlkInode {
    dev: Arc<dyn BlockDevice>,
    minor: u64,
    ino: u64,
}

impl Inode for BlkInode {
    fn stat(&self) -> Stat {
        let sz = self.dev.num_blocks() * self.dev.block_size() as u64;
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFBLK | 0o660,
            nlink: 1,
            rdev: mkdev(8, self.minor),
            size: sz,
            blksize: self.dev.block_size(),
            blocks: sz / 512,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFBLK }
    fn seekable(&self) -> bool { true }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let bs = self.dev.block_size() as u64;
        let total = self.dev.num_blocks() * bs;
        if off >= total || buf.len() == 0 { return Ok(0) }
        let want = buf.len().min((total - off) as usize);
        let max_chunk = (64 * 1024).max(bs as usize);
        let mut done = 0usize;
        let mut kbuf = vec![0u8; max_chunk];
        while done < want {
            let cur_off = off + done as u64;
            let lba = cur_off / bs;
            let in_blk = (cur_off % bs) as usize;
            let rem = want - done;
            let nblks = ((in_blk + rem + bs as usize - 1) / bs as usize).min(max_chunk / bs as usize);
            let io_len = nblks * bs as usize;
            self.dev.read_blocks(lba, &mut kbuf[..io_len])?;
            let copy = rem.min(io_len - in_blk);
            buf.put(done, &kbuf[in_blk..in_blk + copy])?;
            done += copy;
        }
        Ok(done)
    }
    fn write_at(&self, off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let bs = self.dev.block_size() as u64;
        let total = self.dev.num_blocks() * bs;
        if off >= total || src.len() == 0 { return Ok(0) }
        let want = src.len().min((total - off) as usize);
        let max_chunk = (64 * 1024).max(bs as usize);
        let mut done = 0usize;
        let mut kbuf = vec![0u8; max_chunk];
        while done < want {
            let cur_off = off + done as u64;
            let lba = cur_off / bs;
            let in_blk = (cur_off % bs) as usize;
            let rem = want - done;
            let nblks = ((in_blk + rem + bs as usize - 1) / bs as usize).min(max_chunk / bs as usize);
            let io_len = nblks * bs as usize;
            let copy = rem.min(io_len - in_blk);
            // Read-modify-write if start or end is unaligned to block boundary
            if in_blk != 0 || (in_blk + copy) != io_len {
                self.dev.read_blocks(lba, &mut kbuf[..io_len])?;
            }
            src.get(done, &mut kbuf[in_blk..in_blk + copy])?;
            self.dev.write_blocks(lba, &kbuf[..io_len])?;
            done += copy;
        }
        Ok(done)
    }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        let bs = self.dev.block_size();
        let bytes = self.dev.num_blocks() * bs as u64;
        match cmd {
            BLKGETSIZE64 => { uaccess::write(arg, &bytes)?; Ok(0) }
            BLKGETSIZE => { uaccess::write(arg, &(bytes / 512))?; Ok(0) }
            BLKSSZGET | BLKBSZGET => { uaccess::write(arg, &(bs as i32))?; Ok(0) }
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

static DISKS: SpinLock<Vec<Arc<BlkInode>>> = SpinLock::new(Vec::new());

pub fn open_blk(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let maj = rdev >> 8;
    let min = rdev & 0xff;
    if maj != 8 { return Err(ENXIO) }
    let idx = (min / 16) as usize;
    let disks = DISKS.lock();
    disks.get(idx).cloned().map(|d| d as Arc<dyn Inode>).ok_or(ENXIO)
}

pub fn register(dev: Arc<dyn BlockDevice>) -> String {
    let mut disks = DISKS.lock();
    let idx = disks.len();
    let letter = (b'a' + (idx as u8).min(25)) as char;
    let dev_name = format!("sd{}", letter);
    let minor = (idx as u64) * 16;
    let inode = Arc::new(BlkInode {
        dev: dev.clone(),
        minor,
        ino: fs::alloc_ino(),
    });
    disks.push(inode);
    drop(disks);
    let _ = fs::dev::mknod(dev_name.as_bytes(), S_IFBLK | 0o660, mkdev(8, minor));
    let mib = (dev.num_blocks() * dev.block_size() as u64) / (1024 * 1024);
    crate::println!(
        "blk: /dev/{} -> {} ({} sectors x {} B, {} MiB)",
        dev_name, dev.name(), dev.num_blocks(), dev.block_size(), mib
    );
    dev_name
}
