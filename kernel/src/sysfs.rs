//! sysfs: only the files that tools, runtime libraries (nproc/glibc/rustc), and libcuda read.
use alloc::format;
use alloc::sync::Arc;
use crate::fs::{Inode, IoSrc, S_IFDIR, S_IFREG, tmpfs::TmpDir};

static ROOT: crate::sync::Once<Arc<TmpDir>> = crate::sync::Once::new();

pub fn put_file(dir: &Arc<dyn Inode>, name: &[u8], data: &[u8]) {
    if let Ok(f) = dir.create(name, S_IFREG | 0o444, 0) {
        let _ = f.write_at(0, &IoSrc::K(data), None);
    }
}

pub fn init() {
    let r = TmpDir::new_root();
    for d in ["devices", "bus", "class", "kernel", "module", "fs", "firmware", "block", "dev"] {
        let _ = r.create(d.as_bytes(), S_IFDIR | 0o755, 0);
    }
    // Expose online CPUs under /sys/devices/system/cpu/{online,possible,present,cpuN}
    if let Ok(devices) = r.lookup(b"devices") {
        if let Ok(system) = devices.create(b"system", S_IFDIR | 0o755, 0) {
            if let Ok(cpu_dir) = system.create(b"cpu", S_IFDIR | 0o755, 0) {
                let n = crate::arch::smp::online_cpus().max(1);
                let range = if n == 1 {
                    format!("0\n")
                } else {
                    format!("0-{}\n", n - 1)
                };
                put_file(&cpu_dir, b"online", range.as_bytes());
                put_file(&cpu_dir, b"possible", range.as_bytes());
                put_file(&cpu_dir, b"present", range.as_bytes());
                for i in 0..n {
                    let cname = format!("cpu{}", i);
                    if let Ok(cd) = cpu_dir.create(cname.as_bytes(), S_IFDIR | 0o755, 0) {
                        put_file(&cd, b"online", b"1\n");
                    }
                }
            }
        }
    }
    ROOT.set(r);
}

pub fn root() -> Arc<dyn Inode> { ROOT.get().clone() }

/// The directory at `path` under /sys (components split on '/'), created as needed.
pub fn mkdirs(path: &str) -> Arc<dyn Inode> {
    let mut d = root();
    for c in path.split('/').filter(|c| !c.is_empty()) {
        d = d.lookup(c.as_bytes()).or_else(|_| d.create(c.as_bytes(), S_IFDIR | 0o755, 0)).unwrap();
    }
    d
}
