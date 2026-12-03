# Ferrite architecture

Ferrite is a Rust kernel for one machine: an Intel i7-13700 (Raptor Lake, 8 P-cores + 8 E-cores, 24 threads) with an RTX 5090, two NVMe drives and two I225-V NICs. It runs unmodified Linux x86_64 programs, including NVIDIA's closed CUDA userspace, and aims to be faster than Linux on this hardware by supporting nothing else.

## Why binary compatibility with Linux

CUDA's userspace driver (`libcuda.so`) is a closed binary linked against glibc. It talks to the kernel through Linux syscalls, `ioctl`s on `/dev/nvidia*`, `mmap` of device files, and a handful of `/proc` and `/sys` files. Running CUDA therefore requires the Linux x86_64 syscall ABI, so ferrite implements that ABI rather than a new one. A side effect is that no custom toolchain is needed: anything built for `x86_64-unknown-linux-gnu` or `-musl` (rustc, clang, gcc) runs as is.

The ABI is the modern 64-bit one only. There is no i386 compat layer, no vm86, no `uselib`, no `_sysctl`, no a.out. Old calls that musl and glibc still issue on x86_64 (`open`, `stat`, `pipe`, `fork`, `select`, `poll`) are cheap aliases of their modern forms.

## Layers

| Layer | What it is | Language |
|---|---|---|
| Boot loader | A UEFI application that loads the kernel ELF and initramfs, fetches the memory map, ACPI RSDP and the GOP framebuffer, exits boot services and jumps to the kernel. Started by systemd-boot (already on this machine) or firmware directly. Under QEMU the kernel also boots through PVH (`-kernel`) for fast iteration. | Rust (`x86_64-unknown-uefi`) |
| Kernel | One monolithic kernel in one address space. | Rust, a little assembly |
| NVIDIA RM core and UVM | NVIDIA's open `nv-kernel.o` (OS-agnostic, about 2M lines) and `nvidia-uvm`, version-pinned to 620.73.04, linked into the kernel. Ferrite supplies the OS layer they call. | C from NVIDIA; OS layer in Rust |
| init | PID 1: mounts, devices, starts services. | Rust |
| Userspace | Stock Linux binaries: busybox, coreutils, glibc and musl programs, CUDA. | anything |

## Hardware assumptions (and what they remove)

The kernel targets `x86-64-v3` and assumes the features this CPU has, with no fallbacks:

- x2APIC with the TSC-deadline timer: no 8259 PIC, no PIT tick, no xAPIC MMIO, tickless from the start.
- Invariant TSC as the only clocksource, frequency from CPUID 0x15 (or the KVM leaf under QEMU).
- SYSCALL/SYSRET entry, FSGSBASE, PCID/INVPCID, SMEP/SMAP, 1 GiB pages for the direct map, XSAVES for FPU state.
- No KPTI and no speculative-execution mitigations (the host already boots with `mitigations=off`).
- Hybrid cores: the scheduler knows P-cores (CPUs 0–15) from E-cores (16–23) via CPUID 0x1A.

Devices supported natively, in order: serial console (development), UEFI GOP framebuffer console on the iGPU, NVMe, Intel I225-V (igc), xHCI. Nothing else.

## Kernel design

**Entry.** Syscalls, exceptions and interrupts all build the same `TrapFrame` on the task's kernel stack. Syscalls return with SYSRET when RCX/R11 still equal RIP/RFLAGS and fall back to IRET otherwise (signal delivery, sigreturn, execve). The exit path checks one per-thread flags word for pending work; there is no seccomp, audit, tracepoint or context-tracking work on the hot path.

**Memory.** A buddy allocator with per-page refcounts backs everything. All RAM is direct-mapped at `0xffff_8000_0000_0000` with 1 GiB pages. User address spaces are VMAs in a B-tree, demand-paged, with copy-on-write fork and a shared zero page. tmpfs file data lives in page frames, so `mmap` and `execve` map file pages directly (private mappings copy on first write). User copies are one `rep movsb` (FSRM) with a fault fixup; there are no per-access permission walks.

**Scheduling.** Per-CPU run queues, tickless: the TSC-deadline timer is armed only for the next timer or the end of the current slice when another task is waiting. PCID keeps TLB entries across context switches.

**Files.** A VFS with a path-lookup cache (Asterinas lost to Linux on `open` and `stat` for lack of one), tmpfs as root populated from a cpio initramfs, devfs, procfs, sysfs (only what CUDA and common tools read), pipes, Unix sockets, epoll, eventfd, timerfd, signalfd. Block storage on NVMe comes later with an ext4 reader.

**Time.** A vDSO with `clock_gettime`, `gettimeofday`, `time`, `getcpu` and `getrandom`, reading a vvar page with TSC scale factors, so time calls never enter the kernel.

## The NVIDIA path

Research (sources in `docs/research/`) found:

- NVIDIA's open driver splits into an OS-agnostic core (`nv-kernel.o`) and Linux glue. The core imports 437 symbols (`docs/research/nv-kernel-imports-620.73.04.txt`); about 150 are Tegra, ACPI, I2C, NVSwitch and SPDM functions that can be stubbed. The Haiku port replaced the Linux glue with about 5.6k lines of C++ and got Vulkan working; CUDA was never tried there.
- CUDA needs `nvidia-uvm` even for plain `cudaMalloc`: the GPU virtual address space is built through UVM ioctls. UVM is 156k lines and imports 328 Linux symbols; HMM, ATS, peer-to-peer and test code can be compiled out.
- nova (the Rust NVIDIA driver in mainline Linux) has no CUDA path, and the firmware it boots does not match the RM core's version. It is reference reading for the Blackwell boot sequence only.

Plan: build `nv-kernel.o` from the 620.73.04 tag, write its OS layer in Rust (roughly 4–8k lines), compile `nvidia-uvm` against a small Linux-shaped header set with its mm hooks patched to call ferrite directly, and expose `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm` plus the `/proc/driver/nvidia` and `/sys/bus/pci` files libcuda reads. Display stays on the iGPU, so `nvidia-modeset` and `nvidia-drm` are not needed. A Linux kernel-API shim large enough to load `nvidia.ko` unmodified was rejected: it would drag in a large, unstable kernel-internal API, which is exactly the archaic surface we are avoiding.

Testing CUDA needs the real GPU. The 5090 drives the desktop, so this needs either a bare-metal boot of ferrite or a second GPU for VFIO passthrough.

## Validation

Every test runs twice from the same initramfs in the same QEMU/KVM configuration (`-cpu host,+invtsc`, vCPUs pinned to P-cores): once on ferrite, once on the mainline kernel (`/boot/vmlinuz-linux`). Outputs are diffed. Suites, in order: ferrite's own syscall tests (C and Rust, deterministic output), busybox scripts, LTP `syscalls` run by a shell loop, then the gVisor syscall tests once dynamic glibc works. Performance is compared the same way with lmbench-style microbenchmarks (null syscall, context switch, page fault, fork, exec, open/stat, pipe latency).

Real-hardware driver tests go through VFIO. Safe candidates: the unused I225-V port at 04:00.0. Never touched: the root NVMe at 72:00.0 and the host's network port at 05:00.0.

## Milestones

1. Boot under QEMU (PVH), serial console, memory, traps, syscalls, run a static binary.
2. Processes: fork/clone/execve/wait, signals, pipes, tty → interactive busybox shell.
3. Test harness diffing ferrite against mainline; fill syscall gaps until busybox and LTP basics match.
4. Fast paths: vDSO, PCID, XSAVES, path cache; microbenchmarks against Linux.
5. Threads and futexes, dynamic linking (musl, then glibc), epoll, sockets.
6. SMP with per-CPU run queues, P/E-core aware.
7. UEFI boot loader; framebuffer console; NVMe; igc over VFIO.
8. NVIDIA RM core + UVM; CUDA on bare metal.
