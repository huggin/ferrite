//! USB Core: enumeration, descriptor parsing, `/sys/bus/usb/devices/*` & `/dev/bus/usb/*` (for `lsusb`).
pub mod hid;
pub mod msc;
pub mod xhci;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::fs::{self, dev::mkdev, File, Inode, IoBuf, IoSrc, Stat, S_IFCHR, S_IFDIR, S_IFREG};
use crate::sync::SpinLock;
use xhci::Xhci;

struct UsbDevNode {
    busnum: u8,
    devnum: u8,
    raw_descriptors: Vec<u8>,
    ino: u64,
}

impl Inode for UsbDevNode {
    fn stat(&self) -> Stat {
        Stat {
            dev: 5,
            ino: self.ino,
            mode: S_IFCHR | 0o664,
            nlink: 1,
            rdev: mkdev(189, (self.busnum as u64 - 1) * 128 + (self.devnum as u64 - 1)),
            size: self.raw_descriptors.len() as u64,
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { true }
    fn read_at(&self, off: u64, buf: &mut IoBuf, _f: Option<&File>) -> KResult<usize> {
        let o = off as usize;
        if o >= self.raw_descriptors.len() { return Ok(0) }
        let n = buf.len().min(self.raw_descriptors.len() - o);
        buf.put(0, &self.raw_descriptors[o..o + n])?;
        Ok(n)
    }
    fn ioctl(&self, _f: &File, _cmd: u32, _arg: u64) -> KResult<i64> { Err(ENOTTY) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Enumerated USB device snapshot exposed to external class drivers (e.g. `sound::usb_audio`).
#[derive(Clone)]
pub struct UsbDeviceInfo {
    pub xhci: Arc<Xhci>,
    pub slot: u8,
    pub port: u8,
    pub speed: u8,
    pub vid: u16,
    pub pid: u16,
    pub dev_class: u8,
    pub name: String,
    pub config_desc: Vec<u8>,
}

static USB_DEVS: SpinLock<Vec<UsbDeviceInfo>> = SpinLock::new(Vec::new());

/// Return all enumerated USB devices (for class drivers like UAC1/UAC2 USB Audio).
pub fn devices() -> Vec<UsbDeviceInfo> { USB_DEVS.lock().clone() }

/// Issue standard USB `SET_INTERFACE(iface, alt_setting)` control request.
pub fn set_interface(xhci: &Arc<Xhci>, slot: u8, iface: u8, alt: u8) -> Result<(), u8> {
    let setup = [0x01, 0x0B, alt, 0x00, iface, 0x00, 0x00, 0x00];
    xhci.control_xfer(slot, setup, false, &mut []).map(|_| ())
}

static USB_NODES: SpinLock<Vec<Arc<UsbDevNode>>> = SpinLock::new(Vec::new());

fn open_usbfs(rdev: u64) -> KResult<Arc<dyn Inode>> {
    let min = rdev & 0xff;
    let bus = (min / 128) as u8 + 1;
    let dev = (min % 128) as u8 + 1;
    let nodes = USB_NODES.lock();
    nodes.iter().find(|n| n.busnum == bus && n.devnum == dev)
        .cloned()
        .map(|n| n as Arc<dyn Inode>)
        .ok_or(ENXIO)
}

fn put_sysfs(dir: &Arc<dyn Inode>, name: &[u8], data: &[u8]) {
    if let Ok(f) = dir.create(name, S_IFREG | 0o444, 0) {
        let _ = f.write_at(0, &IoSrc::K(data), None);
    }
}

fn register_sysfs_device(
    real_devs_dir: &Arc<dyn Inode>,
    bus_devs_dir: &Arc<dyn Inode>,
    sys_name: &str,
    busnum: u8,
    devnum: u8,
    speed_str: &str,
    vid: u16,
    pid: u16,
    dev_class: u8,
    manufacturer: &str,
    product: &str,
    raw_descriptors: Vec<u8>,
) {
    let minor = (busnum as u64 - 1) * 128 + (devnum as u64 - 1);
    if let Ok(d) = real_devs_dir.create(sys_name.as_bytes(), S_IFDIR | 0o755, 0) {
        let uevent = format!(
            "MAJOR=189\nMINOR={}\nDEVNAME=bus/usb/{:03}/{:03}\nDEVTYPE=usb_device\nDRIVER=usb\nPRODUCT={:x}/{:x}/100\nTYPE={}/0/0\nBUSNUM={:03}\nDEVNUM={:03}\n",
            minor, busnum, devnum, vid, pid, dev_class, busnum, devnum
        );
        put_sysfs(&d, b"uevent", uevent.as_bytes());
        let _ = d.symlink(b"subsystem", b"../../bus/usb");
        put_sysfs(&d, b"busnum", format!("{}\n", busnum).as_bytes());
        put_sysfs(&d, b"devnum", format!("{}\n", devnum).as_bytes());
        put_sysfs(&d, b"dev", format!("189:{}\n", minor).as_bytes());
        put_sysfs(&d, b"speed", format!("{}\n", speed_str).as_bytes());
        put_sysfs(&d, b"idVendor", format!("{:04x}\n", vid).as_bytes());
        put_sysfs(&d, b"idProduct", format!("{:04x}\n", pid).as_bytes());
        put_sysfs(&d, b"bDeviceClass", format!("{:02x}\n", dev_class).as_bytes());
        put_sysfs(&d, b"bConfigurationValue", b"1\n");
        if !manufacturer.is_empty() {
            put_sysfs(&d, b"manufacturer", format!("{}\n", manufacturer).as_bytes());
        }
        if !product.is_empty() {
            put_sysfs(&d, b"product", format!("{}\n", product).as_bytes());
        }
        put_sysfs(&d, b"descriptors", &raw_descriptors);
        let link_target = format!("../../../devices/usb/{}", sys_name);
        let _ = bus_devs_dir.symlink(sys_name.as_bytes(), link_target.as_bytes());
    }
    let node = Arc::new(UsbDevNode {
        busnum,
        devnum,
        raw_descriptors,
        ino: fs::alloc_ino(),
    });
    USB_NODES.lock().push(node);
    let dev_path = format!("bus/usb/{:03}/{:03}", busnum, devnum);
    let _ = fs::dev::mknod(
        dev_path.as_bytes(),
        S_IFCHR | 0o664,
        mkdev(189, minor),
    );
}

fn get_string_desc(xhci: &Arc<Xhci>, slot: u8, idx: u8) -> String {
    if idx == 0 { return String::new() }
    let mut buf = [0u8; 128];
    let setup = [0x80, 0x06, idx, 0x03, 0x09, 0x04, 128, 0x00]; // GET_DESCRIPTOR(STRING, lang=0x0409)
    let Ok(n) = xhci.control_xfer(slot, setup, true, &mut buf) else { return String::new() };
    if n < 2 || buf[1] != 0x03 { return String::new() }
    let dlen = (buf[0] as usize).min(n);
    let mut out = String::new();
    let mut i = 2;
    while i + 1 < dlen {
        let ch = u16::from_le_bytes([buf[i], buf[i + 1]]);
        if ch >= 0x20 && ch < 0x7f { out.push(ch as u8 as char); }
        i += 2;
    }
    out
}

fn speed_to_str(speed: u8) -> &'static str {
    match speed {
        2 => "1.5",
        1 => "12",
        3 => "480",
        4 => "5000",
        5 => "10000",
        _ => "12",
    }
}

fn make_root_hub_descriptors() -> Vec<u8> {
    // Standard 18-byte USB 3.0 Root Hub device descriptor + 25-byte config descriptor
    let dev: [u8; 18] = [
        18, 0x01, 0x00, 0x03, 0x09, 0x00, 0x03, 0x09,
        0x6b, 0x1d, // idVendor = 0x1d6b (Linux Foundation)
        0x03, 0x00, // idProduct = 0x0003 (3.0 root hub)
        0x07, 0x03, 0x03, 0x02, 0x01, 0x01,
    ];
    let cfg: [u8; 25] = [
        9, 0x02, 25, 0, 1, 1, 0, 0xe0, 0,
        9, 0x04, 0, 0, 1, 0x09, 0x00, 0x00, 0,
        7, 0x05, 0x81, 0x03, 4, 0, 12,
    ];
    let mut out = Vec::with_capacity(43);
    out.extend_from_slice(&dev);
    out.extend_from_slice(&cfg);
    out
}

pub fn init() {
    let Some(ctrl) = xhci::init() else { return };
    fs::dev::register_chrdev(189, "usb_device", open_usbfs);

    // Create /sys/devices/usb and /sys/bus/usb/devices (symlinks to /sys/devices/usb/* for libudev/lsusb)
    let sysfs_dirs = (|| -> KResult<(Arc<dyn Inode>, Arc<dyn Inode>)> {
        let sys = crate::sysfs::root();
        let devices = sys.lookup(b"devices")?;
        let real_usb = match devices.lookup(b"usb") {
            Ok(d) => d,
            Err(_) => devices.create(b"usb", S_IFDIR | 0o755, 0)?,
        };
        let bus = sys.lookup(b"bus")?;
        let usb = match bus.lookup(b"usb") {
            Ok(d) => d,
            Err(_) => bus.create(b"usb", S_IFDIR | 0o755, 0)?,
        };
        let bus_devs = match usb.lookup(b"devices") {
            Ok(d) => d,
            Err(_) => usb.create(b"devices", S_IFDIR | 0o755, 0)?,
        };
        Ok((real_usb, bus_devs))
    })();

    if let Ok((ref rdir, ref bdir)) = sysfs_dirs {
        register_sysfs_device(
            rdir, bdir, "usb1", 1, 1, "5000", 0x1d6b, 0x0003, 0x09,
            "Ferrite OS", "xHCI Host Controller", make_root_hub_descriptors(),
        );
    }

    let mut next_devnum: u8 = 2;
    for port in 1..=ctrl.max_ports {
        let Some(speed) = ctrl.probe_and_reset_port(port) else { continue };
        let Some(slot) = ctrl.enable_slot() else { continue };
        if !ctrl.address_device(slot, port, speed) { continue }

        // Read first 8 bytes of device descriptor to check bMaxPacketSize0 (for FS devices with mps=64)
        let mut dev_desc = [0u8; 18];
        let get_dev8 = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 8, 0];
        if ctrl.control_xfer(slot, get_dev8, true, &mut dev_desc[..8]).is_err() { continue }
        if speed == 1 && dev_desc[7] > 8 {
            let _ = ctrl.update_ep0_mps(slot, dev_desc[7] as u16);
        }
        let get_dev18 = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0];
        if ctrl.control_xfer(slot, get_dev18, true, &mut dev_desc).is_err() { continue }

        let vid = u16::from_le_bytes([dev_desc[8], dev_desc[9]]);
        let pid = u16::from_le_bytes([dev_desc[10], dev_desc[11]]);
        let dev_class = dev_desc[4];
        let mfg = get_string_desc(&ctrl, slot, dev_desc[14]);
        let prod = get_string_desc(&ctrl, slot, dev_desc[15]);

        // Read 9-byte config header, then full config descriptor
        let mut cfg_hdr = [0u8; 9];
        let get_cfg9 = [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 9, 0];
        if ctrl.control_xfer(slot, get_cfg9, true, &mut cfg_hdr).is_err() { continue }
        let total_len = (u16::from_le_bytes([cfg_hdr[2], cfg_hdr[3]]) as usize).clamp(9, 1024);
        let mut cfg_buf = vec![0u8; total_len];
        let get_cfg_all = [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, total_len as u8, (total_len >> 8) as u8];
        let Ok(cfg_got) = ctrl.control_xfer(slot, get_cfg_all, true, &mut cfg_buf) else { continue };
        cfg_buf.truncate(cfg_got);
        let cfg_val = cfg_buf.get(5).copied().unwrap_or(1);

        // SET_CONFIGURATION
        let set_cfg = [0x00, 0x09, cfg_val, 0x00, 0x00, 0x00, 0x00, 0x00];
        let _ = ctrl.control_xfer(slot, set_cfg, false, &mut []);

        let devnum = next_devnum;
        next_devnum += 1;
        let display_name = if !prod.is_empty() {
            if !mfg.is_empty() && !prod.starts_with(&mfg) { format!("{} {}", mfg, prod) } else { prod.clone() }
        } else {
            format!("USB Device {:04x}:{:04x}", vid, pid)
        };
        crate::println!(
            "usb 1-{}: slot {} dev {} ({} Mbps) {:04x}:{:04x} \"{}\"",
            port, slot, devnum, speed_to_str(speed), vid, pid, display_name
        );

        USB_DEVS.lock().push(UsbDeviceInfo {
            xhci: ctrl.clone(),
            slot,
            port,
            speed,
            vid,
            pid,
            dev_class,
            name: display_name.clone(),
            config_desc: cfg_buf.clone(),
        });

        let mut raw_desc = Vec::with_capacity(18 + cfg_buf.len());
        raw_desc.extend_from_slice(&dev_desc);
        raw_desc.extend_from_slice(&cfg_buf);
        if let Ok((ref rdir, ref bdir)) = sysfs_dirs {
            let sys_name = format!("1-{}", port);
            register_sysfs_device(
                rdir, bdir, &sys_name, 1, devnum, speed_to_str(speed),
                vid, pid, dev_class, &mfg, &prod, raw_desc,
            );
        }

        // Walk interfaces & endpoints in config descriptor to bind class drivers (HID & MSC)
        let mut pos = 0usize;
        let mut cur_if: Option<(u8, u8, u8, u8)> = None; // (num, class, subclass, proto)
        let mut msc_in: Option<(u8, u16)> = None;
        let mut msc_out: Option<(u8, u16)> = None;
        let mut hid_attached = false;

        while pos + 2 <= cfg_buf.len() {
            let dlen = cfg_buf[pos] as usize;
            let dtype = cfg_buf[pos + 1];
            if dlen < 2 || pos + dlen > cfg_buf.len() { break }
            if dtype == 4 && dlen >= 9 {
                // Flush pending MSC interface if we had one
                if let (Some((_, 0x08, 0x06, 0x50)), Some((ei, em)), Some((eo, om))) = (cur_if, msc_in, msc_out) {
                    msc::attach(&ctrl, slot, speed, display_name.clone(), ei, em, eo, om);
                }
                cur_if = Some((cfg_buf[pos + 2], cfg_buf[pos + 5], cfg_buf[pos + 6], cfg_buf[pos + 7]));
                msc_in = None;
                msc_out = None;
                hid_attached = false;
            } else if dtype == 5 && dlen >= 7 {
                let ep_addr = cfg_buf[pos + 2];
                let attrs = cfg_buf[pos + 3] & 0x3;
                let mps = u16::from_le_bytes([cfg_buf[pos + 4], cfg_buf[pos + 5]]) & 0x7ff;
                let interval = cfg_buf[pos + 6];
                if let Some((if_num, cls, sub, proto)) = cur_if {
                    // HID (class 3, Interrupt IN)
                    if cls == 0x03 && !hid_attached && attrs == 3 && (ep_addr & 0x80) != 0 {
                        hid::attach(&ctrl, slot, port, speed, vid, pid, display_name.clone(), if_num, sub, proto, ep_addr, mps, interval);
                        hid_attached = true;
                    }
                    // Mass Storage BOT (class 8, sub 6, proto 0x50, Bulk IN + Bulk OUT)
                    if cls == 0x08 && sub == 0x06 && proto == 0x50 && attrs == 2 {
                        if (ep_addr & 0x80) != 0 { msc_in = Some((ep_addr, mps)); }
                        else { msc_out = Some((ep_addr, mps)); }
                    }
                }
            }
            pos += dlen;
        }
        if let (Some((_, 0x08, 0x06, 0x50)), Some((ei, em)), Some((eo, om))) = (cur_if, msc_in, msc_out) {
            msc::attach(&ctrl, slot, speed, display_name, ei, em, eo, om);
        }
    }
}
