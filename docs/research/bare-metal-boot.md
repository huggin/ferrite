# Bare-metal boot plan (research and critique, 2026-12-03)

**Recommendation:** a small Rust UEFI loader (uefi-rs, about 300–400 lines), launched as a one-shot systemd-boot entry. It hands ferrite the same `start_info` struct as PVH plus the GOP framebuffer. kexec is rejected for anything that touches the GPU.

## Host facts (read-only inspection)

- **Board and boot:** MSI MEG Z690 ACE, BIOS 1.E0. systemd-boot 257.7 on the 1 GiB ESP at `/boot` (nvme0n1p1 on the SN850X).
- **Secure Boot:** reported "enabled (user)", but unsigned images run because MSI's image execution policy is "Always Execute" ([BleepingComputer](https://www.bleepingcomputer.com/news/security/msi-accidentally-breaks-secure-boot-for-hundreds-of-motherboards/)).
- **Disk encryption:** the root disk is LUKS with a typed passphrase and no TPM binding. Every return to Arch needs someone at the keyboard.
- **One-shot boot:** `LoaderEntryOneShot` is cleared once read ([systemd.io](https://systemd.io/BOOT_LOADER_INTERFACE/)), so pressing reset returns to Arch.
- **Round trip time:** firmware takes 22 s and the loader 3 s. A ferrite-to-Arch round trip is about 2 minutes plus typing the passphrase, so most work stays in QEMU.
- **Graphics and console:** no integrated GPU is visible, so the GOP framebuffer is on the RTX 5090. Linux sees a 16550A at 0x3f8, but whether the board has a COM header is unconfirmed.

## Paths compared

| Path | Verdict | Reason |
|---|---|---|
| (a) uefi-rs loader | Chosen | Small; already planned in ARCHITECTURE.md; no third-party code on the ESP |
| (b) Limine | Rejected | Its only advantage is SMP startup, and ferrite needs its own INIT-SIPI path for QEMU anyway |
| (c) EFI stub | Rejected | Option (a) built into the kernel image, gaining only `kexec_file_load` |
| (d) kexec | Rejected | Leaves the 5090 used; recovering needs FLR, which is broken on this card and needs a power cycle ([Tom's Hardware](https://www.tomshardware.com/pc-components/gpus/rtx-5090-pro-6000-bug-forces-host-reboot)); no GOP framebuffer |
| (e) GRUB multiboot2 | Rejected | Legacy |

A cold UEFI boot leaves the GPU in the state NVIDIA's RM expects. The GOP framebuffer disappears once RM takes the display.

## Seeing panics

In order of effort:
1. GOP framebuffer console.
2. Port 0x80 codes.
3. A RAM log ring at a fixed address that survives a warm reset (MemoryOverwriteRequestControl=0), replayed at the next ferrite boot.
4. COM1, if the board has a header.
5. UDP logging over the I225-V.

Ferrite must never call `SetVariable` and never write the ESP.

## Stages

| Stage | Work | Test |
|---|---|---|
| 0 | Loader and 64-bit entry, tested in QEMU with OVMF and 64 GB of RAM | Suite passes under OVMF and PVH |
| 1 | Bare-metal hello | Banner on screen; reset returns to Arch |
| 2 | Panic path | Panic visible; ring replayed at next boot |
| 3 | ACPI and timers; IOMMU protected-memory regions cleared | Ticks |
| 4 | PCI with a hard blocklist: never bind 72:00.0 or 02:00.0, never touch 00:1f.5 (SPI flash) | Device list matches `lspci -nn` from Arch |
| 5 | 5090 handed to RM | RM reports VRAM and GSP; `nvidia-smi` |

## Needs the owner's approval

- Writing `EFI/ferrite/loader.efi` and `loader/entries/ferrite.conf` to the ESP, once.
- `bootctl set-oneshot` before each test boot.
- Any BIOS change.
- Each reboot.
