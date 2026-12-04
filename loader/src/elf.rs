//! Just enough ELF64 to load ferrite the way QEMU's `-kernel` PVH path does:
//! PT_LOAD segments go to their physical addresses (`p_paddr`), and the 32-bit
//! entry point comes from the Xen ELF note XEN_ELFNOTE_PHYS32_ENTRY (type 18),
//! not from `e_entry` (which is the kernel's high virtual address).

pub const PT_LOAD: u32 = 1;
pub const PT_NOTE: u32 = 4;
pub const XEN_ELFNOTE_PHYS32_ENTRY: u32 = 18;

#[derive(Clone, Copy)]
pub struct Segment {
    pub paddr: u64,
    pub offset: u64,
    pub filesz: u64,
    pub memsz: u64,
}

pub struct Elf<'a> {
    data: &'a [u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
}

fn rd16(d: &[u8], o: usize) -> u16 { u16::from_le_bytes([d[o], d[o + 1]]) }
fn rd32(d: &[u8], o: usize) -> u32 { u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) }
fn rd64(d: &[u8], o: usize) -> u64 { u64::from_le_bytes(d[o..o + 8].try_into().unwrap()) }

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, &'static str> {
        if data.len() < 64 || &data[..4] != b"\x7fELF" { return Err("not an ELF file") }
        if data[4] != 2 || data[5] != 1 { return Err("not a little-endian ELF64 file") }
        if rd16(data, 18) != 0x3e { return Err("not an x86-64 ELF file") }
        let phoff = rd64(data, 32) as usize;
        let phentsize = rd16(data, 54) as usize;
        let phnum = rd16(data, 56) as usize;
        if phentsize < 56 || phoff.checked_add(phentsize * phnum).is_none_or(|e| e > data.len()) {
            return Err("ELF program headers out of bounds");
        }
        Ok(Elf { data, phoff, phentsize, phnum })
    }

    /// (p_type, segment) for every program header.
    fn phdrs(&self) -> impl Iterator<Item = (u32, Segment)> + '_ {
        (0..self.phnum).map(move |i| {
            let o = self.phoff + i * self.phentsize;
            let d = self.data;
            (rd32(d, o), Segment { offset: rd64(d, o + 8), paddr: rd64(d, o + 24), filesz: rd64(d, o + 32), memsz: rd64(d, o + 40) })
        })
    }

    pub fn loads(&self) -> impl Iterator<Item = Segment> + '_ {
        self.phdrs().filter(|(t, s)| *t == PT_LOAD && s.memsz > 0).map(|(_, s)| s)
    }

    /// File bytes of a segment, bounds-checked.
    pub fn bytes(&self, s: &Segment) -> Result<&'a [u8], &'static str> {
        let end = s.offset.checked_add(s.filesz).ok_or("segment size overflow")?;
        if end as usize > self.data.len() || s.filesz > s.memsz { return Err("segment out of bounds") }
        Ok(&self.data[s.offset as usize..end as usize])
    }

    /// The PVH entry point: desc of the "Xen" note of type 18 (4 or 8 bytes;
    /// QEMU accepts both and so do we). Must be below 4 GiB.
    pub fn pvh_entry(&self) -> Result<u32, &'static str> {
        for (t, s) in self.phdrs() {
            if t != PT_NOTE { continue }
            let notes = self.bytes(&s)?;
            let mut o = 0usize;
            while o + 12 <= notes.len() {
                let namesz = rd32(notes, o) as usize;
                let descsz = rd32(notes, o + 4) as usize;
                let typ = rd32(notes, o + 8);
                let name_o = o + 12;
                let desc_o = name_o + namesz.next_multiple_of(4);
                let next = desc_o + descsz.next_multiple_of(4);
                if next > notes.len() { break }
                if typ == XEN_ELFNOTE_PHYS32_ENTRY && &notes[name_o..name_o + namesz] == b"Xen\0" {
                    let entry = match descsz {
                        4 => rd32(notes, desc_o) as u64,
                        8 => rd64(notes, desc_o),
                        _ => return Err("PVH entry note has a bad size"),
                    };
                    return u32::try_from(entry).map_err(|_| "PVH entry is above 4 GiB");
                }
                o = next;
            }
        }
        Err("no XEN_ELFNOTE_PHYS32_ENTRY note: kernel has no PVH entry point")
    }
}
