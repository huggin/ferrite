//! newc cpio unpacker for the initramfs.
use alloc::sync::Arc;
use crate::errno::*;
use super::*;

fn hex(b: &[u8]) -> u64 { b.iter().fold(0, |a, &c| a * 16 + (c as char).to_digit(16).unwrap_or(0) as u64) }

pub fn unpack(data: &[u8]) -> KResult<usize> {
    let mut off = 0;
    let mut n = 0;
    while off + 110 <= data.len() {
        let h = &data[off..off + 110];
        if &h[..6] != b"070701" && &h[..6] != b"070702" {
            // skip zero padding between concatenated archives
            if h[0] == 0 { off += 4; continue }
            return Err(EINVAL);
        }
        let mode = hex(&h[14..22]) as u32;
        let uid = hex(&h[22..30]) as u32;
        let gid = hex(&h[30..38]) as u32;
        let mtime = hex(&h[46..54]) as i64;
        let fsize = hex(&h[54..62]) as usize;
        let rmaj = hex(&h[78..86]);
        let rmin = hex(&h[86..94]);
        let nsize = hex(&h[94..102]) as usize;
        let name_start = off + 110;
        let name = &data[name_start..name_start + nsize - 1];
        let data_start = (name_start + nsize + 3) & !3;
        let body = &data[data_start..data_start + fsize];
        off = (data_start + fsize + 3) & !3;
        if name == b"TRAILER!!!" { continue }
        let path: alloc::vec::Vec<u8> = if name.starts_with(b"/") { name.to_vec() } else { let mut p = b"/".to_vec(); p.extend_from_slice(name); p };
        if path == b"/." || path == b"/" { continue }
        let (dir, _, last) = match resolve_parent(None, &path) { Ok(x) => x, Err(_) => continue };
        let node: KResult<Arc<dyn Inode>> = match mode & S_IFMT {
            S_IFDIR => match dir.lookup(&last) { Ok(d) => Ok(d), Err(_) => dir.create(&last, mode, 0) },
            S_IFREG => {
                let _ = dir.unlink(&last, false);
                let f = dir.create(&last, mode, 0)?;
                if let Some(t) = f.as_any().downcast_ref::<tmpfs::TmpFile>() { t.set_contents(body); }
                Ok(f)
            }
            S_IFLNK => { let _ = dir.unlink(&last, false); dir.symlink(&last, body) }
            S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK => { let _ = dir.unlink(&last, false); dir.create(&last, mode, (rmaj << 8) | rmin) }
            _ => continue,
        };
        if let Ok(i) = node {
            let _ = i.set_owner(uid, gid);
            let _ = i.set_mode(mode & 0o7777);
            let _ = i.set_times(Some((mtime, 0)), Some((mtime, 0)));
        }
        n += 1;
    }
    Ok(n)
}
