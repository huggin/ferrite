# CUDA on ferrite: plan after research and critique

The goal is to run the stock closed userspace (libcuda 620.73.04, glibc-linked) against the RTX 5090 at the same speed as Linux. The plan below replaced the first draft after a research-and-critique pass. The measurements in this file come from that pass, run on this host under Linux.

## What changed and why

**CUDA does not need UVM for ordinary work.** A `/dev/nvidia-uvm` whose `UVM_INITIALIZE` answers `NV_ERR_NOT_SUPPORTED` was tested with a 60-line LD_PRELOAD shim (`uvm-refusing-shim.c`, after [shkhln's FreeBSD shim](https://gist.github.com/shkhln/40ef290463e78fb2b0000c60f4ad797e)). With UVM refused:
- `cudaMalloc`, kernel launches, `cudaMemcpy` and `cudaMallocHost` all worked.
- A PyTorch 2.12 bf16 matmul and a conv both worked.
- Only `cudaMallocManaged` failed, with error 801 ("not supported").

The speed was the same within noise; the desktop shares the GPU, so small differences don't count.

| Measure | With UVM | UVM refused |
|---|---|---|
| Kernel launch | 1.0–1.1 µs | 1.0–1.1 µs |
| Launch + sync | 5.2–5.9 µs | 5.9–6.2 µs |
| H2D, pinned | ~44 GB/s | 40–44 GB/s |
| D2H, pinned | ~54 GB/s | 52–54 GB/s |
| D2D | ~1.29 TB/s | ~1.29 TB/s |
| 64 MB `cudaMalloc` + `cudaFree` | 143–153 µs | 61 µs |

UVM (101k lines of C against about 120 Linux headers) therefore leaves the critical path. It comes back only for managed memory.

**No wholesale rewrite of NVIDIA's Linux glue (43k lines).** Haiku hosts the same RM core with about 2–3k lines of OS layer and panic stubs for everything else ([X547/nvidia-haiku](https://github.com/X547/nvidia-haiku)). The real surface is `nv-kernel.o`'s 437 imports:
- 71 are `libspdm_*` for Confidential Computing, which GeForce lacks.
- About 75 are Tegra, nvswitch or nvlink.
- About 250 remain, and those get written in Rust, using `nv.c`, `nv-mmap.c`, `nv-vm.c` and `os-interface.c` as the reference for behaviour.

`nv_uvm_interface.c` (1,775 lines over `rm_gpu_ops`) is compiled unchanged when UVM arrives.

**What libcuda uses** (strace on this host, `strace-cuda-*.txt`):
- **ioctls:** 285 on `/dev/nvidiactl`, mostly `NV_ESC_RM_ALLOC/CONTROL/FREE/MAP_MEMORY`. These are decoded inside `nv-kernel.o` by `RmIoctl`; the Linux glue handles only about 10 `NV_ESC_*` codes itself. There are 30 more on `/dev/nvidia0`.
- **mmaps:** 23 `MAP_SHARED` maps of nvidiactl and 4 of nvidia0, with UC or WC attributes.
- **Files read:** `/proc/driver/nvidia/params`, `/proc/devices`, `/sys/bus/pci/devices/*/numa_node`, `/sys/devices/system/{cpu/online,memory/block_size_bytes,node/}`, `/proc/self/maps`, `/proc/sys/vm/mmap_min_addr`.
- **Syscalls:** eventfd2, timerfd, poll, futex, clone3, rseq, pipe2, sched_getaffinity, get_mempolicy, and AF_UNIX seqpacket with an abstract bind.
- **Setting:** `ModifyDeviceFiles: 0`, with device nodes created statically.

**Blackwell GSP boot.** It needs `gsp_ga10x.bin` and `ucodes_ga10x.bin`, and it boots through the FSP chain of trust ([nova docs](https://docs.kernel.org/7.3/gpu/nova/core/fsp.html)). The OS must provide:
- PCI config access and BAR0 mapped uncached.
- DMA address equal to the physical address (this host's IOMMU is in identity mode).
- MSI-X (9 vectors).
- Timers, work items, and pinned user pages.

Firmware already places BAR1 (32 GB) at 0x40_0000_0000; ferrite keeps firmware placements.

**Performance-critical OS features** to get right:
- PAT write-combining for user maps of BAR1.
- Pinned user pages that are never moved or split while pinned.
- Contiguous DMA memory.
- MSI-X.
- Fast poll and futex.

## Stages, each with its proof

0. **Reference ioctl traces from Linux** via an LD_PRELOAD recorder. Proof: the logs repeat exactly across runs.
1. **RM core in QEMU with no GPU, imports triaged.** Every import is classed as implement, not-supported, or unreachable on x86 dGPU. Proof: `rm_init_rm()` returns true. Done 2026-12-03 for the init path; the triage is in `imports-triage.md`.
2. **Device layer.** `/dev/nvidiactl` and `/dev/nvidia0`, the ~10 `NV_ESC_*` codes, `rm_ioctl` pass-through, mmap context, `/proc/driver/nvidia/params`, `/proc/devices`, and a refusing `/dev/nvidia-uvm`. Proof: in QEMU with no GPU, `cuInit` returns `CUDA_ERROR_NO_DEVICE` cleanly. Done 2026-12-03: `scripts/cuda-smoke.sh` runs `user/cuda/cuinit.c` through the stock libcuda 620.73.04 and prints `cuInit(0) = 100 CUDA_ERROR_NO_DEVICE`, twice in a row, after libcuda allocated and freed an RM root client and a Confidential Computing object through `rm_ioctl`; `user/cuda/nvdev.c` checks each OS-layer ioctl, the mmap-context refusal and the refusing UVM against `nv.c`. With zero GPUs one RM control (Confidential Computing capabilities) fails its GPU-lock assertion, a case Linux never reaches because `nvidia.ko` won't load without a GPU; `dev.rs` answers it with the all-zero result the control computes for no GPUs.
3. **Real GPU: adapter init and GSP/FSP boot.** Proof: `nvidia-smi -q` on ferrite shows the RTX 5090, the GSP version and a 32 GB BAR1.
4. **CUDA without UVM.** Proof: `user/cuda/t2.cu`, `user/cuda/b.cu` and the PyTorch smoke test match the Linux numbers above.
5. **UVM in C on a ferrite compat layer**, with HMM, ATS and Confidential Computing compiled out. Proof: `cudaMallocManaged` with CPU touch, a GPU kernel, then a CPU read, followed by UVM's built-in tests.

## Hardware for stage 3 onward (owner's decision)

1. **Integrated GPU for the desktop.** Enable the i7-13700's integrated GPU in firmware (it doesn't enumerate now) and move the desktop onto it. The 5090 (IOMMU group 17: only 01:00.0 and 01:00.1) can then go to vfio-pci for a ferrite VM. The 5090 has a known FLR reset bug ([LKML](https://lkml.iu.edu/2604.2/00149.html)), so avoid FLR and expect an occasional host reboot.
2. **Bare-metal boot of ferrite.** Needed for the final speed comparison against Linux.
3. **A second, cheaper NVIDIA GPU.** It covers most RM code, but not the GB20X FSP boot.
