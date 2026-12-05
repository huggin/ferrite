# Clean-Room Rust NVIDIA Driver (`nvdriver`) Architecture Analysis

**Source:** [github.com/nvdriver/nvdriver](https://github.com/nvdriver/nvdriver) (MIT License, Rust Edition 2024, `#![no_std]`, `#![forbid(unsafe_code)]`, zero external crate dependencies).

---

## 1. Why This Changes Ferrite's GPU Strategy

Ferrite's earlier NVIDIA plan ([PLAN.md](PLAN.md)) assumed we had to link NVIDIA's ~2M-line C `nv-kernel.o` binary blob plus ~156k lines of C `nvidia-uvm`, supplying ~437 C-ABI OS imports and ~328 Linux kernel shims.

`nvdriver` eliminates that entire C dependency chain:

| Dimension | Old Path (`nv-kernel.o` + C UVM) | New Path (`nvdriver` `nv-rs-core`) |
|---|---|---|
| Language / Safety | ~2.1M lines of C + weak asm stubs | 100% `#![no_std]`, `#![forbid(unsafe_code)]` Rust Edition 2024 |
| License | Dual MIT/GPL C blob + version-pinned binary | Pure MIT |
| Dependencies | Custom C build + `layout.c` + retpoline thunks | Zero external crates (`nv-rs-core` -> `nv-rs-abi` only) |
| OS Boundary | ~437 opaque RM OS callbacks + 328 UVM Linux hooks | Small safe Rust traits (`RegisterIo`, `RmBackend`, byte-buffer ioctl transport) |
| UVM & KMS/DRM | Separate 156k-line C module (`nvidia-uvm`) | Pure Rust `uvm/`, `drm/`, and `nvkms/` inside `nv-rs-core` |
| Blackwell (`GB202` / RTX 5090) | Requires matching exact 620.x RM headers | Native FSP CoT boot (`fsp.rs`), `GspFwWprMeta` (`gsp_boot.rs`), 64 KiB GSP RPC (`gsp_rpc.rs`), 0-gap R620 controls; RTX 5060 Ti already silicon-verified (+11–12% prefill) |

---

## 2. Core Algorithms & Hardware Flow (Blackwell `GB202` / RTX 5090)

1. **BAR0 Identification & `RegisterIo` Trait (`gpu/registers.rs`):**
   - Everything in `nv-rs-core` accesses hardware strictly through a 2-method trait: `read32(offset: u32)` and `write32(offset: u32, value: u32)` (plus optional non-coherent DMA `publish_cmdq` / `refresh_msgq` hooks, which are no-ops on cache-coherent x86_64 PCIe!).
   - Chip identification reads `NV_PMC_BOOT_0` (`0x0000_0000`) and `NV_PMC_BOOT_42` (`0x0000_0a00`, architecture + implementation IDs — Blackwell `GB202` is arch `0x1b`, impl `0x02`).
2. **FSP Chain-of-Trust Boot of GSP-FMC (`gpu/fsp.rs`):**
   - On Blackwell (`GB202`–`GB207`), the host CPU cannot directly start the GSP RISC-V core (`kfspGspFmcIsEnforced == true`).
   - Wait for FSP readiness (`NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE` at `0x00ad_00bc == 0xff`).
   - Parse the ELF32 `fmc-*.bin` firmware (`image`, `hash`, `publickey`, `signature` sections).
   - Program the coherent sysmem flush register (`NV_PFB_FBHUB0_PCIE_FLUSH_SYSMEM_LO/HI` at `0x008a_1d58` / `0x008a_1d5c`).
   - Construct one 868-byte MCTP+NVDM `NVDM_TYPE_COT` (`0x14`) packet (`COT_VERSION = 2`, SHA-384 hash, 97-byte public key, 96-byte signature, and `GSP_FMC_BOOT_PARAMS` pointing to the coherent sysmem `GspFwWprMeta`) and push it into FSP EMEM channel 0 (`EMEMC=0x008f_2ac0`, `EMEMD=0x008f_2ac4`, `QUEUE_HEAD/TAIL=0x008f_2c00/04`), then read the `NVDM_TYPE_FSP_RESPONSE` (`0x15`) reply from `MSGQ_HEAD/TAIL` (`0x008f_2c80/84`).
3. **Top-Down WPR2 Layout & GSP-RM Boot (`gpu/gsp_boot.rs`):**
   - FSP authenticates and launches GSP-FMC, which builds WPR2 (Write-Protected Region 2) at the top of VRAM from the 256-byte `GspFwWprMeta` (`magic = 0xdc3a_ae21_371a_60b3`, `FRTS = 1 MiB`, `VGA_WORKSPACE = 128 KiB`, `FB_END_RESERVE = 0x22_0000`, radix-3 page table of the GSP-RM ELF in sysmem) and starts GSP-RM.
4. **Live `cmdq`/`msgq` 64 KiB GSP RPC (`gpu/gsp_live.rs`, `gpu/gsp_rpc.rs`):**
   - Shared 4 KiB-element ring buffers in coherent DMA memory synchronized via `NV_PGSP_QUEUE_HEAD_0` (`0x0011_0c00`) and `NV_PGSP_QUEUE_TAIL_0` (`0x0011_0c04`), with circular `LIBOS` log rings (`LOGINIT`, `LOGINTR`, `LOGRM`) for bare-metal diagnostics.
5. **Safe Userspace Transport & In-Tree UVM (`transport.rs`, `uvm/`):**
   - Ferrite's OS adapter copies top-level and nested ioctl buffers from userspace via `mm::uaccess`, calls `nv_rs_core::transport` (`RmAlloc`, `RmControl`, `RmFree`) and `nv_rs_core::uvm::ioctl`, and copies results back — matching unmodified `libcuda.so`, `nvidia-smi`, PyTorch, and `llama.cpp` with zero `unsafe` inside the GPU core.

---

## 3. Staged Integration Plan for Ferrite

1. **Stage 1 (In-Tree Now — `kernel/src/nv_rs.rs`):** Pure-Rust PCIe NVIDIA (`0x10de`) BAR0 `RegisterIo` adapter + non-destructive Blackwell/Ada/Ampere silicon telemetry probe (`PMC_BOOT_0/42`, VRAM size, FSP boot-complete register) — zero C code, zero impact on non-GPU QEMU boots.
2. **Stage 2 (Bare-Metal Bring-Up — Optional `--features nvdriver`):** Shallow-fetch `nvdriver` (`nv-rs-abi` + `nv-rs-core`) via Cargo path dependency; feed `fmc-*.bin` + `gsp-*.bin` straight off our new NVMe `ext4` filesystem; run `fsp.rs` → `gsp_boot.rs` → `gsp_live.rs` on the RTX 5090 and decode `LIBOS` logs onto `fbcon` + RAM ring.
3. **Stage 3 (CUDA & `nvidia-smi`):** Wire `/dev/nvidiactl`, `/dev/nvidia0`, and `/dev/nvidia-uvm` ioctls straight to `nv_rs_core::transport` + `nv_rs_core::uvm`, run unmodified `nvidia-smi` and `cudaMalloc` + GEMM on bare metal.
