//! Pure-Rust NVIDIA PCIe BAR0 `RegisterIo` adapter & read-only silicon telemetry
//! probe (Stage 1 of the `nvdriver` clean-room Rust GPU integration).
//!
//! Non-destructive by default: reads `NV_PMC_BOOT_0`, `NV_PMC_BOOT_42`, VRAM
//! range, and Blackwell FSP boot-complete scratch register so bare-metal boots
//! confirm GPU silicon identity and FSP readiness without touching display/GOP.
use alloc::vec::Vec;
use crate::pci::Dev;
use crate::sync::SpinLock;

const NV_VENDOR: u16 = 0x10de;

// Published architectural MMIO offsets (NVIDIA open-gpu-kernel-modules / nvdriver, MIT)
const NV_PMC_BOOT_0: u32 = 0x0000_0000;
const NV_PMC_BOOT_42: u32 = 0x0000_0a00;
const NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE: u32 = 0x0010_0ce0;
const NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE: u32 = 0x00ad_00bc;

/// Safe MMIO register access trait matching `nv_rs_core::gpu::registers::RegisterIo`.
pub trait RegisterIo {
    fn read32(&mut self, offset: u32) -> Option<u32>;
    fn write32(&mut self, offset: u32, value: u32) -> bool;
}

/// BAR0 uncached MMIO aperture for one NVIDIA PCIe GPU.
pub struct Bar0Io {
    base: u64,
    size: u64,
}

impl Bar0Io {
    pub fn map(pci: &Dev) -> Option<Self> {
        let b0 = &pci.bars[0];
        if !b0.mmio || b0.addr == 0 || b0.size < 0x1000_0000 {
            // BAR0 on modern discrete NVIDIA GPUs is 16 MiB (0x0100_0000)
            if !b0.mmio || b0.addr == 0 || b0.size < 0x0100_0000 {
                return None;
            }
        }
        let map_len = b0.size.min(0x0100_0000); // 16 MiB register aperture
        let base = pci.map_bar(0, 0, map_len);
        Some(Self { base, size: map_len })
    }
}

impl RegisterIo for Bar0Io {
    #[inline]
    fn read32(&mut self, offset: u32) -> Option<u32> {
        if (offset & 3) != 0 || (offset as u64) + 4 > self.size {
            return None;
        }
        Some(unsafe { core::ptr::read_volatile((self.base + offset as u64) as *const u32) })
    }
    #[inline]
    fn write32(&mut self, offset: u32, value: u32) -> bool {
        if (offset & 3) != 0 || (offset as u64) + 4 > self.size {
            return false;
        }
        unsafe { core::ptr::write_volatile((self.base + offset as u64) as *mut u32, value) };
        true
    }
}

#[derive(Clone, Copy)]
pub struct GpuInfo {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub device_id: u16,
    pub boot0: u32,
    pub boot42: u32,
    pub arch: u8,
    pub impl_id: u8,
    pub vram_mib: u64,
    pub fsp_boot_complete: u32,
}

static GPUS: SpinLock<Vec<GpuInfo>> = SpinLock::new(Vec::new());

fn arch_name(arch: u8) -> &'static str {
    match arch {
        0x14 => "Volta",
        0x16 => "Turing",
        0x17 => "Ampere",
        0x19 => "Ada",
        0x18 => "Hopper",
        0x1b => "Blackwell",
        _ => "Unknown",
    }
}

/// Decode VRAM size in MiB from `NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE` (Turing–Blackwell):
/// `size = (lower_mag << lower_scale)` bytes, with optional ECC 15/16 factor.
fn decode_vram_mib(reg: u32) -> u64 {
    let lower_scale = (reg & 0x0f) as u32;
    let lower_mag = ((reg >> 4) & 0x3f) as u64;
    if lower_mag == 0 || lower_scale > 28 {
        return 0;
    }
    let bytes = lower_mag << (lower_scale + 20);
    bytes >> 20
}

pub fn probe() {
    for pci in crate::pci::devices() {
        let base_class = (pci.class >> 16) & 0xff;
        if pci.vendor != NV_VENDOR || base_class != 0x03 {
            continue;
        }
        let Some(mut io) = Bar0Io::map(pci) else { continue };
        let boot0 = io.read32(NV_PMC_BOOT_0).unwrap_or(0);
        let boot42 = io.read32(NV_PMC_BOOT_42).unwrap_or(0);
        if boot0 == 0 || boot0 == 0xffff_ffff {
            continue;
        }
        let arch = ((boot42 >> 24) & 0x1f) as u8;
        let impl_id = ((boot42 >> 20) & 0x0f) as u8;
        let mem_range = io.read32(NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE).unwrap_or(0);
        let vram_mib = decode_vram_mib(mem_range);
        let fsp_boot_complete = if arch >= 0x1b {
            io.read32(NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE).unwrap_or(0)
        } else {
            0
        };
        let info = GpuInfo {
            bus: pci.bus,
            dev: pci.dev,
            func: pci.func,
            device_id: pci.device,
            boot0,
            boot42,
            arch,
            impl_id,
            vram_mib,
            fsp_boot_complete,
        };
        GPUS.lock().push(info);
        crate::println!(
            "nv_rs: {} PCI {:04x}:{:04x} {} (arch={:#x} impl={:#x} boot42={:#x}) vram={} MiB fsp_status={:#x} bar1={:#x} ({} MiB)",
            pci.name(),
            pci.vendor,
            pci.device,
            arch_name(arch),
            arch,
            impl_id,
            boot42,
            vram_mib,
            fsp_boot_complete,
            pci.bars[1].addr,
            pci.bars[1].size >> 20
        );
    }
}
