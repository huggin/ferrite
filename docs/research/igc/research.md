# Intel I225-V (igc) driver research

Research for a minimal, fast ferrite driver for the Intel Ethernet Controller I225-V on the build machine: PCI `8086:15f3` revision 03 (B3 stepping), subsystem MSI `1462:7d27`, `ethtool -i` firmware string `1073:8754`. The driver needs bring-up, link, one RX and one TX queue, MSI-X, interrupt moderation, checksum offload and TSO. Written 2026-12-03.

## Sources and how far to trust them

| Short name | What it is | Pinned version |
|---|---|---|
| Linux | `drivers/net/ethernet/intel/igc/*` | [torvalds/linux@0af298e](https://github.com/torvalds/linux/tree/0af298e62e5cff4ebf9bec47b8711177a7e2f115/drivers/net/ethernet/intel/igc) (last igc change 2026-10-29) |
| OpenBSD | `sys/dev/pci/if_igc.c` and Intel shared code `igc_*.c` | [openbsd/src@066ca04](https://github.com/openbsd/src/tree/066ca0402246029ba354678977f972312595a0be/sys/dev/pci) |
| FreeBSD | `sys/dev/igc/*` | [freebsd-src@5d9f991](https://github.com/freebsd/freebsd-src/tree/5d9f99143690dcd18e326937769f03514eee2652/sys/dev/igc) |
| DPDK | `drivers/net/intel/e1000/igc_*` | [DPDK/dpdk@d9271d8](https://github.com/DPDK/dpdk/tree/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000) |
| illumos | `usr/src/uts/common/io/igc/*` (Oxide, 2024) | [illumos-gate@9ea1126](https://github.com/illumos/illumos-gate/tree/9ea1126e6104fa37c38fc8fec55f825a1ee7a196/usr/src/uts/common/io/igc) |
| I210 DS | Intel Ethernet Controller I210 Datasheet, order 333016-011 rev 3.7 | [mirror PDF](https://ipng.ch/assets/fitlet2/i210_ethernet_controller_datasheet-257785.pdf) |
| Local | `lspci -vvv`, `ethtool` on this machine's `enp5s0` (05:00.0) and 04:00.0 | 2026-12-03 |

Line numbers below refer to the pinned versions. Linux file links use the prefix `https://github.com/torvalds/linux/blob/0af298e62e5cff4ebf9bec47b8711177a7e2f115/drivers/net/ethernet/intel/igc/`, written as `L:<file>`.

**The I225 datasheet is not public.** Intel lists the I225/I226 datasheet as Resource & Design Center document 596659, behind an NDA login ([Intel community thread](https://community.intel.com/t5/Embedded-Connectivity/Datasheet-for-Intel-I225/m-p/1201164)); a third-party copy (doc.inmys.ru) returned HTTP 401. Intel's I225 specification update (errata) was not found publicly either. The illumos driver's theory comment says the same: "There is not a good datasheet for the MAC that we've been able to find for this part" ([illumos igc.c](https://github.com/illumos/illumos-gate/blob/9ea1126e6104fa37c38fc8fec55f825a1ee7a196/usr/src/uts/common/io/igc/igc.c), header comment). Linux comments cite an "I225/I226 SW User Manual" (`L:igc_defines.h` L425, L445) that is also not public. This document therefore uses Linux as the behavioural reference and the public **I210** datasheet for bit semantics where the register layout matches. Anything taken only from the I210 is labelled "(I210 DS)"; those semantics are very likely but **UNCONFIRMED for I225**.

### Facts from this machine

- Two I225-V ports, both rev 03. `enp5s0` (05:00.0) links at 2500 Mb/s with Linux igc. `ethtool -i` shows `firmware-version: 1073:8754`: Linux prints NVM word 5 and the gPHY firmware register (PHY reg 0x1E) as `%x:%x` (`L:igc_ethtool.c` L144-154). Reading `0x1073` as NVM "1.73" follows Intel's hex-digit convention but is **UNCONFIRMED**.
- BAR0: 1 MiB, 32-bit, registers. BAR3: 16 KiB, MSI-X table at offset 0, PBA at offset 0x2000. MSI-X `Count=5`.
- PCIe Gen2 x1 (5 GT/s), MaxPayload 256, MaxReadReq 512. ASPM disabled. The L1 PM Substates capability advertises **no L1.2** (`PCI-PM_L1.2- ASPM_L1.2-`). PTM requester capable, disabled.
- `large-receive-offload: off [fixed]`, so no LRO/RSC (see B.6). Ring default 256, maximum 4096. `rx-usecs: 3` (adaptive conservative mode). EEE disabled.

---

## A. Bring-up sequence

Linux's order (probe, then `__igc_open`) condensed. `L:igc_main.c` `igc_probe()` L7120-7390, `igc_reset()` L79-125, `__igc_open()` L6194-6268, `igc_configure()` L4161-4194, `igc_up` L5113-5148. Reset itself: `L:igc_base.c` `igc_reset_hw_base()` L19-59 and `igc_init_hw_base()` L305-335.

1. **PCI.** Enable memory space and bus mastering. Linux sets a 64-bit DMA mask and calls `pci_enable_ptm()` (L7146); ferrite should leave PTM off (E.3).
2. **Mask everything.** `IMC = 0xFFFFFFFF` (`igc_reset_hw_base` L32). With MSI-X, also `EIMC` for the vectors in use (`igc_irq_disable()` L4329-4343); OpenBSD writes `EIMC = 0xFFFFFFFF; EIAC = 0; IMC = 0xFFFFFFFF` ([if_igc.c](https://github.com/openbsd/src/blob/066ca0402246029ba354678977f972312595a0be/sys/dev/pci/if_igc.c) `igc_disable_intr()` L1782-1791).
3. **Stop DMA mastering.** `CTRL |= GIO_MASTER_DISABLE (bit 2)`, poll until `STATUS.GIO_MASTER_ENABLE (bit 19)` reads 0, up to 800 × 2 ms (`L:igc_mac.c` `igc_disable_pcie_master()` L21-45). The comment says this prevents the PCIe bus sticking if a TLP is in flight at reset.
4. **Stop RX/TX.** `RCTL = 0`, `TCTL = PSP (0x8)`, flush with a `STATUS` read, sleep 10-20 ms (`igc_reset_hw_base` L34-38).
5. **Port reset.** `CTRL |= RST (bit 26, 0x04000000)`. Linux used `DEV_RST (bit 29)` for a while and reverted because "certain HW values are not reset to default by CTRL[29]" ([commit e377a063e2c2](https://github.com/torvalds/linux/commit/e377a063e2c2)). Then poll `EECD.AUTO_RD (bit 9)` up to 10 × 1-2 ms (`L:igc_mac.c` `igc_get_auto_rd_done()` L637-655). Linux polls immediately; the I210 DS §4.3.1 says to wait **at least 3 ms** after setting `CTRL.RST` before touching any register. Do the 3 ms wait.
6. **Mask again and clear.** `IMC = 0xFFFFFFFF`, read `ICR` (L55-56). The I210 DS §4.5.4 also says to disable interrupts again after reset.
7. **Take ownership from firmware.** `CTRL_EXT |= DRV_LOAD (bit 28)` (`igc_get_hw_control()` L171-180).
8. **MAC address.** Read `RAL0` (0x5400) and `RAH0` (0x5404). Hardware loads them from NVM at reset; Linux reads them, not the NVM (`L:igc_nvm.c` `igc_read_mac_addr()` L83-102). Byte order: `RAL0` bytes 0-3 = MAC[0..3], `RAH0` bits 15:0 = MAC[4..5], `RAH.AV` = bit 31. The NVM checksum check (`igc_validate_nvm_checksum_i225`, only when `EECD.FLASH_DETECTED_I225`, bit 19) can be skipped.
9. **Packet buffers.** Linux writes `RXPBS = 0x000000A2` (34 KB RX, 2 KB BMC-to-OS) and `TXPBS = 0x04000014` (20 KB TX queue 0, 4 KB OS-to-BMC) at probe (L7286-7287; values from `L:igc_defines.h` L426-448). Whether these match the reset defaults is **UNCONFIRMED**, so write them.
10. **Disable EEE.** `IPCNFG (0x0E38) &= ~0x1C` (EEE advertisement for 2.5G/1G/100M, bits 4/3/2) and `EEER (0x0E30) &= ~0x00070000` (TX_LPI_EN bit 16, RX_LPI_EN bit 17, LPI_FC bit 18). Linux has done this by default since 2020 ([commit 93ec439abeef](https://github.com/torvalds/linux/commit/93ec439abeef): "Disable the feature by default"; `igc_probe` L7345-7348, `L:igc_i225.c` `igc_set_eee_i225()` L506-555). It writes these on every reset, which suggests the NVM can enable them. Do this **before** restarting autonegotiation because IPCNFG controls what the PHY advertises.
11. **Receive filters.** `RAL0/RAH0` written back with `AV`, with a `STATUS` read after each half because "some bridges will combine consecutive 32-bit writes" (`L:igc_mac.c` `igc_rar_set()` L320-345). `RAL/RAH[1..15] = 0`. `MTA[0..127]` (0x5200) = 0 (`igc_init_hw_base` L311-322).
12. **RFCTL errata bit.** `RFCTL (0x5008) |= IPV6_EX_DIS (bit 16)`, "disable IPv6 options as per hardware errata" (`L:igc_base.c` `igc_rx_fifo_flush_base()` L365-368). The rest of that function runs only when `MANC.RCV_TCO_EN` (bit 17) is set, i.e. with manageability; on this consumer I225-V, read `MANC` once and skip the flush if the bit is clear.
13. **PHY reset** (`L:igc_phy.c` `igc_phy_hw_reset()` L160-209). Skip if `MANC.BLK_PHY_RST_ON_IDE (bit 18)` is set. Take the PHY semaphore (A.2). `CTRL |= PHY_RST (bit 31)`, flush, wait 100 µs, restore `CTRL`, flush, wait 100-150 µs, poll `PHPM (0x0E14) bit 8 RST_COMPL` up to 10 000 × 1 µs, wait 100 µs, release. Linux does this at probe "because firmware [can leave] the PHY's page select register" non-zero (`igc_init_phy_params_base` L194-199) and again in `igc_power_up_link()` at open (L132-139).
14. **PHY power-up.** Read PHY reg 0 (BMCR), clear bit 11 (power-down), write back (`igc_power_up_phy_copper()` L109-117). This matters: Linux's `igc_down`/`remove` powers the PHY down, so after a warm reboot from Linux the PHY can be off.
15. **MAC link control** (`L:igc_base.c` `igc_setup_copper_link_base()` L111-148). `CTRL &= ~(FRCSPD bit 11 | FRCDPX bit 12 | SPEED 10:8 | FD bit 0)`, `CTRL |= SLU (bit 6)`. OpenBSD's shared code also clears `PHPM.GO_LINKD (bit 5)` here ([igc_i225.c](https://github.com/openbsd/src/blob/066ca0402246029ba354678977f972312595a0be/sys/dev/pci/igc_i225.c) `igc_setup_copper_link_i225()` L346-366); Linux does not.
16. **Autonegotiation** (`L:igc_phy.c` `igc_phy_setup_autoneg()` L216-390, `igc_copper_link_autoneg()` L429-482). Linux always writes the advertisement and restarts; it does not rely on the PHY's power-on default. Default advertisement is `0xAF` = 10H, 10F, 100H, 100F, 1000F, 2500F (`igc_probe` L7300):
    - PHY reg 4 (ANAR): set 0x0020 (10HD), 0x0040 (10FD), 0x0080 (100HD), 0x0100 (100FD); pause bits 0x0400 (PAUSE) and 0x0800 (ASM_DIR) for full flow control.
    - PHY reg 9 (1000BASE-T control): set 0x0200 (1000FD), clear 0x0100 (1000HD).
    - MMD 7 register 0x0020 (MultiGBASE-T AN control): set bit 7 (0x0080) for 2.5G FD.
    - PHY reg 0 (BMCR) `|= 0x1000 (AN enable) | 0x0200 (restart AN)`.
    - Linux does not wait for AN to finish (`autoneg_wait_to_complete` is never set). Whether the PHY starts AN with a usable advertisement on its own after reset is **UNCONFIRMED**; write it.
17. **Flow control registers** (`L:igc_mac.c` `igc_setup_link()` L119-170, `igc_set_fc_watermarks()` L82-110; values from `igc_reset` L86-102). `FCT (0x0030) = 0x8808`, `FCAH (0x002C) = 0x0100`, `FCAL (0x0028) = 0x00C28001`, `FCTTV (0x0170) = 0xFFFF`. For MTU 1500 (max frame 1522): high water = `(34 << 10) − (1522 + 9728)` rounded down to 16 = 0x5C00, low = 0x5BF0. `FCRTH (0x2168) = 0x5C00`, `FCRTL (0x2160) = 0x5BF0 | XONE (bit 31)`. To run without flow control, write both thresholds 0 and leave the ANAR pause bits clear.
18. **Rings, RX/TX enable, interrupts:** sections B, C, D. Linux's order in `igc_configure()`: DRV_LOAD, RCTL filter bits + RLPML, TCTL (EN, with `TXDCTL0 = 0` first), MRQC/RXCSUM, RCTL (EN, with `RXDCTL0 = 0` first), MAC filter, TX rings, RX rings, RX FIFO flush, RX buffer fill + RDT. Then MSI-X setup, `ICR` read, interrupt enable (`igc_up` L5121-5144).
19. **Link up** (A.4).

### A.2 Semaphores: when they are needed

Two-level lock (I210 DS §4.6.1; `L:igc_i225.c` `igc_get_hw_semaphore_i225()` L41-104, `igc_acquire_swfw_sync_i225()` L110-150, `igc_release_swfw_sync_i225()` L156-181):

1. Read `SWSM (0x5B50)`; the read sets `SMBI` (bit 0), and reading it as 0 means you now own it. Retry ~0.5 ms apart.
2. Set `SWSM.SWESMBI` (bit 1), read back; owned if it stayed set.
3. Read `SW_FW_SYNC (0x5B5C)`. Resource bits: `EEP_SM` bit 0 (NVM), `PHY0_SM` bit 1 (PHY); firmware's copy is the same bit shifted left 16. If both SW and FW bits are clear, set the SW bit.
4. Clear `SMBI` and `SWESMBI` (`igc_put_hw_semaphore()`, `L:igc_mac.c` L712-722). Release later by repeating steps 1-2, clearing the SW bit, then step 4.

Linux takes `PHY0_SM` around **every** MDIC access to a standard PHY register (`igc_read/write_phy_reg_gpy()`, `L:igc_phy.c` L716-770) and around the PHY reset. MMD (Clause 45) access is four Clause 22 writes, each separately locked, with no lock across the sequence (`__igc_access_xmdio_reg()` L652-686). NVM access uses `EEP_SM`; a minimal driver never reads the NVM. Linux also allows one forced clear of a stuck `SMBI` per load (`clear_semaphore_once`, `L:igc_base.c` L169-171). Whether firmware on a non-manageability I225-V ever holds the PHY is **UNCONFIRMED**; keep the lock, since PHY access happens only at bring-up and on link events.

### A.3 MDIC (PHY access)

`MDIC (0x0020)`: data bits 15:0, register bits 20:16, PHY address bits 25:21, opcode bits 27:26 (`0x04000000` write, `0x08000000` read), READY bit 28, ERROR bit 30 (`L:igc_defines.h` L703-712). Write the command, then poll every 50 µs up to 1920 times (96 ms) for READY, then check ERROR (`igc_read_phy_reg_mdic()` L540-590). **PHY address is 0**: no driver sets `phy->addr` (Linux, OpenBSD, FreeBSD), so the field is always zero. MMD access: write reg 13 = devad, reg 14 = address, reg 13 = `0x4000 | devad`, then read/write reg 14, then reg 13 = 0 (`__igc_access_xmdio_reg()` L652-686).

### A.4 Link status

- Linux decides "link up" from **PHY BMSR** (reg 1, bit 2), read twice because the bit latches low (`igc_phy_has_link()` L64-103), only after an LSC interrupt sets `get_link_status` (`L:igc_mac.c` `igc_check_for_copper_link()` L355-410). OpenBSD reads **`STATUS.LU` (bit 1)** after the same PHY check ([if_igc.c](https://github.com/openbsd/src/blob/066ca0402246029ba354678977f972312595a0be/sys/dev/pci/if_igc.c) `igc_update_link_status()` L1624-1657). `STATUS.LU` is a cheap MMIO read with no semaphore and is enough for ferrite.
- **Speed** from `STATUS (0x0008)` (`igc_get_speed_and_duplex_copper()` L668-706): bit 0 FD; bit 6 = 100; bit 7 = 1000; at 2.5G **both** bit 7 and bit 22 are set. So check bit 22 first. Neither bit 6 nor 7 = 10 Mb/s.
- **On link up**, Linux also: sets `TCTL.COLD = 63` (bits 21:12) (`igc_config_collision_dist()` L421-432); resolves pause from ANAR/ANLPAR and writes `CTRL.TFCE (bit 28)` / `RFCE (bit 27)` (`igc_config_fc_after_link_up()` L443-635); programs LTR (E.6); at 1000 Mb/s only, waits up to 2 s (20 × 100 ms) for PHY reg 10 bit 12 "remote receiver OK" before reporting carrier (`igc_watchdog_task()` L5911-5926).
- **Debounce.** After an LSC while the carrier is up, Linux reports link down for at least one watchdog pass and re-checks after 1 s (`IGC_FLAG_NEED_LINK_UPDATE`, `igc_has_link()` L5793-5818 and `igc_watchdog_task()` L5843-5848). The code gives no reason; the likely purpose is to rerun speed-dependent setup when the link renegotiates faster than the watchdog notices. **UNCONFIRMED**.

---

## B. RX

### B.1 Registers (queue n, stride 0x40)

| Register | Offset | Linux value for queue 0 | Notes |
|---|---|---|---|
| RXDCTL | 0xC028 | 0 first, then `0x02040808` | PTHRESH 4:0 = 8, HTHRESH 12:8 = 8, WTHRESH 20:16 = 4, ENABLE bit 25, SWFLUSH bit 26 (`L:igc.h` L492-498) |
| RDBAL / RDBAH | 0xC000 / 0xC004 | ring DMA address | Linux allocates ring memory 4 KiB aligned (`igc_setup_rx_resources()` L568-569); HW ignores the low 4 bits (I210 DS §7.1.4.5) |
| RDLEN | 0xC008 | count × 16 | must be a multiple of 128 bytes, i.e. count multiple of 8 |
| RDH / RDT | 0xC010 / 0xC018 | 0 / 0, then RDT = filled count | |
| SRRCTL | 0xC00C | `0x02000402` | BSIZEPKT bits 6:0 in **1 KiB** units (2 = 2 KiB); BSIZEHDR bits 13:8 in 64 B units (4, unused in one-buffer mode); DESCTYPE bits 27:25 = 1 (advanced, one buffer); DROP_EN bit 31 (`L:igc_base.h` L89-97) |
| RCTL | 0x0100 | read-modify, `|= EN | BAM | SECRC | LPE`, clear MO, LBM, SBP, BSIZE | EN bit 1, SBP 2, UPE 3, MPE 4, LPE 5, LBM 7:6, RDMTS 9:8, MO 13:12, BAM 15, BSIZE 17:16, VFE 18, DPF 22, PMCF 23, SECRC 26 (`L:igc_defines.h` L352-409) |
| RXCSUM | 0x5000 | `|= PCSD (bit 13) | CRCOFL (bit 11)` | IPOFL (bit 8) and TUOFL (bit 9) "default to 1" per Linux (`igc_setup_mrqc()` L803-813). PCSD only selects RSS hash vs IP-ID/fragment checksum in write-back dword 1; it does not turn off L3/L4 checking |
| RLPML | 0x5004 | 9728 (0x2600), or 2032 when the frame fits a build_skb buffer | used with `RCTL.LPE` (`igc_set_rx_mode()` L4150-4154) |
| MRQC | 0x5818 | RSS enabled even with one queue | `igc_setup_mrqc()` L783-834; ferrite can leave MRQC at 0 (no RSS) |

Linux's order per ring (`igc_configure_rx_ring()` L632-715): `RXDCTL = 0`; RDBAL, RDBAH, RDLEN; `RDH = 0`, `RDT = 0`; SRRCTL; clear descriptor 0's length; `RXDCTL = thresholds | ENABLE`. Buffers are added and RDT written afterwards (`igc_alloc_rx_buffers()` L2253-2306). DPDK writes RDH/RDT only after `RCTL.EN` ([igc_txrx.c](https://github.com/DPDK/dpdk/blob/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000/igc_txrx.c) `igc_rx_init()` L1002-1243, "This needs to be done after enable"). Safe order for ferrite: configure ring, enable RXDCTL, set `RCTL.EN`, fill, then write RDT.

For MTU 1500 a minimal driver can clear `RCTL.LPE` and skip RLPML: every frame (≤ 1522 B with a VLAN tag) fits one 2 KiB buffer. That LPE=0 drops longer frames is from the I210 DS and **UNCONFIRMED** for I225.

### B.2 Advanced RX descriptor, read format (software writes)

| Bytes | Field |
|---|---|
| 0-7 | Packet buffer address (LE u64). Bit 0 is A0, or No-Snoop if `RXCTL.RXdataWriteNSEn` (I210 DS §7.1.4.2.1); keep buffers aligned |
| 8-15 | Header buffer address. Unused in one-buffer mode; **bit 0 overlaps DD** after write-back. Write 0 |

### B.3 Write-back format (hardware writes)

Bit numbers per the I210 DS Table 7-10 / 7-13 / 7-15, matching the Linux union `igc_adv_rx_desc` (`L:igc_base.h` L57-87):

| Bytes | Field |
|---|---|
| 0-3 (dword 0) | bits 3:0 RSS type; bits 16:4 packet type; 20:19 HDR_LEN[11:10]; 30:21 HDR_LEN[9:0]; 31 SPH |
| 4-7 (dword 1) | RSS hash if `RXCSUM.PCSD = 1`, else IP ID (bytes 4-5) and fragment checksum (bytes 6-7) |
| 8-11 (dword 2) | Extended status bits 19:0, extended errors bits 31:20 |
| 12-13 | Packet length (bytes in this buffer) |
| 14-15 | VLAN tag (if stripped) |

Status (dword 2): **DD** bit 0; **EOP** bit 1; VP 3; **UDPCS** 4; **L4I** 5 (Linux calls it TCPCS, 0x20); **IPCS** 6; PIF 7; VEXT 9; UDPV 10; LLINT 11; STRIPCRC 12; TSIP 15 (timestamp prepended, only with RX timestamping); TS 16; LB 18; MC 19. Errors: HBO bit 23; **L4E bit 29**; **IPE bit 30**; **RXE bit 31** (`L:igc_defines.h` L370-387).

Checksum handling:
- Linux (`igc_rx_checksum()` L1743-1781): if `IXSM (bit 2)` → no verdict (bit 2 is reserved in the I210 advanced format, so it is never set there); if `L4E | IPE` → let the stack verify; else if `TCPCS | UDPCS` (bits 5, 4) → checksum good.
- OpenBSD (`igc_rx_checksum()` L1444-1462): `IPCS && !IPE` → IPv4 header good; `(TCPCS | UDPCS) && !L4E` → L4 good.
- Drop the frame if `RXE` is set (`igc_cleanup_headers()` L2150-2168).

### B.4 Completion detection and recycling

- **Linux checks length, not DD.** `size = wb.upper.length; if (!size) break; dma_rmb();` (`igc_clean_rx_irq()` L2627-2637). On refill it writes `pkt_addr` and zeros only the *next* descriptor's length field (`igc_alloc_rx_buffers()` L2276-2292); the stale status from the last write-back stays.
- **DPDK and OpenBSD check DD.** They must clear it: DPDK writes `hdr_addr = 0` on every refill ([igc_txrx.c](https://github.com/DPDK/dpdk/blob/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000/igc_txrx.c) `igc_recv_pkts()` L320); OpenBSD zeroes `status_error` (`igc_rxeof()` L1328). Either works: if ferrite polls DD, it must zero bytes 8-15 when it hands a descriptor back. Read the status first, then a read barrier, then the other fields.
- **Tail updates are batched.** Linux returns buffers in groups of 16 (`IGC_RX_BUFFER_WRITE`, `L:igc.h` L532). DPDK writes RDT once `nb_hold > rx_free_thresh (32)`, with RDT = last processed − 1 "to guarantee that the RDT register is never equal to the RDH register" (L392-402). Linux always leaves one descriptor unused (`igc_desc_unused()`, `L:igc.h` L688-694).
- **Buffers.** Linux uses 2 KiB buffers as halves of a 4 KiB page and flips between them (`igc_rx_buffer_flip`, `igc_can_reuse_rx_page()` L2075-2117), so a page is reused when the stack has released the other half. illumos uses one contiguous buffer sized to the max frame, rounded to 1 KiB ([igc.c header](https://github.com/illumos/illumos-gate/blob/9ea1126e6104fa37c38fc8fec55f825a1ee7a196/usr/src/uts/common/io/igc/igc.c), "RX Data Path Design"). For ferrite: fixed 2 KiB buffers, SRRCTL.BSIZEPKT = 2, MTU 1500, one descriptor per frame.
- **Multi-buffer frames.** If a frame exceeds BSIZEPKT the hardware continues in the next descriptor; only the last has EOP, and checksum status is valid only in the last (I210 DS Table 7-14). Linux chains them (`igc_is_non_eop()` L2119-2134). With 2 KiB buffers and LPE off this never happens.

### B.5 Thresholds and write-back

RXDCTL WTHRESH = 4 (Linux, DPDK, OpenBSD, FreeBSD all use 8/8/4). Write-back happens when WTHRESH descriptors accumulate or the vector's EITR timer expires (I210 DS §7.1.4.4); this is why RX completion latency is tied to EITR.

### B.6 LRO/RSC

**I225 has no RSC/LRO.** Confirmed: `ethtool -k` on this machine shows `large-receive-offload: off [fixed]`; no RSC register exists in any igc header; the I210 feature table lists RSC "N" for I210, I211 and I350 (I210 DS Table 1-6). Receive aggregation has to be software GRO.

---

## C. TX

### C.1 Registers (queue n, stride 0x40)

| Register | Offset | Linux value | Notes |
|---|---|---|---|
| TXDCTL | 0xE028 | 0, flush, then `0x02100108` | PTHRESH 4:0 = 8, HTHRESH 12:8 = 1, WTHRESH 20:16 = 16, ENABLE bit 25 (`igc_configure_tx_ring()` L735-765; masks `L:igc.h` L500-515) |
| TDLEN | 0xE008 | count × 16 | multiple of 128 bytes |
| TDBAL / TDBAH | 0xE000 / 0xE004 | ring address | |
| TDH / TDT | 0xE010 / 0xE018 | 0 / 0 | setting ENABLE also initialises head and tail (I210 DS §8.12.15) |
| TCTL | 0x0400 | `|= EN | PSP | RTLC | CT=15`, later COLD=63 → 0x0103F0FA | EN bit 1, PSP bit 3, CT 11:4, COLD 21:12, RTLC bit 24 (`igc_setup_tctl()` L884-905, `L:igc_defines.h` L334-339) |
| TIPG | 0x0410 | never written by Linux | IPGT bits 9:0; see E.2 |

TXDCTL bits 22-24 are reserved on I225/I226. Old FreeBSD/OpenBSD code set bit 22 ("must always be 1"), bit 24 (GRAN) and bit 25 labelled "LWTHRESH", copied from e1000; on igc bit 25 is the queue enable ([FreeBSD commit e2aff50727cb](https://github.com/freebsd/freebsd-src/commit/e2aff50727cb), 2026-08-08). OpenBSD still writes those bits (`igc_initialize_transmit_unit()` L1957-1965). Use the Linux layout.

The legacy aliases at 0x3800 + 0x100·n (TDBAL etc.) and 0x2800 + 0x100·n (RX), used by the BSD shared code for queues 0-3 ([openbsd igc_regs.h](https://github.com/openbsd/src/blob/066ca0402246029ba354678977f972312595a0be/sys/dev/pci/igc_regs.h) L128-141), evidently work since OpenBSD runs on them. Use the 0xC000/0xE000 block like Linux.

### C.2 Advanced data descriptor (DTYP = 0011)

| Bytes | Field |
|---|---|
| 0-7 | Buffer address |
| 8-11 `cmd_type_len` | DTALEN bits 15:0 (this buffer); I225 timestamp register select 17:16 and MAC_TSTAMP 19 (leave 0); DTYP 23:20 = 0x3 (`0x00300000`); DCMD: **EOP** bit 24, **IFCS** bit 25, **RS** bit 27, **DEXT** bit 29, VLE bit 30, **TSE** bit 31 (`L:igc_base.h` L44-53) |
| 12-15 `olinfo_status` | STA 3:0 (DD comes back in bit 0); IDX 6:4 (context slot); POPTS 13:8: **IXSM** bit 8, **TXSM** bit 9; **PAYLEN** 31:14 |

Write-back: bytes 12-15 bit 0 = DD (`wb.status`); the rest is not useful without timestamping. PAYLEN is the whole frame length without TSO, and the payload only (frame − headers) with TSO (`igc_tx_map()` L1310-1420 passes `skb->len - hdr_len`). Only EOP, RS, DEXT, DTALEN, address and DTYP are read from descriptors after the first of a packet (I210 DS §7.2.2.3 note). Linux caps one descriptor at 32 KiB (`IGC_MAX_DATA_PER_TXD`, `L:igc.h` L575-576).

Base command per data descriptor: `DTYP_DATA | DEXT | IFCS` (`igc_tx_cmd_type()` L1253-1287), plus `EOP | RS` on the last one (`IGC_TXD_DCMD`, `L:igc.h` L798).

### C.3 Context descriptor (DTYP = 0010)

| Bytes | Field |
|---|---|
| 0-3 `vlan_macip_lens` | IPLEN bits 8:0; MACLEN bits 15:9; VLAN tag bits 31:16 |
| 4-7 | launch time (TSN only; write 0). Was `seqnum_seed` on older parts |
| 8-11 `type_tucmd_mlhl` | TUCMD: IPV4 bit 10 (`0x400`); L4T bits 12:11 (UDP 0, TCP `0x800`, SCTP `0x1000`); DTYP 23:20 = 0x2 (`0x00200000`); DEXT bit 29 |
| 12-15 `mss_l4len_idx` | IDX bits 6:4; bit 7 TSN "first" flag (TSN only); L4LEN bits 15:8; MSS bits 31:16 |

Sources: `L:igc_base.h` L27-33, `L:igc_defines.h` L329-332 and L733-736, I210 DS §7.2.2.2. Limits (I210 DS): MACLEN 14-127, IPLEN 20-511, L4LEN 12-255, MACLEN + IPLEN + L4LEN ≤ 512, MSS 1-9216, and TSE requires TXSM. DPDK enforces the same 512 / 9216 ([igc_txrx.c](https://github.com/DPDK/dpdk/blob/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000/igc_txrx.c) L73-74, `check_tso_para()` L1391-1401).

**How many context slots?** Sources disagree. DPDK keeps two cached contexts per queue and selects with IDX 0/1 (`what_advctx_update()` L1408-1436, L1680, L1912); the I210 DS says "2 available register context sets per queue". illumos believes "there is only one TX context for each TX queue". Linux never caches: it writes a fresh context descriptor in front of **every** packet that needs checksum or TSO, with IDX = 0 (`igc_tx_ctxtdesc()` L1142-1169; the per-ring IDX flag `IGC_RING_FLAG_TX_CTX_IDX` is never set). Safest for ferrite: IDX = 0 always; emit a context descriptor only when MACLEN/IPLEN/L4LEN/MSS/L4T change from the last one sent on this ring, and always before a TSO packet.

### C.4 Checksum offload (no TSO)

Linux `igc_tx_csum()` L1171-1214:
- Context: MACLEN = L3 offset, IPLEN = L4 start − L3 offset, L4T = TCP (`0x800`) or UDP (0). Linux does **not** set TUCMD.IPV4 here and does not request IXSM: the stack fills the IPv4 header checksum itself.
- Data: `POPTS.TXSM` (`olinfo |= 0x200`), PAYLEN = whole frame.
- The L4 checksum field in the packet must already hold the **pseudo-header sum** (with length). I210 DS §7.2.5.2: "For non-TSO, software still needs to calculate a full checksum for the TCP/UDP pseudo-header … placed in the packet data buffer". The hardware sums from MACLEN + IPLEN to the end of the packet.
- For IPv4 header checksum offload, OpenBSD sets TUCMD.IPV4 and `POPTS.IXSM` (`olinfo |= 0x100`) (`igc_tx_ctx_setup()` L2041-2105).

### C.5 TSO

Linux `igc_tso()` L1448-1541:
1. IPv4: `tot_len = 0`; IP checksum = 0 (plus any inner-header adjustment, zero for plain TCP); TUCMD.IPV4; flags TSO | CSUM | IPV4. IPv6: `payload_len = 0`.
2. TCP checksum field = pseudo-header sum **without** the length (Linux subtracts `paylen` from the stack's seed). I210 DS §7.2.4.5 Tables 7-41/7-42: source, destination, zero, protocol; no length.
3. `hdr_len = L4 offset + TCP header length`. Context: `mss_l4len_idx = (tcp_hdr_len << 8) | (mss << 16)`; `vlan_macip_lens = iplen | (maclen << 9)`; TUCMD = L4T_TCP | IPV4 (v4).
4. Data descriptors: `TSE` in DCMD; `POPTS = TXSM` (+ `IXSM` for IPv4); `PAYLEN = total − hdr_len`.
5. The first buffer must hold all headers (MACLEN + IPLEN + L4LEN less than the first DMA length, I210 DS §7.2.5.2 note).

### C.6 Completion, RS policy, WTHRESH

- Linux sets RS + EOP on the last descriptor of every packet and checks `DD` in that EOP descriptor (`igc_clean_tx_irq()` L3132-3294). With `WTHRESH = 16`, the hardware ignores the per-packet choice: it writes back **every** descriptor, in bursts of 16, or when the vector's EITR timer expires (I210 DS §7.2.2.6: with WTHRESH > 0, "all descriptors are written back regardless of the value of their RS bit"; §8.12.15). With `WTHRESH = 0`, only RS descriptors are written back, immediately.
- FreeBSD moved to WTHRESH = 0 because "a nonzero threshold makes hardware ignore individual RS bits" and it sets RS sparsely ([commit e2aff50727cb](https://github.com/freebsd/freebsd-src/commit/e2aff50727cb)). DPDK keeps 16 and logs "To improve 2.5G driver performance, consider setting the TX WTHRESH value to 4, 8, or 16" ([igc_txrx.c](https://github.com/DPDK/dpdk/blob/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000/igc_txrx.c) L2104-2106). illumos uses WTHRESH = 1.
- For ferrite: WTHRESH = 0 and RS on the EOP of every packet (or every Nth packet, checking DD on the RS ones) gives deterministic completion in polled mode; WTHRESH = 16 halves write-back traffic but makes completions wait on EITR when traffic is light.
- **No head write-back.** No igc header (Linux, OpenBSD, FreeBSD) defines TDWBAL/TDWBAH, DPDK's igc path does not use it, and illumos says "There is no support for the head writeback modes that we've found". The register exists on I210 (DS §7.2.3). Treat it as absent; **UNCONFIRMED** in silicon.
- Keep at least one free descriptor so TDT never catches TDH (DPDK `igc_xmit_pkts()` comment L1780-1806; Linux reserves `count + 5` before queuing, L1615).

### C.7 Hang detection

Linux, every 2 s watchdog: if the oldest unfinished packet is older than `tx_timeout_factor` s (1 s at 100M and up, 14 s at 10M), `STATUS.TXOFF (bit 4)` is clear (not paused by flow control) and `TDH != TDT`, it reports "Detected Tx Unit Hang" and resets (`igc_clean_tx_irq()` L3238-3277; factor L5885-5895). Separately, if the link is down and TX descriptors are pending it resets to flush them, "since the controller stops DMA" (L5966-5980). Ferrite needs the second check at least: on link loss, reclaim TX buffers by reset or by dropping them.

---

## D. Interrupts (MSI-X)

### D.1 Layout Linux uses

Vector 0 = "other" causes (link change and errors). Vectors 1..n = one per queue pair (`igc_configure_msix()` L4265-4300, `igc_assign_vector()` L4222-4259). OpenBSD puts queues first and the link vector last ([if_igc.c](https://github.com/openbsd/src/blob/066ca0402246029ba354678977f972312595a0be/sys/dev/pci/if_igc.c) `igc_allocate_msix()` L653-712). This device exposes 5 MSI-X vectors (local `lspci`), enough for 4 queue pairs plus one.

### D.2 Registers

| Register | Offset | Value for "other on vector 0, queue pair 0 on vector 1" | Source |
|---|---|---|---|
| GPIE | 0x1514 | `0xC0000011` = NSICR (bit 0) \| MSIX_MODE (bit 4) \| EIAME (bit 30) \| PBA_SUPPORT (bit 31) | `igc_configure_msix` L4276-4281: "Turn on MSI-X capability first, or our settings won't stick" |
| IVAR_MISC | 0x1740 | `0x00008000`: other-cause vector in bits 14:8 (here 0), VALID bit 15 | L4284-4287 |
| IVAR0 | 0x1700 | `0x00008181` | IVAR[q>>1]: RX of even q bits 7:0, TX of even q bits 15:8, RX of odd q bits 23:16, TX of odd q bits 31:24; each byte = vector \| 0x80 (`igc_write_ivar()` L4208-4220; OpenBSD `igc_set_queues()` L1734-1760) |
| EITR(v) | 0x1680 + 4v | `0x80000000 \| (µs << 2)` | interval bits 14:2 in 1 µs (I210 DS §8.8.14); bit 31 `CNT_IGNR` |
| EIAC | 0x152C | `0x3` | auto-clear EICR bits of vectors 0 and 1 on MSI-X send |
| EIAM | 0x1530 | `0x3` | with GPIE.EIAME: auto-mask (clear EIMS bit) after the MSI-X message (I210 DS §8.8.17) |
| EIMS | 0x1524 | `0x3` | enable |
| IMS | 0x1508 | `0x50000004` = LSC (bit 2) \| DOUTSYNC (bit 28) \| DRSTA (bit 30) | `igc_irq_enable()` L4306-4322 |

Linux's `eims_enable_mask` includes the "other" vector, so vector 0 is also auto-cleared and auto-masked.

### D.3 Handlers

- **Queue vector** (`igc_msix_ring()` L5684-5695): write the pending EITR value if it changed, then schedule polling. No register reads. When polling finishes, re-arm with `EIMS = 1 << v` (`igc_ring_irq_enable()` L4747-4766). Because of EIAC/EIAM, nothing else needs acknowledging.
- **Other vector** (`igc_msix_other()` L5638-5666): read `ICR` (GPIE.NSICR makes the read clear it). `DRSTA` → schedule a reset; `DOUTSYNC` → count; `LSC` → run the link check; then `EIMS = 1 << 0`.
- **Software kick.** Write `EICS (0x1520)` with the vector bit to raise an interrupt; Linux uses it when RX buffer allocation failed (`igc_watchdog_task` L5986-6007).

### D.4 Moderation values

`EITR` register value = microseconds × 4, so `L:igc.h` L442-449 reads as:

| Constant | Register value | Interval | Rate |
|---|---|---|---|
| IGC_START_ITR | 648 | 162 µs | ~6 200/s |
| IGC_4K_ITR (bulk) | 980 | 245 µs | ~4 000/s |
| IGC_20K_ITR (low latency) | 196 | 49 µs | ~20 000/s |
| IGC_70K_ITR (lowest latency) | 56 | 14 µs | ~70 000/s |

The ethtool path confirms the units (`rx_itr_setting = usecs << 2`, `L:igc_ethtool.c` L932-942). Linux writes EITR only from the interrupt handler, "because it resets the adapter's internal timer" (`igc_set_itr()` comment L4566-4572), so EITR is 0 until the first interrupt.

Default `rx/tx_itr_setting = 3`: adaptive, "conservative" mode, which removes the 70K class (`L:igc.h` L447; `igc_sw_init` L5058-5059). 10 and 100 Mb/s are pinned at 4K; 1000 and **2500 are treated the same** (no 2.5G-specific branch). Two algorithms, picked in `igc_ring_irq_enable()` L4751-4757:

- **One vector** (`igc_set_itr()` + `igc_update_itr()` L4470-4584): classify by bytes/packets since the last interrupt into lowest/low/bulk latency, then step toward 20K or 4K.
- **Several vectors** (this machine, 4 queues; `igc_update_ring_itr()` L4685-4745): `avg = bytes/packets + 24` (CRC, preamble, gap), capped at 3000; `itr = avg/3` for 300 < avg < 1200, else `avg/2`; in conservative mode never below 196 (20K). 1514-byte frames: (1514 + 24)/2 = 769 → 192 µs, ~5 200 interrupts/s. 64-byte frames: clamped to 196 → 20K/s.

illumos uses a fixed `EITR = 200` (50 µs); OpenBSD uses a fixed 8 000/s (`EITR = 500`, `igc_configure_queues()` L1701-1730).

---

## E. Known I225 bugs and workarounds

| # | Issue | What Linux/BSD do | Ferrite on this rev-03 I225-V |
|---|---|---|---|
| E.1 | **EEE** link drops (Intel's stopgap for I226-V/I225-V disconnects was to turn EEE off: [AnandTech](https://www.anandtech.com/show/18755)) | Linux disables EEE at probe and on every reset (A step 10); OpenBSD `eee_disable = true` (`if_igc.c` L247-248) | **Keep:** clear IPCNFG bits 4:2 and EEER bits 18:16 before AN |
| E.2 | **2.5G minimum IPG erratum**: "I225 v1 cannot receive the minimum inter-packet gap required at 2.5 Gb/s"; Intel recommends a 15-byte TX IPG | FreeBSD sets `TIPG.IPGT = 0xB` at 2.5G only for I225 with PCI revision < 2 ([commit 709426551c6a](https://github.com/freebsd/freebsd-src/commit/709426551c6a), `igc_apply_i225_ipg_workaround()` L1547-1572). DPDK sets 0xB at 2.5G on **every** revision (`igc_ethdev.c` L531-537). Linux never writes TIPG | **Skip:** this part is revision 03. Optional cost of applying it anyway: 3 extra bytes per frame, about 0.2% at 1500 MTU |
| E.3 | **PTM lockups**: "when PCIe PTM is enabled, some lockups could be observed with some integrated i225-V models" | Linux stopped cross-timestamping on I225-V ([commit 1e81dcc1ab7d](https://github.com/torvalds/linux/commit/1e81dcc1ab7d)) but still calls `pci_enable_ptm()` | **Skip PTM** (leave PTM Control disabled, as now) |
| E.4 | **PCIe L1.2**: "I225 devices can incorrectly enter L1 substates while CLKREQ# is asserted … packet loss" | FreeBSD clears ASPM and PCI-PM L1.2 enables for I225 ([commit 4a28d390f5fb](https://github.com/freebsd/freebsd-src/commit/4a28d390f5fb), `igc_disable_broken_l1_2()` L1815-1836); Linux does it only for I226 ([0325143b59c6](https://github.com/torvalds/linux/commit/0325143b59c6)) | **Not reachable here:** this board's I225-V does not advertise L1.2. Generic driver: clear bits 0 (PCI-PM L1.2) and 2 (ASPM L1.2) of L1 PM Substates Control 1 (ext cap 0x1E, +0x08). Keep ASPM off |
| E.5 | **"PCIe link lost"**: register reads return 0xFFFFFFFF | Linux: if a read returns all ones and a read of `CTRL` (offset 0) is also all ones, detach the device (`igc_rd32()` L7003-7024). No root-cause fix in any driver | **Keep the check:** on `0xFFFFFFFF` from `STATUS`/`ICR`, read `CTRL`; all ones means the device is gone. Stop touching it |
| E.6 | **LTR** | Linux programs `LTRMINV (0x5BB0)` / `LTRMAXV (0x5BB4)` from the RX buffer size and link speed on every link check (`igc_set_ltr_i225()` L560-641) | **Skip:** LTR messages are only sent if the OS enables LTR in PCIe Device Control 2. Platform power tuning only |
| E.7 | **DMA coalescing** | Linux removed it: "DMA coalescing is not applicable for i225 parts" ([commit 65364bbe0b02](https://github.com/torvalds/linux/commit/65364bbe0b02)). OpenBSD keeps the code but leaves it off | **Skip** |
| E.8 | **RFCTL IPv6 extension headers** | `RFCTL.IPV6_EX_DIS` "as per hardware errata" (A step 12) | **Keep:** one write |
| E.9 | **RX FIFO garbage after RX enable** with manageability | `igc_rx_fifo_flush_base()` L360-425 when `MANC.RCV_TCO_EN` | **Skip** unless MANC bit 17 is set |
| E.10 | **Stuck SW semaphore** | one forced clear of SWSM per load (A.2) | **Keep** (cheap) |
| E.11 | **Bridges combining RAL/RAH writes** | flush after each half (A step 11) | **Keep** |
| E.12 | **SCTP L4E false error on 60-byte frames** | ignore L4E for 60-byte SCTP (`igc_rx_checksum` L1761-1767) | **Skip** (no SCTP) |
| E.13 | **Fatal internal memory errors** | FreeBSD enables `ICR.FER` (bit 22) and reads `PEIND (0x1084)`; PCIe-region parity needs DEV_RST, ≥3 ms wait, master disable, clear `PCIEERRSTS`, reinit ([commit bbf93227fe9e](https://github.com/freebsd/freebsd-src/commit/bbf93227fe9e)). Linux handles only `DRSTA` | **Optional:** treat `DRSTA` and `FER` as "full reinit" |
| E.14 | **TX hang / link loss with pending TX** | C.7 | **Keep** the link-loss flush; hang check optional |
| E.15 | **Flow control default** | Linux and FreeBSD default to full (symmetric) pause; FreeBSD notes per-queue `SRRCTL.DROP_EN` is only for fc none/rx-pause ([commit 68386f6b551e](https://github.com/freebsd/freebsd-src/commit/68386f6b551e)) | **Keep full FC** with the A step 17 thresholds: one RX queue at 2.5G with a 34 KB buffer overruns quickly when the CPU stalls |
| E.16 | **Required delays** | ≥3 ms after CTRL.RST (I210 DS); 10-20 ms after RCTL/TCTL disable before reset; PHY reset 100 µs assert, 100 µs settle, poll RST_COMPL; up to 2 s remote-receiver wait at 1 Gb/s; Linux removed a 10 ms delay in TX ring setup as unnecessary ([commit cca28ceac7c7](https://github.com/torvalds/linux/commit/cca28ceac7c7)) | **Keep** the first three |

Silicon history, unconfirmed by Intel documents: B3 stepping was meant to fix the 2.5G connection drops of B1/B2, but users still report drops on rev 03 boards, and Intel shipped several NVM updates (1.45 … 1.89) for them ([Wccftech](https://wccftech.com/intel-foxville-i225-v-2-5gbe-networking-issues-persist-z490-motherboards-affected/), [Intel community](https://community.intel.com/t5/Ethernet-Products/Intel-i225-v-3-ethernet-controller-random-disconnects/m-p/1575932)). A driver cannot fix those; EEE off is the one software lever anyone documents.

---

## F. Performance facts

- **Line rate at 2.5 Gb/s.** A 1518-byte frame occupies 1538 bytes on the wire (8 preamble + 12 IPG), so ~203 000 frames/s. 64-byte frames: 84 bytes each, ~3.72 Mframes/s. A 256-entry RX ring fills in ~1.26 ms of full-size frames but in only ~69 µs of minimum-size ones, which is about one 20K-class EITR interval (49 µs). Use 1024-4096 RX descriptors if small packets matter; OpenBSD defaults to 1024 (`if_igc.h` L52-70).
- **Ring sizes.** Linux allows 64-4096, multiple of 8 (`L:igc.h` L454-461). DPDK allows up to 32 768 (0x80000 bytes / 16, [igc_ethdev.h](https://github.com/DPDK/dpdk/blob/d9271d8c6ab26a3c636595510813149755da2515/drivers/net/intel/e1000/igc_ethdev.h) L46-64) and aligns the base to 128 B "to optimize cache line size effect". Hardware requirement: base 16-byte aligned, length a multiple of 128 bytes.
- **Descriptor prefetch.** PTHRESH/HTHRESH control fetching; 8/8 RX and 8/1 TX in Linux and DPDK. "The I210 NEVER fetches descriptors beyond the descriptor tail pointer" (I210 DS §7.2.2.5), so tail writes are the only trigger.
- **MMIO writes.** Tail writes are posted PCIe writes. Linux batches them: TX tail once per `xmit_more` batch (`igc_tx_map()` L1400-1402), RX tail every 16 buffers. DPDK: one TDT write per burst, using a relaxed write (L1918-1920), and RDT once more than 32 descriptors are held. MMIO **reads** are non-posted round trips; the Linux fast path does none (EIAC auto-clear, no ICR read on queue vectors). Exact costs on this machine: **UNCONFIRMED**, measure.
- **Barriers.** Descriptor stores, then a write barrier, then the tail write (`wmb()` before `writel` in `igc_tx_map` L1385-1394 and `igc_alloc_rx_buffers` L2297-2304). On RX, read DD/length, then a read barrier (`dma_rmb()`), then the rest of the descriptor.
- **What DPDK does for speed.** Polling, no interrupts; checks DD; refills one-for-one with prefetch of the next mbuf and of the next 4 descriptors at cache-line boundaries (L317-326); batches RDT; two cached TX contexts so most packets need no context descriptor; WTHRESH 16 with RS on every packet. No vector (SIMD) path exists for igc.
- **Head write-back** is absent (C.6), so TX completion costs a descriptor read per packet (or per RS group).
- **Interrupt moderation at 2.5G:** C.6 and D.4. Linux applies its 1G rules unchanged: about 5 200 interrupts/s at MTU-size traffic, 20 000/s for small packets.
- **Packet buffer.** 34 KB RX and 20 KB TX on chip (A step 9). At 2.5 Gb/s 34 KB drains in ~109 µs, which bounds how long the host can stall before drops or pause frames.

---

## G. Minimal register write list

One RX/TX queue pair, MSI-X vector 0 = other causes, vector 1 = queue pair 0, MTU 1500, 2 KiB RX buffers, full flow control, EEE off. "RMW" = read-modify-write.

| # | Register (offset) | Value | Why |
|---|---|---|---|
| 1 | PCI COMMAND | memory + bus master | access BAR0/BAR3, allow DMA |
| 2 | IMC (0x150C) | 0xFFFFFFFF | mask legacy causes |
| 3 | EIMC (0x1528) | 0xFFFFFFFF | mask extended causes |
| 4 | CTRL (0x0000) | RMW `\|= 0x4` (GIO_MASTER_DISABLE); poll STATUS bit 19 = 0 | quiesce DMA before reset |
| 5 | RCTL (0x0100) | 0 | stop RX |
| 6 | TCTL (0x0400) | 0x8 (PSP) | stop TX; then read STATUS, sleep 10 ms |
| 7 | CTRL | RMW `\|= 0x04000000` (RST) | port reset; wait 3 ms, poll EECD bit 9 |
| 8 | IMC, EIMC | 0xFFFFFFFF; read ICR | mask again after reset |
| 9 | CTRL_EXT (0x0018) | RMW `\|= 0x10000000` (DRV_LOAD) | tell firmware the driver owns the device |
| 10 | RXPBS (0x2404) / TXPBS (0x3404) | 0xA2 / 0x04000014 | Linux packet-buffer split |
| 11 | IPCNFG (0x0E38) | RMW `&= ~0x1C` | no EEE advertisement |
| 12 | EEER (0x0E30) | RMW `&= ~0x70000` | no LPI |
| 13 | RAL0 (0x5400), RAH0 (0x5404) | MAC from the reset value, RAH \| 0x80000000; STATUS read after each | unicast filter |
| 14 | RAL/RAH 1..15, MTA[0..127] (0x5200) | 0 | clear stale filters |
| 15 | RFCTL (0x5008) | RMW `\|= 0x10000` | IPv6 extension-header erratum |
| 16 | SWSM / SW_FW_SYNC (0x5B50 / 0x5B5C) | acquire PHY0_SM (bit 1) | lock for PHY access |
| 17 | CTRL | RMW `\|= 0x80000000`, 100 µs, restore; poll PHPM (0x0E14) bit 8 | PHY reset |
| 18 | MDIC (0x0020) → PHY reg 0 | clear bit 11 | PHY power-up |
| 19 | CTRL | RMW `&= ~0x1F01` (FRCSPD, FRCDPX, SPEED, FD), `\|= 0x40` (SLU) | let AN set speed; MAC link up |
| 20 | MDIC → PHY reg 4 | 10/100 HD+FD bits 0x1E0, PAUSE 0x400, ASM_DIR 0x800 | advertise 10/100 and pause |
| 21 | MDIC → PHY reg 9 | 0x200 set, 0x100 clear | advertise 1000FD |
| 22 | MDIC → MMD7 reg 0x20 (via regs 13/14) | bit 7 set | advertise 2.5G |
| 23 | MDIC → PHY reg 0 | `\|= 0x1200` | AN enable + restart; release PHY0_SM |
| 24 | FCT, FCAH, FCAL, FCTTV | 0x8808, 0x0100, 0x00C28001, 0xFFFF | pause frame format/time |
| 25 | FCRTH (0x2168), FCRTL (0x2160) | 0x5C00, 0x80005BF0 | pause thresholds |
| 26 | TXDCTL0 (0xE028) | 0, then read STATUS | disable queue before setup |
| 27 | TDLEN0, TDBAL0, TDBAH0 (0xE008/0xE000/0xE004) | count × 16, ring address | TX ring |
| 28 | TDH0, TDT0 (0xE010/0xE018) | 0, 0 | empty ring |
| 29 | TXDCTL0 | 0x02000108 (WTHRESH 0) or Linux 0x02100108 | enable TX queue |
| 30 | TCTL | 0x0103F0FA (EN, PSP, CT 15, COLD 63, RTLC) | enable transmitter |
| 31 | RXDCTL0 (0xC028) | 0 | disable queue before setup |
| 32 | RDBAL0, RDBAH0, RDLEN0 (0xC000/0xC004/0xC008) | ring address, count × 16 | RX ring |
| 33 | RDH0, RDT0 (0xC010/0xC018) | 0, 0 | empty ring |
| 34 | SRRCTL0 (0xC00C) | 0x02000002 | 2 KiB buffers, advanced one-buffer descriptors |
| 35 | RXDCTL0 | 0x02040808 | enable RX queue, 8/8/4 thresholds |
| 36 | RCTL | 0x04008002 (EN, BAM, SECRC; LPE off) | enable receiver, accept broadcast, strip CRC |
| 37 | RDT0 | count − 1 after filling | hand buffers to hardware |
| 38 | GPIE (0x1514) | 0xC0000011 | MSI-X mode, NSICR, auto-mask, PBA |
| 39 | IVAR_MISC (0x1740) | 0x00008000 | other causes → vector 0 |
| 40 | IVAR0 (0x1700) | 0x00008181 | RX0 and TX0 → vector 1 |
| 41 | EITR1 (0x1684) | 0x80000000 \| 196 (20K/s) or \| 648 (Linux start) | moderation |
| 42 | (read ICR) | n/a | clear stale causes |
| 43 | EIAC (0x152C), EIAM (0x1530) | 0x3, 0x3 | auto-clear and auto-mask both vectors |
| 44 | EIMS (0x1524) | 0x3 | enable both vectors |
| 45 | IMS (0x1508) | 0x50000004 | LSC, DOUTSYNC, DRSTA via the other vector |
| hot | TDT0 / RDT0 | ring index | post work (batched) |
| hot | EIMS | `1 << v` | re-arm a vector after polling |
| hot | EITR1 | new value, at interrupt entry only | adaptive moderation |
| link up | TCTL | COLD = 63 (already set in #30) | collision distance |
| link up | CTRL | RMW TFCE (bit 28) / RFCE (bit 27) from resolved pause | apply negotiated flow control |
| down | RCTL, TCTL, IMC/EIMC, then reset; CTRL_EXT `&= ~DRV_LOAD` | | quiesce and return control to firmware |

Skipped on purpose: VET (only for VLANs; Linux writes 0x8100), MRQC/RETA/RSSRK (RSS), RLPML (LPE off), RXCSUM (defaults IPOFL/TUOFL = 1 suffice), LTRMINV/LTRMAXV, DMACR, TIPG (rev 03), PTM, EEE_SU, LEDCTL, TQAVCTRL/TSN, WUC/WUFC, statistics beyond reading MPC (0x4010) and RNBC (0x40A0) for drops.

## Other drivers checked

- **OpenBSD igc(4)** (2 823 lines plus Intel shared code) is the smallest complete reference. It programs EITR at a fixed 8 000/s, uses STATUS.LU for link, polls DD and has no adaptive moderation. Its TXDCTL value contains the old reserved bits (C.1).
- **NetBSD igc(4)** is a port of the OpenBSD driver ([man page](https://man.netbsd.org/igc.4)); not read separately.
- **illumos igc** (Oxide, 2024): MSI-X only, one RX and one TX ring, no TSO, fixed EITR, TXDCTL WTHRESH = 1. Its theory comment is the best plain-language statement of what is unknown about the I225 MAC.
- **Rust:** no igc driver in Redox, Theseus or Hermit. [`intel-nic-nostd`](https://github.com/suhteevah/intel-nic-nostd) has a 142-line `i225.rs` (no_std, new, no users); it writes RXPBS = 0x20 and TXPBS = 0x14, different from Linux's 0xA2 / 0x04000014. Not a trustworthy reference.
- **ixy / ixgbe-style Rust drivers** target 10G parts with different registers and are not useful here beyond ring-handling structure.
