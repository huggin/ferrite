#![no_std]
#![no_main]
#![allow(dead_code)]

extern crate alloc;

#[macro_use]
mod console;
mod arch;
mod drm;
mod drm_sync;
mod blk;
mod bootinfo;
mod errno;
mod fb;
mod fb_font;
mod fs;
mod input;
mod irq;
mod kexec;
mod mm;
mod net;
mod pci;
mod virtio;
mod virtio_net;
mod nic;
mod nv_rs;
mod nvme;
mod pgo;
mod prof;
mod igc;
mod inet;
#[cfg(feature = "nvidia")]
mod nvidia;
// nvdriver's nv-rs-abi + nv-rs-core, compiled into OUT_DIR by build.rs (see nv_rs/mod.rs)
#[cfg(feature = "nvdriver")]
extern crate nv_rs_abi;
#[cfg(feature = "nvdriver")]
extern crate nv_rs_core;
#[cfg(all(feature = "nvidia", feature = "nvdriver"))]
compile_error!("features `nvidia` (NVIDIA's RM blob) and `nvdriver` (nv-rs-core) both own /dev/nvidia*: pick one");
mod power;
mod random;
mod sound;
mod sync;
mod syscall;
mod sysfs;
mod task;
mod time;
mod tty;
mod usb;
mod vdso;

use alloc::sync::Arc;
use arch::cpu;
use fs::Inode;

static CMDLINE: sync::Once<&'static str> = sync::Once::new();
pub fn cmdline() -> &'static str { CMDLINE.try_get().copied().unwrap_or("") }

#[unsafe(no_mangle)]
pub extern "C" fn kmain(start_info: u64) -> ! {
    console::init();
    console::port80(0x10);
    let bi = bootinfo::parse_pvh(start_info);
    CMDLINE.set(bi.cmdline);
    let ram = &bi.ram[..bi.nram];
    let acpi = &bi.acpi[..bi.nacpi];
    for r in ram { println!("ram: {:#x}-{:#x}", r.0, r.1); }
    let max_phys = ram.iter().chain(acpi.iter()).map(|r| r.1).max().unwrap_or(0)
        .max(bi.initrd.0.saturating_add(bi.initrd.1));
    mm::frame::init(ram);
    mm::paging::init(max_phys, ram, acpi, bi.initrd, bi.rsdp);
    mm::frame::init_high(ram);
    console::port80(0x20);
    arch::gdt::init_bsp();
    arch::trap::init();
    arch::smp::init_cpu_local(0);
    task::fpu_init();
    time::init();
    random::init();
    mm::vm::init();
    vdso::init();
    let (ioapic, cpus) = bootinfo::madt(bi.rsdp);
    power::init(bi.rsdp);
    bootinfo::disable_vtd_pmr(bi.rsdp);
    irq::init(ioapic);
    arch::smp::init(&cpus);
    console::port80(0x30);
    pci::init(bi.rsdp, &bi.low[..bi.nlow]);
    let (np, nf) = mm::frame::stats();
    println!("ferrite: {} MiB RAM ({} MiB free), TSC {} MHz, {} CPU(s), cmdline '{}'",
        np * 4 / 1024, nf * 4 / 1024, time::tsc_khz() / 1000, cpus.len().max(1), bi.cmdline);

    // root filesystem: tmpfs + initramfs
    let root = fs::tmpfs::TmpDir::new_root();
    fs::set_root(root.clone());
    let devdir = fs::tmpfs::TmpDir::new_root();
    fs::dev::init(&devdir);
    console::port80(0x40);
    fb::init(bi.cmdline);
    syscall::fs::set_devtmpfs(devdir.clone());
    sysfs::init();
    pci::sysfs(&sysfs::root());
    fb::sysfs();
    drm::init(bi.cmdline);
    console::port80(0x50);
    nv_rs::probe();
    nvme::init();
    usb::init();
    inet::init(bi.cmdline);
    sound::init();
    if bi.cmdline.split(' ').any(|a| a == "strace") { syscall::STRACE.store(true, core::sync::atomic::Ordering::Relaxed); }
    let root_arg = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("root="));
    let root_fstype = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("rootfstype=")).unwrap_or("ext4");
    if root_arg.is_none() && bi.initrd.1 > 0 {
        let data = unsafe { core::slice::from_raw_parts(mm::p2v(bi.initrd.0) as *const u8, bi.initrd.1 as usize) };
        match fs::cpio::unpack(data) {
            Ok(n) => println!("ferrite: initramfs: {} entries", n),
            Err(e) => println!("ferrite: initramfs unpack failed: {:?}", e),
        }
    }
    for d in [&b"dev"[..], b"proc", b"sys", b"tmp", b"run"] { let _ = root.create(d, fs::S_IFDIR | 0o755, 0); }
    let _ = fs::mount(b"/dev", devdir.clone(), "devtmpfs", b"devtmpfs");
    if let Some(root_dev_path) = root_arg {
        let dev = blk::lookup_by_path(root_dev_path.as_bytes())
            .unwrap_or_else(|e| panic!("root={} lookup failed: {:?}", root_dev_path, e));
        let (disk_root, fstype_name) = match root_fstype {
            "ext4" => (fs::ext4::mount(dev), "ext4"),
            "vfat" | "fat32" => (fs::fat32::mount(dev), "vfat"),
            other => panic!("unsupported rootfstype={}", other),
        };
        let disk_root = disk_root
            .unwrap_or_else(|e| panic!("mount root={} ({}) failed: {:?}", root_dev_path, fstype_name, e));
        let _ = fs::umount(b"/dev");
        fs::set_root(disk_root.clone());
        fs::set_root_mount_info(root_dev_path.as_bytes(), fstype_name);
        if disk_root.lookup(b"dev").is_err() {
            let _ = disk_root.create(b"dev", fs::S_IFDIR | 0o755, 0);
        }
        let _ = fs::mount(b"/dev", devdir, "devtmpfs", b"devtmpfs");
        println!("ferrite: mounted root {} ({})", root_dev_path, fstype_name);
    }
    tty::init();
    if let Some((rows, cols)) = fb::fbcon_winsize() {
        tty::set_console_winsize(rows, cols);
    }
    console::port80(0x60);

    // tasks: the boot context becomes the idle task (and APs get their own idle tasks)
    let kmm = mm::vm::Mm::new().expect("kernel mm");
    task::process::KERNEL_MM.set(kmm.clone());
    let idle_proc = task::process::Process::new(0, alloc::sync::Weak::new(), 0, 0);
    let idle_fs = Arc::new(sync::SpinLock::new(task::FsCtx { cwd: fs::root(), cwd_path: b"/".to_vec(), umask: 0o022 }));
    let idle = task::Task::new(0, idle_proc.clone(), kmm.clone(), Arc::new(sync::LazyBrRwLock::new(fs::FdTable::new())), idle_fs.clone());
    idle.set_state(task::State::Running);
    task::sched::init_idle(idle);
    task::sched::start_aps(idle_proc, idle_fs, kmm);
    task::kthread::init();

    #[cfg(feature = "nvidia")]
    if bi.cmdline.split(' ').any(|a| a == "nvidia") { nvidia::init(); }
    #[cfg(feature = "nvdriver")]
    nv_rs::init();
    let init_path: &[u8] = if let Some(p) = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("init=")) {
        p.as_bytes()
    } else if fs::resolve_inode(None, b"/init", true).is_ok() {
        b"/init"
    } else {
        b"/sbin/init"
    };
    start_init(init_path);
    task::sched::idle_loop();
}

fn start_init(path: &[u8]) {
    let t = task::exec::spawn_init(path);
    // run execve on behalf of init, from the boot context
    let saved = arch::gdt::percpu().current;
    arch::gdt::percpu().current = Arc::as_ptr(&t) as u64;
    {
        let con_ino = fs::resolve_inode(None, b"/dev/console", true).unwrap_or_else(|_| tty::console());
        let files = t.files();
        let mut ft = files.lock();
        for _ in 0..3 {
            let con = fs::File::new(con_ino.clone(), fs::O_RDWR, b"/dev/console".to_vec()).unwrap();
            ft.alloc(con, false).unwrap();
        }
    }
    let mut frame = arch::trap::TrapFrame::default();
    let argv = alloc::vec![path.to_vec()];
    let envp = alloc::vec![b"HOME=/".to_vec(), b"TERM=linux".to_vec()];
    if let Err(e) = task::exec::execve(&mut frame, path, argv, envp) {
        panic!("cannot exec init {:?}: {:?}", core::str::from_utf8(path), e);
    }
    t.prime(&frame);
    arch::gdt::percpu().current = saved;
    task::sched::release_cpu_state(&t);
    mm::vm::switch_to_kernel_mm();
    task::sched::wake(&t);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cpu::irq_disable();
    console::port80(0xEE);
    arch::smp::stop_other_cpus();
    console::mark_ram_ring_panic();
    power::mark_panic();
    unsafe {
        console::force_unlock();
        fb::force_unlock_panic();
    }
    println!("\n================ KERNEL PANIC (CPU {}) ================", arch::gdt::cpu_id_safe());
    println!("{}", info);
    println!("=======================================================");
    power::poweroff(0x7f);
}
