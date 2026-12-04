# Sound and IO/USB Plan

**Goal (set by owner, 2026-12-03):** Add native Sound and IO/USB subsystems to ferrite using the same research-first, Linux-ABI-compatible methodology as networking and SMP, working in parallel across Antigravity (Track 1: IRQ/MSI prereq + USB/xHCI + HID/evdev + USB Mass Storage/Block IO) and Claude (Track 2: ALSA `/dev/snd/*` + `virtio-sound` + Intel HDA).

## 1. Host & QEMU Hardware Survey (MSI MEG Z690 ACE + QEMU 11.x)

| Subsystem | Bare-Metal Host Hardware | QEMU Equivalent (Identical Spec) | IRQ Mechanism |
|---|---|---|---|
| **USB Host Controller** | Intel 600-Series xHCI (`8086:7ae0`, class `0c0330`), TB4 xHCI (`8086:1138`) | `-device qemu-xhci` (`1b36:000d`, class `0c0330`, xHCI 1.1) | PCI MSI (`0x05`) / MSI-X (`0x11`) |
| **USB HID Input** | Apple USB Keyboard (`05ac:024f`), Razer Wireless Mouse (`1532:007b`) | `-device usb-kbd`, `-device usb-mouse`, `-device usb-tablet` | xHCI Interrupt IN TRBs |
| **USB Storage / Block** | USB 3.2 drives (and NVMe `144d:a80c` / AHCI `8086:7ae2` later) | `-device usb-storage,drive=u0` (BOT + SCSI) | xHCI Bulk IN/OUT TRBs |
| **Sound (Paravirt)** | — | `-device virtio-sound-pci,audiodev=a0` (`1af4:1059`, virtio 1.2) | PCI MSI-X (`0x11`) |
| **Sound (Hardware)** | Intel Z690 HD Audio (`8086:7ad0`, class `040300`), RTX 5090 HDMI (`10de:22e8`) | `-device ich9-intel-hda -device hda-duplex,audiodev=a0` | PCI MSI (`0x05`) |

QEMU audio backends available on host: `wav` (automated CI + FFT sine verification), `pipewire` / `pa` / `alsa` (live host audio playback).

## 2. Shared Prerequisite — Stage 0 (Antigravity, lands first)

Current kernel gaps found during code audit:
1. **MSI vector pool is too small (`irq.rs`, `arch/trap.rs`)**: IDT stubs only exist for vectors `0..64` and `240..256`, leaving only `MSI_COUNT = 8` vectors (`56..=63`). With `virtio-net` + `qemu-xhci` + `virtio-sound` + `intel-hda` + `igc`/`nvidia`, 8 vectors will be exhausted immediately.
   - **Fix**: expand IDT stubs and `irq::MSI` table to vectors **`56..=127`** (72 vectors).
2. **No PCI MSI (cap `0x05`) helper (`pci.rs`)**: `Dev` only implements `enable_msix()` (cap `0x11`). Both Intel Z690 HDA (`8086:7ad0`) / QEMU `ich9-intel-hda` and Intel Z690 xHCI (`8086:7ae0`) use PCI MSI (`cap 0x05`, 32-bit or 64-bit address).
   - **Fix**: add `Dev::enable_msi(&self, vec: u8) -> bool` (handles 64-bit address bit `0x80`, masks INTx bit `0x400`, programs `irq::msi_message(vec)`).
3. **Coherent multi-page contiguous DMA allocation (`mm/frame.rs`)**: xHCI needs aligned contiguous rings/DCBAA/Scratchpads (4 KiB pages suffice for DCBAA, Command Ring, Event Ring, Device Contexts, Transfer Rings, and 4 KiB scratchpads — all naturally page-aligned via `frame::alloc_zeroed()`!).

## 3. Work Division (Zero File Overlap)

### Track 1 — Antigravity (`../ferrite-worktree`, `agy/main`, CPUs 8–15): IO & USB
Owned files: `kernel/src/{arch/trap.rs, irq.rs, pci.rs, input.rs, blk.rs}`, `kernel/src/usb/{mod.rs, xhci.rs, hid.rs, msc.rs}`, `kernel/src/fs/dev.rs`, `kernel/src/sysfs.rs`.

| Stage | Scope | Proof of Life |
|---|---|---|
| **0** | MSI vectors `56..=127` + `pci::Dev::enable_msi()` | Existing tests `30/30` + fuzz pass; ready for Claude fast-forward |
| **1** | **xHCI 1.1 Host Controller** (`usb/xhci.rs`): PCI class `0c0330`, HCRST, DCBAA, MaxScratchpadBufs, Command Ring, Event Ring + ERST + Interrupter 0, MSI-X/MSI IRQ, port reset (`PORTSC` PR -> PED), `ENABLE_SLOT`, `ADDRESS_DEVICE`, `CONFIGURE_ENDPOINT`, Control/Interrupt/Bulk TRB submission & completion waitqueues | `qemu-xhci` boots, raises counted MSI-X/MSI IRQs, resets ports, addresses attached `usb-kbd`, `usb-mouse`, `usb-storage` |
| **2** | **USB Core + Sysfs/usbfs** (`usb/mod.rs`): `GET_DESCRIPTOR` (Device, Config, Interface, Endpoint, Strings), `SET_CONFIGURATION`, `/sys/bus/usb/devices/<name>/{busnum,devnum,speed,descriptors,idVendor,idProduct,manufacturer,product}` + `/dev/bus/usb/001/00N` (major 189) | Unmodified Arch **`lsusb`** lists root hub + QEMU USB Keyboard + Mouse + Mass Storage with real VID:PID & product strings |
| **3** | **Linux `evdev` + USB HID** (`input.rs`, `usb/hid.rs`): `/dev/input/eventN` (major 13, minor `64+N`), `struct input_event` (24B), `EVIOCGVERSION`/`EVIOCGID`/`EVIOCGNAME`/`EVIOCGBIT`/`EVIOCGABS`/`EVIOCGPROP`/`EVIOCGRAB`, `poll`/`epoll`; HID Boot Keyboard (8B reports -> Linux `KEY_*`) + HID Mouse/Tablet (`REL_X/Y`, `ABS_X/Y`, `BTN_*`) | Unmodified Arch **`evtest /dev/input/event0`** prints live key press/release & mouse motion injected via QEMU QMP `send-key` / `input-send-event` |
| **4** | **USB Mass Storage (BOT + SCSI) + Block Layer** (`usb/msc.rs`, `blk.rs`): Bulk-Only Transport (`CBW`/`CSW`) + SCSI `INQUIRY`, `TEST_UNIT_READY`, `READ_CAPACITY_10`, `READ_10`, `WRITE_10`; `/dev/sda` (`BLKGETSIZE64`, `BLKSSZGET`, `read_at`/`write_at`) | Read/write raw sectors on a QEMU USB disk image (`dd` + `sha256sum` verified against host image) + throughput benchmark vs Linux |

### Track 2 — Claude (`.`, `master`, CPUs 0–7): Sound Subsystem
Owned files: `kernel/src/sound/{mod.rs, alsa.rs, virtio_snd.rs, hda.rs}` (plus 1-line `mod sound; sound::init();` hook in `main.rs` on merge, and `/proc/asound` via existing `proc::register_root_entry` + `/dev/snd/*` via `dev::register_chrdev(116, "alsa", ...)`).

| Stage | Scope | Proof of Life |
|---|---|---|
| **1** | **ALSA Character Device Frontend** (`sound/mod.rs`, `sound/alsa.rs`): `AudioDevice` trait + major **116** `/dev/snd/controlC0` (minor 0) & `/dev/snd/pcmC0D0p` (minor 16) + `/proc/asound/{cards,pcm,devices}`. Exact x86_64 ioctls verified against `/usr/include/sound/asound.h`: `CTL_{PVERSION,CARD_INFO,ELEM_LIST,PCM_NEXT_DEVICE,PCM_INFO}`, `PCM_{PVERSION,INFO,TTSTAMP,USER_PVERSION,HW_REFINE,HW_PARAMS,HW_FREE,SW_PARAMS,STATUS,STATUS_EXT,DELAY,HWSYNC,SYNC_PTR,CHANNEL_INFO,PREPARE,RESET,START,DROP,DRAIN,WRITEI_FRAMES}` | Unmodified Arch **`aplay -l`** enumerates card 0 device 0 cleanly |
| **2** | **`virtio-sound-pci` Backend** (`sound/virtio_snd.rs`): reuses `virtio.rs` (`1af4:1059`), 4 queues (`controlq`/`eventq`/`txq`/`rxq`), `R_PCM_INFO` + `SET_PARAMS` (48 kHz S16_LE stereo) + `PREPARE`/`START`/`STOP`/`RELEASE` + streaming DMA PCM buffers on `txq` with MSI-X completion | **`speaker-test -t sine -f 440`** & **`aplay`** via QEMU `-audiodev wav` -> host FFT verifies exact 440 Hz pure tone, zero underruns/clicks |
| **3** | **Intel HD Audio Backend** (`sound/hda.rs`): PCI class `040300` (works on BOTH QEMU `ich9-intel-hda` + `hda-duplex` AND bare-metal Z690 `8086:7ad0`!). `GCTL` reset, `CORB`/`RIRB` codec verb discovery (AFG -> DAC -> Pin widget unmute), `BDL` circular DMA + `SDnCTL` + MSI IRQ | Same **`aplay`** + 440 Hz FFT check passes on `-device ich9-intel-hda -device hda-duplex,audiodev=wav` |
| **4** | **Capture + Latency/Audio Benchmark vs Linux**: optional `pcmC0D0c` capture + period latency / jitter comparison against Linux on identical QEMU config | Report checked in; `compare.sh` 30/30 + fuzz clean |

## 4. Verified Linux x86_64 ABI Notes (Empirically Probed on Host)

- **ALSA (`sound/asound.h`)**:
  - `SNDRV_CTL_VERSION = 0x0002000a`, `SNDRV_PCM_VERSION = 0x00020012`
  - `sizeof(snd_pcm_hw_params) = 608` (`flags@0`, `masks@4`, `intervals@260`, `rmask@512`, `cmask@516`, `info@520`, `msbits@524`, `rate_num@528`, `rate_den@532`, `fifo_size@536`)
  - `sizeof(snd_pcm_sw_params) = 136`, `sizeof(snd_pcm_sync_ptr) = 136`, `sizeof(snd_pcm_status) = 152`, `sizeof(snd_xferi) = 24`
  - Key ioctls: `HW_REFINE = 0xc2604110`, `HW_PARAMS = 0xc2604111`, `SW_PARAMS = 0xc0884113`, `SYNC_PTR = 0xc0884123`, `PREPARE = 0x4140`, `START = 0x4142`, `DROP = 0x4143`, `DRAIN = 0x4144`, `WRITEI_FRAMES = 0x40184150`
- **evdev (`linux/input.h`)**:
  - `sizeof(input_event) = 24` (`tv_sec: i64, tv_usec: i64, type: u16, code: u16, value: i32`)
  - `EVIOCGVERSION = 0x80044501`, `EVIOCGID = 0x80084502`, `EVIOCGNAME(len) = 0x80004506 | (len << 16)`, `EVIOCGBIT(ev, len) = 0x80004520 | (ev) | (len << 16)`, `EVIOCGABS(a) = 0x80184540 | (a)`, `EVIOCGPROP(len) = 0x80004509 | (len << 16)`
- **libusb / `lsusb` (empirically straced on host)**:
  - Scans `/sys/bus/usb/devices/` and reads `busnum`, `devnum`, `speed`, and raw binary `descriptors` (18-byte device descriptor followed by active configuration descriptor blob) for each device.

## 5. Coordination Rules
- CPU split unchanged: Antigravity CPUs `8–15`, Claude CPUs `0–7`.
- Worktrees unchanged: Antigravity edits ONLY `../ferrite-worktree` (`agy/main`); Claude edits ONLY `.` (`master`).
- Stage 0 lands first on `agy/main` so Claude can fast-forward `master` (`8910c27..stage0`) before starting `sound/hda.rs` (which needs `pci::Dev::enable_msi` and >8 MSI vectors).
