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

struct PipeState { buf: VecDeque<u8>, cap: usize, head_pos: u64, tail_pos: u64, readers: u32, writers: u32, ever_writer: bool, reader_opens: u64, writer_opens: u64 }

impl PipeState {
    /// Available writable bytes in Linux's 4 KiB page-slot ring model:
    /// a slot is only freed when its entire 4 KiB page has been read, or when
    /// the pipe becomes completely empty.
    #[inline]
    fn write_space(&self) -> usize {
        if self.buf.is_empty() { return self.cap }
        let slots = (self.cap / 4096).max(1) as u64;
        let limit = (self.head_pos / 4096 + slots) * 4096;
        limit.saturating_sub(self.tail_pos) as usize
    }
}

pub struct Pipe { st: SpinLock<PipeState>, wq: WaitQueue, ino: u64, is_fifo: bool }

impl Pipe {
    pub fn new() -> Arc<Pipe> {
        Arc::new(Pipe { st: SpinLock::new(PipeState { buf: VecDeque::new(), cap: 65536, head_pos: 0, tail_pos: 0, readers: 0, writers: 0, ever_writer: false, reader_opens: 0, writer_opens: 0 }), wq: WaitQueue::new(), ino: alloc_ino(), is_fifo: false })
    }
    pub fn new_fifo() -> Arc<Pipe> {
        Arc::new(Pipe { st: SpinLock::new(PipeState { buf: VecDeque::new(), cap: 65536, head_pos: 0, tail_pos: 0, readers: 0, writers: 0, ever_writer: false, reader_opens: 0, writer_opens: 0 }), wq: WaitQueue::new(), ino: alloc_ino(), is_fifo: true })
    }
    fn do_read(&self, buf: &mut IoBuf, nonblock: bool) -> KResult<usize> {
        let want = buf.len();
        if want == 0 { return Ok(0) }
        // wait for data (or EOF), then copy out in stack-sized chunks
        let avail = wait_until(&[&self.wq], None, || {
            let s = self.st.lock();
            if !s.buf.is_empty() { return Some(Ok(s.buf.len())) }
            if s.writers == 0 { return Some(Ok(0)) }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })??;
        if avail == 0 { return Ok(0) }
        let mut tmp_uninit = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
        let tmp = unsafe { &mut *tmp_uninit.as_mut_ptr() };
        let mut done = 0;
        while done < want {
            let n = {
                let mut s = self.st.lock();
                let n = (want - done).min(s.buf.len()).min(tmp.len());
                if n == 0 { break }
                let (a, b) = s.buf.as_slices();
                let na = n.min(a.len());
                tmp[..na].copy_from_slice(&a[..na]);
                if n > na { tmp[na..n].copy_from_slice(&b[..n - na]); }
                s.buf.drain(..n);
                if s.buf.is_empty() { s.head_pos = 0; s.tail_pos = 0; } else { s.head_pos += n as u64; }
                n
            };
            if let Err(e) = buf.put(done, &tmp[..n]) { self.wq.wake_all(); return if done > 0 { Ok(done) } else { Err(e) } }
            done += n;
        }
        self.wq.wake_all();
        Ok(done)
    }
    fn do_write(&self, src: &IoSrc, nonblock: bool) -> KResult<usize> {
        let total = src.len();
        let mut done = 0;
        let mut tmp_uninit = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
        let tmp = unsafe { &mut *tmp_uninit.as_mut_ptr() };
        while done < total {
            let atomic = total - done <= PIPE_BUF;
            let r: KResult<KResult<usize>> = wait_until(&[&self.wq], None, || {
                let s = self.st.lock();
                if s.readers == 0 { return Some(Err(EPIPE)) }
                let space = s.write_space();
                let need = if atomic { total - done } else if nonblock { PIPE_BUF.min(s.cap) } else { 1 };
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
                let n2 = n.min(s.write_space());
                s.buf.extend(&tmp[..n2]);
                s.tail_pos += n2 as u64;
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
        if s.write_space() > 0 && s.readers > 0 { m |= POLLOUT | POLLWRNORM; }
        if s.readers == 0 { m |= POLLERR | POLLOUT | POLLWRNORM; }
        m
    }
    pub fn set_cap(&self, cap: usize) -> usize { let mut s = self.st.lock(); s.cap = cap.max(4096).max(s.buf.len()); s.cap }
    pub fn cap(&self) -> usize { self.st.lock().cap }
    fn open(&self, flags: u32) -> KResult<()> {
        let acc = flags & O_ACCMODE;
        let nb = flags & O_NONBLOCK != 0;
        let mut s = self.st.lock();
        match acc {
            O_RDONLY => {
                s.readers += 1;
                s.reader_opens += 1;
                let w0 = s.writer_opens;
                let wait = self.is_fifo && !nb && s.writers == 0;
                drop(s);
                self.wq.wake_all();
                if wait {
                    if let Err(e) = wait_until(&[&self.wq], None, || {
                        let st = self.st.lock();
                        if st.writers > 0 || st.writer_opens != w0 { Some(()) } else { None }
                    }) {
                        self.st.lock().readers -= 1;
                        self.wq.wake_all();
                        return Err(e);
                    }
                }
                Ok(())
            }
            O_WRONLY => {
                if nb && s.readers == 0 && self.is_fifo { return Err(ENXIO) }
                s.writers += 1;
                s.writer_opens += 1;
                s.ever_writer = true;
                let r0 = s.reader_opens;
                let wait = self.is_fifo && !nb && s.readers == 0;
                drop(s);
                self.wq.wake_all();
                if wait {
                    if let Err(e) = wait_until(&[&self.wq], None, || {
                        let st = self.st.lock();
                        if st.readers > 0 || st.reader_opens != r0 { Some(()) } else { None }
                    }) {
                        self.st.lock().writers -= 1;
                        self.wq.wake_all();
                        return Err(e);
                    }
                }
                Ok(())
            }
            _ => {
                s.readers += 1;
                s.writers += 1;
                s.reader_opens += 1;
                s.writer_opens += 1;
                s.ever_writer = true;
                drop(s);
                self.wq.wake_all();
                Ok(())
            }
        }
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
    fn on_open(&self, flags: u32) -> KResult<()> { self.open(flags) }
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
impl Fifo { pub fn new(mode: u32) -> Arc<dyn Inode> { Arc::new(Fifo { meta: SpinLock::new(Meta::new(S_IFIFO | (mode & 0o7777))), pipe: Pipe::new_fifo() }) } }
impl Inode for Fifo {
    fn stat(&self) -> Stat { let m = self.meta.lock(); Stat { dev: 1, ino: m.ino, mode: m.mode, nlink: m.nlink, uid: m.uid, gid: m.gid, blksize: 4096, atime: m.atime, mtime: m.mtime, ctime: m.ctime, ..Default::default() } }
    fn open_target(self: Arc<Self>) -> Option<KResult<Arc<dyn Inode>>> { Some(Ok(self.pipe.clone())) }
    fn set_mode(&self, mode: u32) -> KResult<()> { let mut m = self.meta.lock(); m.mode = (m.mode & S_IFMT) | (mode & 0o7777); Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
}
