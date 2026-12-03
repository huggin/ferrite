//! Pipes and FIFOs.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::any::Any;
use crate::errno::*;
use crate::sync::SpinLock;
use crate::task::{self, signal, wait::{wait_until, WaitQueue}};
use super::*;
use super::tmpfs::Meta;

pub const PIPE_BUF: usize = 4096;

struct PipeState { buf: VecDeque<u8>, cap: usize, readers: u32, writers: u32, ever_writer: bool }

pub struct Pipe { st: SpinLock<PipeState>, wq: WaitQueue, ino: u64 }

impl Pipe {
    pub fn new() -> Arc<Pipe> {
        Arc::new(Pipe { st: SpinLock::new(PipeState { buf: VecDeque::new(), cap: 65536, readers: 0, writers: 0, ever_writer: false }), wq: WaitQueue::new(), ino: alloc_ino() })
    }
    fn do_read(&self, buf: &mut IoBuf, nonblock: bool) -> KResult<usize> {
        let want = buf.len();
        if want == 0 { return Ok(0) }
        loop {
            // copy out without holding the lock across user access: take a chunk
            let r: KResult<alloc::vec::Vec<u8>> = wait_until(&[&self.wq], None, || {
                let mut s = self.st.lock();
                if !s.buf.is_empty() {
                    let n = want.min(s.buf.len());
                    let v: alloc::vec::Vec<u8> = s.buf.drain(..n).collect();
                    return Some(Ok(v));
                }
                if s.writers == 0 { return Some(Ok(alloc::vec::Vec::new())) }
                if nonblock { return Some(Err(EAGAIN)) }
                None
            })?;
            let v = r?;
            self.wq.wake_all();
            if let Err(e) = buf.put(0, &v) { return Err(e) }
            return Ok(v.len());
        }
    }
    fn do_write(&self, src: &IoSrc, nonblock: bool) -> KResult<usize> {
        let total = src.len();
        let mut done = 0;
        let mut tmp = alloc::vec![0u8; total.min(65536)];
        while done < total {
            let atomic = total - done <= PIPE_BUF;
            let r: KResult<KResult<usize>> = wait_until(&[&self.wq], None, || {
                let s = self.st.lock();
                if s.readers == 0 { return Some(Err(EPIPE)) }
                let space = s.cap - s.buf.len();
                let need = if atomic { total - done } else { 1 };
                if space >= need { return Some(Ok(space)) }
                if nonblock { return Some(Err(EAGAIN)) }
                None
            });
            let space = match r {
                Ok(Ok(s)) => s,
                Ok(Err(EPIPE)) | Err(EPIPE) => {
                    signal::send_task(&task::current_arc(), signal::SIGPIPE, None);
                    return if done > 0 { Ok(done) } else { Err(EPIPE) };
                }
                Ok(Err(e)) | Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            };
            let n = (total - done).min(space).min(tmp.len());
            src.get(done, &mut tmp[..n])?;
            {
                let mut s = self.st.lock();
                if s.readers == 0 { continue }
                let n2 = n.min(s.cap - s.buf.len());
                s.buf.extend(&tmp[..n2]);
                done += n2;
            }
            self.wq.wake_all();
        }
        Ok(done)
    }
    fn mask(&self) -> u32 {
        let s = self.st.lock();
        let mut m = 0;
        if !s.buf.is_empty() { m |= POLLIN | POLLRDNORM; }
        if s.writers == 0 && s.ever_writer { m |= POLLHUP; }
        if s.buf.len() < s.cap && s.readers > 0 { m |= POLLOUT | POLLWRNORM; }
        if s.readers == 0 { m |= POLLERR; }
        m
    }
    pub fn set_cap(&self, cap: usize) -> usize { let mut s = self.st.lock(); s.cap = cap.max(4096).max(s.buf.len()); s.cap }
    pub fn cap(&self) -> usize { self.st.lock().cap }
    fn open(&self, flags: u32) {
        let mut s = self.st.lock();
        match flags & O_ACCMODE { O_RDONLY => s.readers += 1, O_WRONLY => { s.writers += 1; s.ever_writer = true; } _ => { s.readers += 1; s.writers += 1; s.ever_writer = true; } }
    }
    fn close(&self, flags: u32) {
        {
            let mut s = self.st.lock();
            match flags & O_ACCMODE { O_RDONLY => s.readers -= 1, O_WRONLY => s.writers -= 1, _ => { s.readers -= 1; s.writers -= 1; } }
        }
        self.wq.wake_all();
    }
}

impl Inode for Pipe {
    fn stat(&self) -> Stat { Stat { dev: 9, ino: self.ino, mode: S_IFIFO | 0o600, nlink: 1, blksize: 4096, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> { self.do_read(buf, f.map(|f| f.nonblock()).unwrap_or(false)) }
    fn write_at(&self, _o: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> { self.do_write(src, f.map(|f| f.nonblock()).unwrap_or(false)) }
    fn poll(&self, _f: &File) -> u32 { self.mask() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn on_open(&self, flags: u32) -> KResult<()> { self.open(flags); Ok(()) }
    fn on_close(&self, flags: u32) { self.close(flags) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if cmd == 0x541B { let n = self.st.lock().buf.len() as i32; crate::mm::uaccess::write(arg, &n)?; return Ok(0) }
        Err(ENOTTY)
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x50495045 }
}

/// Named pipe in tmpfs.
pub struct Fifo { meta: SpinLock<Meta>, pipe: Arc<Pipe> }
impl Fifo { pub fn new(mode: u32) -> Arc<dyn Inode> { Arc::new(Fifo { meta: SpinLock::new(Meta::new(S_IFIFO | (mode & 0o7777))), pipe: Pipe::new() }) } }
impl Inode for Fifo {
    fn stat(&self) -> Stat { let m = self.meta.lock(); Stat { dev: 1, ino: m.ino, mode: m.mode, nlink: m.nlink, uid: m.uid, gid: m.gid, blksize: 4096, atime: m.atime, mtime: m.mtime, ctime: m.ctime, ..Default::default() } }
    fn open_target(self: Arc<Self>) -> Option<KResult<Arc<dyn Inode>>> { Some(Ok(self.pipe.clone())) }
    fn set_mode(&self, mode: u32) -> KResult<()> { let mut m = self.meta.lock(); m.mode = (m.mode & S_IFMT) | (mode & 0o7777); Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
}
