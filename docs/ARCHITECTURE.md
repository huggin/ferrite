# Ferrite Architecture

Ferrite is a standalone, `no_std` Ring-0 x86_64 operating system kernel written in Rust (~25k lines including the UEFI loader). It is not a syscall proxy or wrapper around Linux: firmware or QEMU boots Ferrite directly at Ring 0, where it implements the core hardware-to-userspace stack of the Linux x86_64 ABI for modern `x86-64-v3` hardware.

Because it targets unmodified Linux x86_64 binaries (`glibc` and `musl`) while dropping decades of legacy hardware and kernel-internal compatibility layers, Ferrite runs stock Arch Linux userspace (`zsh`, `curl`, `rustc`/`cargo`, `Sway`, `kitty`, `btop`, `fastfetch`, `Mesa llvmpipe`, `aplay`, `lsusb`, `evtest`) while staying lean enough to beat tuned mainline Linux on core microbenchmarks.

---

## Implemented Subsystems (Ring 0 vs. Linux)

### 1. Boot, CPU Bring-Up, and Traps (`arch/`, `loader/`, `vdso/`)
*Linux counterparts: `arch/x86/boot`, `entry_64.S`, `smpboot.c`, `arch/x86/entry/vdso`*

- **Unified PVH entry:** Under QEMU, Ferrite boots directly through Xen PVH (`-kernel`). On UEFI/OVMF, the standalone Rust bootloader ([loader/](../loader/src/main.rs), `uefi-rs` + `ruzstd`) reads the kernel ELF and optionally `.zst`-compressed initramfs from `\EFI\ferrite\`, captures the UEFI memory map, ACPI RSDP, and GOP framebuffer (`efifb=...`), calls `ExitBootServices`, and enters the exact same PVH entry point via a low-memory trampoline. The kernel itself contains zero UEFI runtime code.
- **CPU & SMP:** Brings up long mode, GDT/IDT, x2APIC (with two-step xAPIC→x2APIC transition), tickless TSC-deadline timers, ACPI MADT/MCFG parsing, and secondary CPUs via INIT-SIPI-SIPI (tested to 24 CPUs), identifying hybrid P-cores vs. E-cores via `CPUID 0x1A`.
- **Entry & vDSO:** Syscalls, exceptions, and interrupts all save a unified `TrapFrame`. Fast syscalls return via `SYSRET` and check a single per-thread pending-work flags word; `execve` and signal delivery fall back to `IRET`. A real userspace vDSO ([vdso/](../vdso/vdso.rs)) backed by a shared TSC scale page serves `clock_gettime`, `gettimeofday`, `time`, `getcpu`, and `getrandom` entirely in Ring 3.

### 2. Memory Management (`mm/`)
*Linux counterparts: `mm/page_alloc.c`, `mm/mmap.c`, `mm/memory.c`, `mm/vmalloc.c`*

- **Physical & kernel memory:** All RAM (tested up to 128 GiB layouts) is direct-mapped at `0xffff_8000_0000_0000` using 1 GiB/2 MiB pages (skipping `<4 GiB` MMIO holes). A buddy frame allocator with per-page refcounts and per-CPU order-0 caches backs kernel slabs, `vmalloc`, and `ioremap` (Uncached for MMIO registers, PAT Write-Combining for linear framebuffers).
- **Virtual memory:** Each process owns a 4-level page table (with `PCID`/`INVPCID` to retain TLB entries across context switches) and a B-tree of VMAs supporting demand paging, a shared zero page, copy-on-write `fork`, `mmap`/`munmap`/`mprotect`/`mremap`, and fault-table-protected `rep movsb` (FSRM) user copies.

### 3. Processes, Scheduling, and IPC (`task/`, `syscall/`)
*Linux counterparts: `kernel/sched/`, `kernel/fork.c`, `kernel/futex/`, `fs/exec.c`, `fs/eventpoll.c`*

- **SMP scheduling:** Preemptive per-CPU run queues with work stealing, tickless TSC-deadline preemption, hybrid P-core/E-core wake placement (Intel ITMT order: idle whole P-core → E-core → P-core HT sibling), `MWAIT` idle polling (`TIF_POLLING`-style) to skip wake IPIs, and lock-free remote wake queues.
- **Execution & synchronization:** `clone`/`fork`, dynamic ELF loading (`ld-linux-x86-64.so.2`, `glibc`/`musl` TLS via `FSGSBASE`), POSIX signal delivery and `sigreturn`, per-process private `futex` hash tables, callback-driven `epoll`, `eventfd`, `timerfd`, `signalfd`, `memfd`, pipes, UNIX domain sockets (with `SCM_RIGHTS` fd passing for Wayland), and UNIX98 PTYs (`/dev/ptmx`, `/dev/pts/N`).
- **FPU state:** `XSAVES`/`XRSTORS` with lazy restore on return to userspace (`TIF_NEED_FPU_LOAD`).

### 4. VFS and Synthetic Filesystems (`fs/`, `sysfs.rs`)
*Linux counterparts: `fs/namei.c`, `mm/shmem.c`, `fs/proc/`, `fs/sysfs/`*

- **Root filesystem:** Unpacks a CPIO initramfs into an in-memory `tmpfs` backed directly by page frames (so `mmap` and `execve` map file pages directly, copying on first private write), fronted by a dentry/path-lookup cache.
- **Pseudo-filesystems:** `devtmpfs` (`/dev/*`), `procfs` (`/proc/self/*`, `/proc/stat`, `/proc/meminfo`, `/proc/asound/*`), and `sysfs` (`/sys/bus/pci/*`, `/sys/bus/usb/*` matching the symlink and attribute layout read by `lsusb`, `btop`, `fastfetch`, and `libcuda`).

### 5. Hardware Drivers & Subsystems
*Linux counterparts: `drivers/pci/`, `drivers/video/fbdev/`, `drivers/net/`, `sound/core/`, `drivers/usb/`, `drivers/input/`*

- **PCIe & interrupts (`pci.rs`, `irq.rs`):** ECAM config space enumeration, BAR sizing, MSI (cap `0x05`) and MSI-X (cap `0x11`) routing across a 72-vector pool (`56..=127`), and a hard safety blocklist (matched by vendor/device/subsystem ID) for bare-metal protection.
- **NVMe (`nvme/`):** every command reaches a submission queue through `QueueRing::submit`, which applies `nvme/policy.rs`: a short admin allowlist (no Format, Sanitize, firmware or security commands), Read/Flush anywhere, and Write only inside the namespace's write grant from the command line (`nvme.rw=PARTUUID=` after both GPT copies verify, or `nvme.rw=SERIAL=`). Drives without a grant are read-only, and ext4 mounts them read-only. A queue's DMA buffer belongs to one command until it completes; a timed-out queue is retired. `sync`/`fsync` flush granted drives and poweroff/reboot/panic perform an NVMe normal shutdown.
- **Graphics & console (`fb.rs`, `console.rs`):** Bochs VBE (QEMU) and UEFI GOP (`efifb=`) linear framebuffer at `/dev/fb0` with PAT Write-Combining `mmap`, plus an in-kernel VT102/`TERM=linux` framebuffer console (`fbcon`) with auto 2× HiDPI scaling and a warm-reset RAM panic log ring.
- **Networking (`virtio_net.rs`, `igc.rs`, `inet.rs`):** `virtio-net` (MSI-X, zero-copy RX buffer loans) and Intel I225-V 2.5GbE (`igc`, PCIe VFIO tested), feeding a thin `smoltcp` fork (IPv4/TCP/UDP) with a 64 KiB-MTU loopback fast path.
- **Audio (`sound/`):** Native ALSA character major 116 (`/dev/snd/controlC0`, `/dev/snd/pcmC0D0p`, `/proc/asound/*`), Linux's 20-rule `hw_params` refinement engine, `MMAP_INTERLEAVED` & `RW_INTERLEAVED` rings, xrun recovery, and `virtio-sound-pci` backend behind a hardware-agnostic `pcm::Backend` trait (shaped for Intel HDA next).
- **USB, Input & Storage (`usb/`, `input.rs`, `blk.rs`):** Native xHCI 1.1 host controller (Control, auto-rearming Interrupt IN, 64 KiB scatter-gather chained Bulk TRBs, Isochronous, and USB Hub class `0x09`), USB Core + `sysfs` (`lsusb`), USB HID wired to Linux `evdev` (`/dev/input/eventN`, `evtest`) and the interactive console TTY (`Ctrl-C`/`SIGINT`), and USB Mass Storage (BOT + SCSI) exposing `/dev/sda`.

---

## Key Design Decisions & Rationale

Major subsystems go through a research pass across existing OSes and literature, a written design doc, an adversarial critique pass, and differential testing against mainline Linux (see [docs/research/](research/)):

| Decision | Rationale |
|---|---|
| **Linux x86_64 binary ABI (modern 64-bit only)** | Unmodified `glibc`/`musl` toolchains, Wayland compositors, audio tools, and closed libraries (`libcuda.so`) run with zero porting. Legacy surfaces (`i386`, `vm86`, `a.out`, 8259 PIC, PIT ticks) are omitted; old x86_64 wrappers (`open`, `stat`, `fork`, `poll`) are cheap aliases of modern forms. |
| **Target `x86-64-v3` with no legacy fallbacks** | Relying unconditionally on x2APIC, TSC-deadline, invariant TSC, `PCID`/`INVPCID`, `FSGSBASE`, `XSAVES`, and 1 GiB direct maps removes runtime abstraction layers from every trap, fault, and context switch. |
| **UEFI loader → PVH trampoline** | Chosen over `kexec` (Blackwell GPUs fail FLR on warm handoff and lose GOP), Limine, GRUB, and EFI stub ([bare-metal-boot.md](research/bare-metal-boot.md)). Keeps QEMU and bare metal on one identical kernel entry path with zero UEFI code inside the kernel. |
| **No `io_uring` (`ENOSYS`)** | `libuv`, `tokio`, and standard Linux userspace fall back cleanly to callback-driven `epoll`, avoiding `io_uring`'s large complexity and historical exploit surface ([2026-12-design-research.md](research/2026-12-design-research.md)). |
| **Path-lookup dcache + callback `epoll` + per-process `futex`** | Prevents well-known scaling bottlenecks documented in other clean-slate kernels (e.g., Asterinas's 20–25% `open`/`stat` penalty without a dcache, O(N) `epoll` rescans, and global futex lock contention). |
| **`smoltcp` + zero-copy RX loans** | Reuses a tested TCP state machine rather than spending years re-implementing congestion control, while zero-copy RX loans ([zero-copy-rx.md](research/zero-copy-rx.md)) keep large in-order segments in NIC DMA buffers until `recv()` copies straight to userspace. |
| **ALSA major 116 as the sole audio ABI** | Even modern Linux audio daemons (PipeWire, PulseAudio, JACK) all talk to the kernel through ALSA `/dev/snd/*`. Implementing ALSA's exact ioctl and `hw_params` contract ([sound.md](research/sound.md)) supports both direct `alsa-lib` tools and higher-level audio servers without adding a second sound ABI. |
| **Linear `/dev/fb0` + `llvmpipe` before DRM/KMS** | Gets stock Wayland (`Sway`), GPU-accelerated terminal emulators (`kitty`), and OpenGL ES (`Mesa llvmpipe`) running in days via PAT-WC `/dev/fb0` `mmap` and a thin userspace blit bridge, deferring full DRM/KMS/GEM complexity. |
| **Direct Rust OS layer for NVIDIA RM (`--features nvidia`)** | Instead of building an unstable Linux kernel-module shim to load `nvidia.ko`, Ferrite links NVIDIA's OS-agnostic `nv-kernel.o` core against a small Rust OS layer ([nvidia/PLAN.md](research/nvidia/PLAN.md)), keeping the internal API surface minimal. |

---

## Known Tradeoffs & Architectural Debt

Ferrite optimizes for fast iteration on modern hardware; several areas are deliberately simpler than mainline Linux today and will need deeper infrastructure as bare-metal usage grows:

1. **Allocator & VMA locking concurrency:** The research doc ([2026-12-design-research.md](research/2026-12-design-research.md)) identifies long-term targets — per-VMA locks / CortenMM page-table locking, Bonwick per-CPU slab sheaves, and LLFree lock-free 2 MiB-block frame allocation. Today's buddy + per-CPU order-0 cache + per-process `Mm` lock scales cleanly through 8–24 cores on current workloads, but will contend under high-core-count concurrent `mmap`/fault storms.
2. **No kernel thread / workqueue subsystem:** Deferred work currently runs on IRQ exit, inline in syscalls, or in the idle loop. As seen in `virtio-sound` xrun handling ([sound.md](research/sound.md)), a real `kworker` pool will be needed as NVMe, Intel HDA, USB hotplug, and NVIDIA GSP come online.
3. **Synchronous polling on slow control paths:** High-rate data paths (`virtio-net`, `igc`, `virtio-sound` PCM, xHCI Bulk/Interrupt) are interrupt-driven with waitqueues, while several low-frequency control/probe paths still spin-poll with bounded timeouts.
4. **No persistent on-disk filesystem or hotplug lifecycle:** Everything currently runs from `tmpfs` (with `/dev/sda` exposed as a raw block device), and USB enumeration is boot-time static without full disconnect/reconnect teardown. Native NVMe + an on-disk filesystem (`ext4`/FAT32) and USB hotplug are future milestones.
5. **No DRM/KMS GPU acceleration yet:** Desktop graphics are CPU-rendered: `kernel/src/drm.rs` is a KMS driver (like Linux's `simpledrm`) on the firmware framebuffer, `/dev/dri/card0` with dumb buffers, PRIME and legacy modesetting, which Sway's DRM backend drives with the pixman renderer; `user/inputbridge` feeds it USB input (virtual keyboard/pointer) and GL clients use `Mesa llvmpipe`. No GPU driver provides a display engine yet.
6. **Intentional absence of security isolation:** No UID/GID permission enforcement, `seccomp`, namespaces, cgroups, KASLR, KPTI, or CPU speculative-execution mitigations (`VERW` for E-core RFDS / `BHI_DIS_S`). Performance comparisons therefore always report against both stock and `mitigations=off nokaslr` tuned Linux.

---

## Validation

Every test suite runs twice from the exact same initramfs under identical QEMU/KVM flags (`-cpu host,+invtsc`, pinned CPUs) via [scripts/compare.sh](../scripts/compare.sh): once on Ferrite and once on host mainline Linux, diffing outputs line by line. Additional continuous checks cover syscall/SMP fuzzing (`fuzz.sh`, `fuzz-smp.sh`), ALSA tone/FFT & concurrency regression tests (`sound-smoke.sh`), xHCI/HID/USB-storage tests (`usb-io-smoke.sh`), OVMF UEFI boot (`ovmf-boot.sh`), bare-metal 24-CPU/16 GiB smoke tests (`bare-metal-smoke.sh`), and Stage-2 kernel self-hosting (`selfhost.sh`).
