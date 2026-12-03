# I225-V driver design: independent critique

Review of [design.md](design.md) against [research.md](research.md), the primary sources, and the IP stack it plugs into. Written 2026-12-03.

**The driver already exists.** By the time this review ran, `kernel/src/igc.rs` had been committed (52b796a, 17c58db) and passes its MAC-loopback self-test 10/10. So each item below says whether the problem is in the design text, the code, or both. Several design gaps are already handled correctly in the code; those appear only as documentation nits.

Sources, all fetched 2026-12-03:
- Linux: `https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/intel/igc/<file>` (line numbers below are from master on that date).
- DPDK: `https://raw.githubusercontent.com/DPDK/dpdk/main/drivers/net/intel/e1000/<file>`.
- I210 DS: the I210 datasheet PDF linked in research.md, section numbers as printed.

Severity scale: **blocker** means it breaks the system or makes a test result meaningless; **should-fix** means a real defect or a missed performance target; **nit** means documentation drift or low risk.

## Blockers

**1. blocker — a dropped RX frame panics the kernel (code).**
- *Problem:* `Igc::recv` returns `true` but never calls `f` when it drops a frame. That happens for RXE, IPE, L4E, a non-EOP descriptor, or a failed software checksum (igc.rs L554-566). The stack's RX token does `d.recv(...)` and then `out.expect("rx token without a frame")` (inet.rs L72). Any frame with a bad TCP checksum therefore panics the kernel, and anyone on the LAN can send one; so can a noisy cable that produces a CRC error. The self-test calls `d.recv` directly, which is why it missed this. virtio-net never drops after reporting a frame, so the trait contract (nic.rs: "false when none is waiting") was never tested this way.
- *Fix:* inside `recv`, loop: recycle each bad descriptor and move to the next one. Return `true` only after `f` has been called, and `false` when the ring has no good frame left. `has_rx` may still return true for a ring that holds only bad frames; that is harmless once `recv` can return false.

## Should-fix

**2. should-fix — TSO is gated on `len > 1514` instead of on `gso` (code).**
- *Problem:* smoltcp sets `segmentation_offload_size` only when the payload exceeds the effective MSS (third_party/smoltcp/src/socket/tcp.rs L2712-2717). When the peer's MSS is below 1460 (PPPoE gives 1452, many VPNs about 1400), a 1514-byte frame can carry `gso = Some(1412)`. The driver then sends it unsegmented as checksum-only (igc.rs L590), with a 1460-byte payload larger than the peer allowed. A router with a smaller MTU and DF set drops it, and the TCP connection stalls on the internet paths that matter most.
- *Fix:* use TSO whenever `gso.is_some()` and `len - hdr_len > mss`. That is the Linux condition (`skb_is_gso`, `igc_tso()` L1448-1541).

**3. should-fix — dropping in-flight TX on link loss desyncs the ring, and with no link the ring fills and stalls the whole stack (design and code).**
- *Problem, part (a):* `drop_all()` (igc.rs L401-408, called from `link_change`) frees the slots and marks every descriptor free, but it does not reset the queue. The hardware still owns TDH..TDT. When the link returns it sends the old descriptors, which now point at reused slots. Meanwhile new packets wrap the ring past TDH, which corrupts its state. Linux never frees in place: it schedules a full reset from process context (`igc_watchdog_task()` L5966-5980: "reset controller to flush Tx … outside of interrupt context").
- *Problem, part (b):* with no cable, `link_up` stays false and nothing is ever transmitted. Once the 1024 descriptors or 512 small slots are used up, `can_send()` stays false, and `Virt::transmit` (inet.rs L114) then returns `None` for all traffic, including the 127.0.0.1 loop path. Today virtio is registered first in QEMU, so the stack doesn't use igc there. On bare metal, or with igc as the only NIC, an unplugged cable would freeze local networking too.
- *Fix:* while `!link_up`, have `send()` accept and discard the frame (return true) and have `can_send()` return true; the self-test needs a bypass for this. On link loss, leave the ring alone. If a flush is ever needed, do a real queue reset in the poller: clear TXDCTL.ENABLE and poll until it reads 0, set TDH = TDT = 0, reset `tail`/`clean`/`free`, and set `ctx = None`.

**4. should-fix — the link interrupt runs PHY MDIC and semaphore loops in interrupt context (design and code).**
- *Problem:* `irq_other` → `link_change` → `phy_read` ×2 (igc.rs L503) can busy-wait in interrupt context: `swfw_acquire` up to 200 × 5 ms, MDIC up to 96 ms each, and `swfw_release` spins forever (`while !hw_sem_get(r) {}`, L137). On a 1-vCPU guest that freezes the machine. Linux's `igc_msix_other()` (L5638-5666) only reads ICR and arms the watchdog timer; the PHY work runs later in `igc_watchdog_task`.
- *Fix:* the handler reads ICR, stores a `link_event` flag, re-arms EIMS bit 0, and calls `inet::wake()`. The poller, or the first `has_rx`/`can_send` call that sees the flag, does the STATUS/ANLPAR work. Give `swfw_release` a bound.

**5. should-fix — RX checksum policy: IPv4 fragments pass unverified into smoltcp (design and code).**
- *Problem:* the design says fragments "get their checksum verified in software". That cannot be done, because a fragment's L4 checksum covers the whole datagram. The code instead passes fragments through (igc.rs L415-416). ferrite builds smoltcp without `proto-ipv4-fragmentation`, and in that build smoltcp treats a fragment's payload as a complete packet (third_party/smoltcp/src/iface/interface/ipv4.rs L145-146). With `csum()` true, smoltcp skips the TCP checksum. A first fragment of a TCP segment is therefore accepted as a truncated segment, and later fragments are parsed as TCP headers taken from the middle of the data.
- *Fix:* drop IPv4 frames with MF set or a nonzero fragment offset in the driver. They cannot be reassembled anyway.

**6. should-fix — RX write-back threshold and EITR set the latency floor, and this design ties Linux rather than beating it (design and code).**
- *Problem, write-back:* with RXDCTL.WTHRESH = 4, fewer than 4 completed descriptors are written back only when the EITR timer expires or the interrupt fires (I210 DS §7.1.4.4). A poll pass that finds the ring "empty" can be wrong while 1-3 packets sit in the card's write-back cache. Those packets then wait for the re-arm-and-interrupt round trip.
- *Problem, EITR:* the moderation counter "counts down to zero and stops", and an interrupt fires as soon as it is zero and a cause is set (DS §8.8.14). So an isolated packet is **not** delayed. Request/response traffic with a round trip under 49 µs is delayed, up to 49 µs per exchange. Linux's default adaptive "conservative" mode never goes below this same 196 (49 µs) setting (research D.4), so the design matches Linux on latency instead of beating it.
- *Fix:* set RXDCTL.WTHRESH = 1. The cost is one 16-byte write-back per packet, which is negligible at 203k full-size frames/s. Make EITR a boot parameter and start around 10-16 µs; EIAM auto-mask already coalesces under load, because the vector stays masked while the poller is busy. Choose the value from an interrupt-driven ping-pong test in loopback (item 7).

**7. should-fix — the self-test leaves the riskiest paths unproven (design and code).**
- *Problem:*
  - (a) **Interrupts.** The test only polls, so MSI-X delivery through VFIO, EIAC/EIAM auto-mask, and the `armed` re-arm are never exercised before the stack depends on them.
  - (b) **RX offload status.** The test checks frames with software `l4_ok`, so a card that never sets L4I/UDPCS would pass while every packet silently takes the software-checksum path.
  - (c) **L4E path.** The design's step 2 (a deliberately wrong pseudo-sum) was not implemented.
  - (d) **Stack RX path.** The test never goes through `inet`'s RX token, which would have caught item 1.
  - (e) **Diagnosis.** When a loopback step fails, nothing says why.
- *Fix:*
  - (a) Arm the vector, send one frame, and halt until `irq_queue` runs. Count the interrupts, and time 1,000 ping-pongs. This also measures item 6.
  - (b) Assert the raw descriptor status: L4I (bit 5) or UDPCS (bit 4) set for looped TCP/UDP frames, including every TSO segment.
  - (c) Send one frame with a corrupted pseudo-sum and expect L4E (bit 29) and no panic.
  - (e) On failure, print GPTC 0x4080, GPRC 0x4074, TPT 0x40D4, CRCERRS 0x4000, MPC 0x4010, RNBC 0x40A0, TSCTC 0x40F8 (TSO context count; DS §7.2.4.7 names it as the "Large Send failure" indicator), TDH/TDT and RDH/RDT. The offsets match Linux `igc_regs.h` L133-188.

**8. should-fix — the loopback speed test is capped at 1 Gb/s; the I225's own recipe runs at 2.5 Gb/s (design and code).**
- *Problem:* the self-test forces CTRL.SPEED = 10b (1000), the I210 recipe (DS §3.7.6.2.1). It works on rev 03; the commit message reports 10/10, which settles the design's "UNCONFIRMED". But the measured 1.488 Mpps at 64 B is exactly 1 Gb/s line rate, so the test caps the rate and does not measure the driver. Intel's DPDK igc MAC loopback uses `CTRL.SPEED = 6 << 8` (2500) plus SLU|FRCSPD|FRCDPX|FD and sets `EEER.EEE_FRC_AN` (bit 28). It does this after normal link setup, with RCTL.LBM = 01 written in `igc_rx_init` (DPDK `igc_ethdev.c` `eth_igc_start()` L1188-1199, defines L50-58; `igc_txrx.c` L1201; commit [8938c4e1ee01](https://github.com/DPDK/dpdk/commit/8938c4e1ee01) "net/igc: support MAC loopback mode", Intel). DPDK clears EEE_FRC_AN again on stop (`eth_igc_stop()` L697-698).
- *Fix:* try 2500 first and fall back to 1000. Report against 3.72 Mpps (64 B) and 203k frames/s (1518 B). With today's 210 ns of driver time per 64-byte frame (121 ns send + 89 ns receive), 2.5 Gb/s line rate uses about 78% of the one vCPU. That is worth knowing before any cable exists.

## Nits

**9. nit — the design text puts per-packet bits on the wrong descriptor (design only; the code is right).**
"Last descriptor gets EOP|RS|IFCS" is wrong for a two-descriptor TSO frame. Only RS, DTALEN and EOP are read from descriptors after the first; IFCS, TSE, POPTS, PAYLEN and IDX come from the first (DS §7.2.2.3.9 note). The design also never says that PAYLEN must be set on every packet: the whole frame length without TSO (DS §7.2.2.3.9; Linux `igc_tx_map()` L1327 passes `skb->len - hdr_len` with `hdr_len = 0`). The code puts DTYP|DEXT|IFCS(|TSE) on every data descriptor and `len << 14` in olinfo (igc.rs L584-627), matching Linux `igc_tx_cmd_type()` L1253-1287. Fix the text. Optionally zero olinfo on non-first descriptors as Linux does (L1356, L1375); the hardware ignores it.

**10. nit — L4E/IPE frames are dropped where Linux re-verifies them (code).**
Linux's `igc_rx_checksum()` (L1757-1771) leaves L4E/IPE frames for the stack to verify, because the hardware has false positives (the SCTP 60-byte erratum in the same function). With `csum()` true, ferrite's stack won't verify them, so on L4E run `l4_ok` rather than dropping. Dropping on IPE is fine, since smoltcp checks IPv4 headers itself.

**11. nit — IPv6 breaks the day an IPv6 address is configured (design, code, and virtio-net).**
`ChecksumCapabilities.tcp/udp = None` (inet.rs L125) applies to IPv6 as well; smoltcp has no per-version split. But `nic::l4` handles only IPv4, so IPv6 TCP/UDP would leave with zero checksums, and unverified IPv6 frames would be trusted on receive. NDP also needs multicast: MTA is all zero and RCTL.MPE is off, so solicited-node and all-nodes frames are filtered. None of this is reachable today, because `inet::init` adds only IPv4 addresses. Fix before enabling IPv6: build an IPv6 checksum context (IPLEN 40, TUCMD.IPV4 clear, IXSM clear per DS §7.2.2.3.8) and set RCTL.MPE (bit 4) or program the MTA.

**12. nit — every TX completion raises the queue interrupt.**
IVAR0 routes TX0 to vector 1, and RS is set on every packet with WTHRESH 0. During bulk TX, the vector therefore wakes the poller at the EITR rate just to reclaim descriptors, which `send`/`can_send` already do lazily. Linux does the same, so this is not a regression. If a TX-only profile shows wakeup cost, set RS only every 16-32 packets and whenever `free` falls below a quarter of the ring.

**13. nit — the context cache is fine but needs an invalidation rule.**
Caching with IDX 0 is allowed: software owns the context table (DS §7.2.1.4), and DPDK caches two contexts. It saves only one 16-byte descriptor per packet compared with Linux's always-emit approach (`igc_tx_ctxtdesc()` L1142-1169). Any future queue reset, re-init after DRSTA, or self-test mode change must set `ctx = None`, or the first packet after it uses a stale context.

**14. nit — DRSTA is logged and nothing else happens.**
After a device reset the rings are unprogrammed, so the NIC is silently dead. When the reset path is written, reuse item 3's "drop while down" behaviour instead of setting `dead`. `dead` makes `can_send()` false, which stalls loop traffic the same way item 3(b) does.

**15. nit — the self-test toggles link state while LSC interrupts are live.**
The self-test runs after `interrupts()` has enabled LSC. Forcing SLU in loopback and then restoring autonegotiation triggers `link_change`, which does PHY reads in interrupt context (item 4) and calls `drop_all` (item 3) in the middle of the test. Run the self-test before writing IMS, or mask LSC while it runs.

**16. nit — the design document has drifted from the code; update it.**

| Topic | design.md says | code does |
|---|---|---|
| EITR write | after the first interrupt | at init with CNT_IGNR, which is fine and simpler |
| `tso_frame` | 65522 | 65536 (IP total length 65522 ≤ 65535, fits the slot) |
| TSO segments | "~45" | 46 (65482 / 1448) |
| side array index | last descriptor | first descriptor |
| MAC loopback status | "UNCONFIRMED" | confirmed at 1000 |

## Checked and found correct

- **Bring-up order.** RXDCTL/TXDCTL are written as 0 first; this matters because queue 0 is enabled at reset (DS §4.5.9 step 7). Ring registers come next, then ENABLE is set and read back before any tail write (DS §4.5.9 step 8, §4.5.10), then TCTL.EN and RCTL.EN, then RDT. This matches DPDK's "after enable" order. RXCSUM is written explicitly (IPOFL|TUOFL). SRRCTL `0x02000402` is correct. DROP_EN off is consistent with full flow control (FreeBSD 68386f6b551e). CTRL_EXT needs only DRV_LOAD. GPIE is written before IVAR (Linux `igc_configure_msix()` L4274-4281). MSI-X is enabled after CTRL.RST.
- **Interrupt re-arm race.** `has_rx` sets `armed = true` before the EIMS write, under the RX lock with interrupts off (igc.rs L641), and `irq_queue` clears it. EICR latches causes while the vector is masked, so a packet or TX completion that lands between the empty check and the EIMS write fires as soon as the write lands. No interrupt is lost. The only re-arm point is `has_rx`, and `poll_locked` always calls it at the end of a pass (inet.rs).
- **TSO and checksum rules** (Linux `igc_tso()` L1448-1541, `igc_tx_csum()` L1171-1214; DS §7.2.2.3.8, §7.2.4.7, §7.2.5.2):
  - Non-TSO: context MACLEN/IPLEN/L4T, TUCMD.IPV4 clear, TXSM only, pseudo-sum with length.
  - TSO: tot_len and IP checksum zeroed, pseudo-sum without length, TUCMD.IPV4|L4T_TCP, TSE, TXSM|IXSM (DS: TSE with IPV4 requires IXSM), PAYLEN = frame − headers, all headers in the first buffer.
  - Limits: ≤ 32 KiB per descriptor (Linux IGC_MAX_DATA_PER_TXD), no more than two context descriptors in a row, and one descriptor always kept free.
  - The UDP 0 → 0xFFFF conversion is done by hardware with advanced descriptors (DS §7.2.2.1.3 note: only legacy descriptors lack it), so the driver needs no special case.
- **Scope.** The design isn't overbuilt. The PHY semaphore, the RAL/RAH flush, and full flow control are each a few lines and match every reference driver. For performance, the bigger ceiling is likely smoltcp's per-segment RX cost without GRO at about 203k segments/s, not the driver at 89-128 ns per frame. A `flush()` on the `Nic` trait for TDT batching can wait for a measurement that shows TDT writes matter.
