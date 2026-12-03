# ferrite I225-V driver: design

**Status (2026-12-03):** built as `kernel/src/igc.rs`. An independent review ([critique.md](critique.md)) found one blocker and seven should-fix items. All are fixed, and the changes override the text below:
- `recv` skips bad frames, so the stack never sees a reported frame that isn't there.
- TSO is used whenever smoltcp asks for it (payload > MSS), not by frame size.
- While the link is down, `send` discards frames and `can_send` stays true. Link changes are handled in the poller, not in the interrupt.
- IPv4 fragments are dropped. Frames flagged L4E are re-checked in software, not dropped outright.
- The self-test runs MAC loopback at 2.5 Gb/s (Intel's DPDK recipe). It checks the card's L4I/UDPCS bits, the L4E drop path, TSO with a small MSS and MSI-X interrupts (ping-pong at several throttle values), and prints counters on failure.
- Offloads added later (commit 4406bee): IPv4 header checksum on send (IXSM) and receive (IPCS/IPE), IPv6 TCP/UDP checksum, and IPv6 TSO. The text below that says smoltcp computes the IPv4 header checksum, and that IPv6 offload is not done, is out of date.
- TDT is batched: written every 32 descriptors and on `Nic::flush()`, which the stack calls after each poll pass. TX slots are reclaimed every 8 small sends and before every large one.
- Full speed verified in loopback: 1514 B frames and 64 KiB TSO at line rate; 94 ns send / 95 ns receive per 64 B frame (about 10.5 M frames/s one way, against 3.72 M/s line rate); the IP stack takes in 1500-byte segments at 21.7 Gbit/s.
- RX WTHRESH stays 4. Changing it to 1 was measured: no latency gain in ping-pong, and 64-byte throughput fell by 30%. EITR defaults to 8 µs (`igc.itr=`).

Scope: the minimum for internet traffic on this machine's I225-V (8086:15f3 rev 03), built for speed. Facts and sources are in [research.md](research.md); section letters below (A.3, C.5 …) point there.

## Constraints

- **Interface to the IP stack:** `nic::Nic` (kernel/src/nic.rs): `recv(&mut dyn FnMut(&[u8]))` hands one received frame to smoltcp, and `send(len, gso, &mut dyn FnMut(&mut [u8]))` builds a frame in place. `csum()` means TCP/UDP checksums are left for the card and trusted on receive. `tso_frame()` is the largest frame with TSO. The stack polls from interrupt exit, idle and after socket calls; interrupts only set a flag and wake the poller (virtio-net works the same way).
- **Test setup:** the card is passed through to a 1-vCPU QEMU/KVM guest with VFIO (`NIC=1 ./scripts/run.sh`). No cable is plugged in, so link stays down, and the data path is tested in loopback (below).
- **Memory:** physically contiguous pages come from `frame::alloc_pages(order)`; guest physical addresses are DMA addresses (VFIO maps all guest RAM); write-back cached, coherent. BAR0 and the MSI-X table are mapped uncached by `pci::map_bar`.

## Bring-up

Follows research §G rows 1-45 in order, with these choices:
- One RX and one TX queue (queue 0). MSI-X entry 0 = "other" (link, DRSTA), entry 1 = queue pair 0.
- MTU 1500, `RCTL.LPE` off, 2 KiB RX buffers (two per 4 KiB page), SRRCTL BSIZEPKT = 2.
- EEE off, RFCTL IPV6_EX_DIS, PTM untouched, no TIPG change (rev 03), no LTR/DMAC/RSS/VLAN/timestamps.
- PHY: semaphore (SWSM + SW_FW_SYNC PHY0_SM) around each MDIC access, PHY reset, power-up (BMCR bit 11 clear), advertise 10/100/1000/2500 FD + pause, restart AN. No wait for AN.
- Full flow control thresholds as Linux (research A.17); after link up, resolve pause from ANAR/ANLPAR and set CTRL.TFCE/RFCE.
- Bring-up runs once at boot; it sleeps with busy-wait delays (TSC), acceptable at boot.

## Receive

- Ring of 1024 descriptors (16 KiB, one order-2 allocation), 1024 buffers of 2 KiB. Descriptor *i* always owns buffer *i*: no reordering on this hardware (it completes in ring order), so no id mapping.
- Completion: check DD (status bit 0) of the descriptor at `next`; read barrier; read length and status/errors. RXE set → drop. Not EOP (cannot happen with LPE off and 2 KiB buffers) → drop until EOP.
- Checksum: with `csum()` true the stack does not verify TCP/UDP checksums. The driver therefore must verify: frames whose status has L4I or UDPCS **and** no L4E/IPE pass; IPv4 TCP/UDP frames the card did **not** mark checked (e.g. fragments) get their checksum verified in software inside the driver before being handed up; bad ones are dropped. Non-IP frames (ARP) pass.
- Refill: after the callback returns, zero the descriptor's upper 8 bytes, write buffer address back, and advance a pending-tail counter. RDT is written once 16 descriptors are pending or when the poll loop finds the ring empty (whichever first), one descriptor always left unused.
- The device lock is dropped while the callback runs (as in virtio-net: smoltcp transmits from inside receive).

## Transmit

- Ring of 1024 descriptors. Packet buffers: 512 small slots of 2 KiB (frames ≤ 2048) and 32 large slots of 64 KiB (TSO frames), each physically contiguous. Each queued packet records (first descriptor, last descriptor, slot) in a side array indexed by its last descriptor.
- Per packet: an optional context descriptor, then data descriptors over the slot (one for ≤ 32 KiB, two for a 64 KiB TSO frame). Last descriptor gets EOP|RS|IFCS. TXDCTL WTHRESH = 0, so DD is written back only on RS descriptors, immediately.
- Checksum offload (non-TSO, IPv4 TCP/UDP): context (MACLEN 14, IPLEN, L4T); POPTS.TXSM; the frame's L4 checksum field holds the pseudo-header sum **with** length (`nic::pseudo`). smoltcp leaves the IPv4 header checksum computed (ChecksumCapabilities ipv4 = Both).
- TSO: context with MSS and L4LEN, TUCMD IPV4|TCP; DCMD.TSE; POPTS TXSM|IXSM; PAYLEN = frame − headers; IPv4 total length and header checksum zeroed; TCP checksum field = pseudo-header sum **without** length.
- Context caching: the last context written is remembered; a new one is emitted only when (MACLEN, IPLEN, L4T, L4LEN, MSS, TSO) differs. IDX = 0 always.
- Tail: TDT is written once per `send` call. (Batching across a poll pass is a later optimisation: needs a `flush()` in the trait.)
- Reclaim: at the start of each `send`/`can_send`, walk from the oldest outstanding packet while its last descriptor has DD; free its slot and descriptors.
- `tso_frame() = 65536 - 14`… set so that smoltcp segments fit a 64 KiB slot. `can_send()` = at least 4 free descriptors and a free slot of each class.

## Interrupts

- GPIE = NSICR | MSIX_MODE | EIAME | PBA_SUPPORT. IVAR_MISC → entry 0, IVAR0 RX0/TX0 → entry 1. EIAC = EIAM = 0b11 (auto-clear, auto-mask).
- EITR1 fixed at 49 µs (20K/s class, `196 | CNT_IGNR`), written once after the first interrupt is seen (Linux writes EITR only from the handler since the write resets the timer); adaptive moderation later if measurements warrant it.
- Queue vector handler: set `pending`, call `inet::wake()`; no MMIO. The poller re-arms with `EIMS = 1<<1` when it finds the RX ring empty and the vector is masked (tracked by an `armed` flag), so a busy ring costs no MMIO per packet.
- Other vector: read ICR (clears it); on LSC read STATUS: LU bit 1, speed (bit 22 → 2500, else bit 7 → 1000, bit 6 → 100, else 10), FD bit 0; log; on link up resolve pause; on link down drop all outstanding TX packets (the MAC stops DMA). DRSTA → log (full re-init later). Re-arm `EIMS = 1<<0`.
- Any MMIO read of 0xFFFFFFFF followed by CTRL reading 0xFFFFFFFF marks the device gone; all calls then fail fast.

## Testing without a cable

A boot-time self-test (`igc.selftest` on the kernel command line) puts the MAC in loopback (RCTL.LBM = 01, CTRL.SLU | FRCSPD | FRCDPX | FD with SPEED forced to 1000 — the I210 MAC-loopback recipe, UNCONFIRMED on I225; fallback PHY loopback via BMCR bit 14 with forced 1000 FD), then:
1. Sends frames of 60, 61, 1514 bytes with random payload to its own MAC; checks each comes back byte-identical, with RXE clear.
2. Sends IPv4 TCP and UDP frames with checksum offload and a deliberately correct and a deliberately wrong pre-filled pseudo-sum; checks the returned frames carry valid checksums (verified in software) and L4I/UDPCS status set, L4E clear for the good ones.
3. Sends one 64 KiB TSO TCP frame with MSS 1448; checks ~45 segments come back, each with correct IPv4 length, header checksum, sequence numbers, TCP checksum, and the payload reassembles to the original.
4. Measures: frames/s and µs per frame for 64-byte and 1514-byte frames over 1 s each, and TSO throughput, both CPU cost per frame and wire rate.
Then it resets loopback off and continues normal bring-up. The same test runs in Linux? No: Linux igc has no loopback self-test, so the comparison for speed waits for a cable; the self-test proves correctness and gives per-frame CPU cost.

## Not done (on purpose)

Multiple queues/RSS, jumbo frames, VLAN, IPv6 TSO/checksum (smoltcp offloads only IPv4 here), adaptive ITR, hang watchdog (only the link-down flush), DRSTA re-init, PTP, EEE, WoL, statistics, NVM access, runtime power management.
