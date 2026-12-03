//! Character devices and /dev population.
use alloc::sync::Arc;
use core::any::Any;
use crate::errno::*;
use super::*;
use super::tmpfs::TmpDir;

pub const fn mkdev(major: u64, minor: u64) -> u64 { (major << 8) | minor }

pub struct Mem { kind: u8, ino: u64 }
impl Inode for Mem {
    fn stat(&self) -> Stat {
        let minor = match self.kind { 0 => 3, 1 => 5, 2 => 7, 3 => 8, _ => 9 };
        Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: mkdev(1, minor), blksize: 4096, ..Default::default() }
    }
    fn seekable(&self) -> bool { true }
    fn kind(&self) -> u32 { S_IFCHR }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        if let (1 | 2, IoBuf::U(a, n)) = (self.kind, &*buf) {
            crate::mm::uaccess::clear_user_checked(*a, *n)?;
            return Ok(*n);
        }
        match self.kind {
            0 => Ok(0),
            3 | 4 => {
                let mut tmp = [0u8; 256];
                let mut done = 0;
                let n = buf.len();
                while done < n {
                    let c = (n - done).min(256);
                    crate::random::fill(&mut tmp[..c]);
                    buf.put(done, &tmp[..c])?;
                    done += c;
                }
                Ok(n)
            }
            _ => {
                static Z: [u8; 4096] = [0; 4096];
                let n = buf.len();
                let mut done = 0;
                while done < n { let c = (n - done).min(4096); buf.put(done, &Z[..c])?; done += c; }
                Ok(n)
            }
        }
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        if self.kind == 2 { return Err(ENOSPC) }
        Ok(src.len())
    }
    fn as_any(&self) -> &dyn Any { self }
}

static MEMDEVS: crate::sync::Once<[Arc<dyn Inode>; 5]> = crate::sync::Once::new();

pub fn open_chr(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let (maj, min) = (rdev >> 8, rdev & 0xff);
    match (maj, min) {
        (1, 3) => Ok(MEMDEVS.get()[0].clone()),
        (1, 5) => Ok(MEMDEVS.get()[1].clone()),
        (1, 7) => Ok(MEMDEVS.get()[2].clone()),
        (1, 8) => Ok(MEMDEVS.get()[3].clone()),
        (1, 9) => Ok(MEMDEVS.get()[4].clone()),
        (5, 0) => crate::tty::open_ctty(),
        (5, 1) | (4, 64) => Ok(crate::tty::console()),
        _ => Err(ENXIO),
    }
}

pub fn init(devdir: &Arc<TmpDir>) {
    MEMDEVS.set([0u8, 1, 2, 3, 4].map(|k| Arc::new(Mem { kind: k, ino: alloc_ino() }) as Arc<dyn Inode>));
    for (name, rdev) in [("null", mkdev(1, 3)), ("zero", mkdev(1, 5)), ("full", mkdev(1, 7)), ("random", mkdev(1, 8)),
                         ("urandom", mkdev(1, 9)), ("tty", mkdev(5, 0)), ("console", mkdev(5, 1)), ("ttyS0", mkdev(4, 64))] {
        let mode = if name == "console" { 0o600 } else { 0o666 };
        let _ = devdir.create(name.as_bytes(), S_IFCHR | mode, rdev);
    }
    let _ = devdir.symlink(b"fd", b"/proc/self/fd");
    let _ = devdir.symlink(b"stdin", b"/proc/self/fd/0");
    let _ = devdir.symlink(b"stdout", b"/proc/self/fd/1");
    let _ = devdir.symlink(b"stderr", b"/proc/self/fd/2");
    let _ = devdir.create(b"shm", S_IFDIR | 0o1777, 0);
    let _ = devdir.create(b"pts", S_IFDIR | 0o755, 0);
}
