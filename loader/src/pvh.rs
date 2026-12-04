//! The PVH boot ABI structures (xen/include/public/arch-x86/hvm/start_info.h)
//! and the UEFI memory map -> E820 conversion.
//!
//! ferrite's `bootinfo::parse_pvh` (kernel/src/bootinfo.rs) reads: magic,
//! nr_modules, modlist_paddr (first entry's paddr and size only),
//! cmdline_paddr (NUL-terminated, at most 4096 bytes), rsdp_paddr (falls back
//! to a BIOS-area scan when 0, which finds nothing on UEFI machines),
//! memmap_paddr and memmap_entries (only type 1 entries are used). It ignores
//! version and flags; we fill them in as QEMU does anyway.
//!
//! The kernel keeps a `&'static str` into the cmdline for its whole life and
//! only reserves [0, 1 MiB), its own image and the initrd from the RAM it
//! hands to the page allocator. So the pages holding start_info, the cmdline
//! and the memory map are reported as E820 reserved (type 2), otherwise the
//! allocator would hand out the page under the cmdline string.

use uefi::boot::MemoryType;
use uefi::mem::memory_map::{MemoryAttribute, MemoryMap};

pub const START_INFO_MAGIC: u32 = 0x336e_c578;

#[repr(C)]
pub struct StartInfo {
    pub magic: u32,
    pub version: u32,
    pub flags: u32,
    pub nr_modules: u32,
    pub modlist_paddr: u64,
    pub cmdline_paddr: u64,
    pub rsdp_paddr: u64,
    pub memmap_paddr: u64,
    pub memmap_entries: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct ModEntry {
    pub paddr: u64,
    pub size: u64,
    pub cmdline_paddr: u64,
    pub reserved: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemEntry {
    pub addr: u64,
    pub size: u64,
    pub typ: u32,
    pub reserved: u32,
}

pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;
pub const E820_ACPI: u32 = 3;
pub const E820_NVS: u32 = 4;
pub const E820_UNUSABLE: u32 = 5;

/// UEFI memory type -> E820 type. Memory the OS may use once boot services
/// are gone (free, boot services code/data, our own loader code/data) is RAM.
/// "Specific purpose" memory (EFI_MEMORY_SP) stays out of the general pool,
/// as Linux does. Runtime services, MMIO, persistent and unaccepted memory
/// and anything unknown are reserved.
pub fn e820_type(ty: MemoryType, att: MemoryAttribute) -> u32 {
    match ty {
        MemoryType::CONVENTIONAL
        | MemoryType::BOOT_SERVICES_CODE
        | MemoryType::BOOT_SERVICES_DATA
        | MemoryType::LOADER_CODE
        | MemoryType::LOADER_DATA => {
            if att.contains(MemoryAttribute::SPECIAL_PURPOSE) { E820_RESERVED } else { E820_RAM }
        }
        MemoryType::ACPI_RECLAIM => E820_ACPI,
        MemoryType::ACPI_NON_VOLATILE => E820_NVS,
        MemoryType::UNUSABLE => E820_UNUSABLE,
        _ => E820_RESERVED,
    }
}

/// Fill `out` from the final UEFI memory map: convert types, sort by address,
/// merge touching entries of the same type, then mark each range in `carve`
/// as reserved. Runs after ExitBootServices, so it must not allocate.
/// Returns the number of entries, or None if `out` is too small.
pub fn build_e820(mm: &impl MemoryMap, out: &mut [MemEntry], carve: &[(u64, u64)]) -> Option<usize> {
    let mut n = 0;
    for d in mm.entries() {
        if d.page_count == 0 { continue }
        if n == out.len() { return None }
        out[n] = MemEntry { addr: d.phys_start, size: d.page_count * 4096, typ: e820_type(d.ty, d.att), reserved: 0 };
        n += 1;
    }
    // insertion sort: the map has at most a few hundred entries
    for i in 1..n {
        let e = out[i];
        let mut j = i;
        while j > 0 && out[j - 1].addr > e.addr { out[j] = out[j - 1]; j -= 1; }
        out[j] = e;
    }
    n = merge(out, n);
    for &(s, e) in carve {
        n = mark(out, n, s, e, E820_RESERVED)?;
    }
    Some(merge(out, n))
}

fn merge(out: &mut [MemEntry], n: usize) -> usize {
    if n == 0 { return 0 }
    let mut w = 0;
    for r in 1..n {
        let e = out[r];
        let last = &mut out[w];
        if e.typ == last.typ && e.addr == last.addr + last.size {
            last.size += e.size;
        } else {
            w += 1;
            out[w] = e;
        }
    }
    w + 1
}

/// Retype [s, e) inside whichever entries it overlaps (splitting them).
fn mark(out: &mut [MemEntry], mut n: usize, s: u64, e: u64, typ: u32) -> Option<usize> {
    let mut i = 0;
    while i < n {
        let ent = out[i];
        let (a, b) = (ent.addr, ent.addr + ent.size);
        if b <= s || a >= e || ent.typ == typ { i += 1; continue }
        // pieces: [a, s) keeps its type, [max(a,s), min(b,e)) becomes typ, [e, b) keeps its type
        let mut pieces = [(0u64, 0u64, 0u32); 3];
        let mut k = 0;
        if a < s { pieces[k] = (a, s, ent.typ); k += 1; }
        pieces[k] = (a.max(s), b.min(e), typ); k += 1;
        if b > e { pieces[k] = (e, b, ent.typ); k += 1; }
        if n + k - 1 > out.len() { return None }
        // shift the tail right by k-1 and write the pieces
        out.copy_within(i + 1..n, i + k);
        for (j, p) in pieces[..k].iter().enumerate() {
            out[i + j] = MemEntry { addr: p.0, size: p.1 - p.0, typ: p.2, reserved: 0 };
        }
        n += k - 1;
        i += k;
    }
    Some(n)
}
