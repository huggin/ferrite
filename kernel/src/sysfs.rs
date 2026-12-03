//! sysfs: only the files that tools and libcuda read. Empty for now.
use alloc::sync::Arc;
use crate::fs::{Inode, tmpfs::TmpDir};
static ROOT: crate::sync::Once<Arc<TmpDir>> = crate::sync::Once::new();
pub fn init() {
    let r = TmpDir::new_root();
    for d in ["devices", "bus", "class", "kernel", "module", "fs", "firmware", "block", "dev"] { let _ = r.create(d.as_bytes(), crate::fs::S_IFDIR | 0o755, 0); }
    ROOT.set(r);
}
pub fn root() -> Arc<dyn Inode> { ROOT.get().clone() }
