# TCP receive with one copy: design

**Status (2026-12-03):** built (branch zc-rx). Host-to-guest TCP_MAERTS went from 97.9 to 108.9 Gbit/s (median of 3 rounds, -smp 1, CPUs 2/4/6); every other netbench row is unchanged; a 400 MiB HTTP download checks out by SHA-256. Tuned Linux measured 116 (95–127) in the same session. Results and the review are under **Outcome** at the end.

**Problem.** Host-to-guest TCP over virtio-net reaches 97–99 Gbit/s on ferrite against 116–121 for tuned Linux, and the guest CPU is the limit. ferrite copies every received byte twice: from the virtio RX buffer into smoltcp's receive ring (`RingBuffer::write_unallocated` in `tcp::Socket::process`), then from the ring to the user's buffer (`tcp::Socket::recv` in `inet.rs`). Linux copies once: the skb keeps the page the device wrote, and `tcp_recvmsg` copies from it to user memory.

**Upper bound, measured.** Skipping the first copy for segments of 1 KiB or more (data left as garbage, netperf does not check it) gave TCP_MAERTS of 117–120 Gbit/s at the current 1 MiB receive window, 116–119 at 4 MiB (4 runs each, -smp 1, CPUs 2/4/6). The remaining copy in that experiment read a warm ring rather than a freshly DMA'd buffer, so the real gain may be a little lower.

## Design: loans

A received TCP segment that arrives in order and is large is not copied. The socket keeps a **loan** instead: a pointer into the virtio RX buffer that holds it, its length, its position in the byte stream, and a driver token. The driver posts a spare buffer to the RX ring in its place. `recv` copies loaned bytes straight from the driver buffer to the user and returns the buffer to the driver's spare pool once all of its bytes are read.

### smoltcp (third_party/smoltcp/src/socket/tcp.rs)
- New `pub struct LoanHooks { take: fn(&[u8]) -> Option<usize>, release: fn(usize) }`, set per socket with `set_loan_hooks(Option<&'static LoanHooks>)`.
- New fields: `loans: VecDeque<Loan>` (`Loan { start: u64, len, ptr, token }`), `rx_read: u64` (bytes dequeued by the application so far, a stream position).
- **The ring keeps all byte accounting.** A loaned segment still does `assembler.add_then_remove_front` and `rx_buffer.enqueue_unallocated(len)`; only `write_unallocated` (the copy) is skipped. The ring bytes in a loaned range are reserved and never read. So window, ACK, SWS, assembler and `recv_queue` logic is unchanged.
- Loan only when: hooks present; `payload_offset == 0`; assembler empty before and after (no out-of-order data, so the loaned range is exactly `[rx_read + rx_buffer.len(), +payload_len)` at the tail of in-order data); `payload_len >= LOAN_MIN` (16 KiB); `loans.len() < LOAN_MAX` (64); `take(payload)` returns a token.
- Read paths become loan-aware: `recv` (front loan → slice of the driver buffer, else ring bytes limited to the next loan's start; then dequeue the same count from the ring), `recv_slice`, `peek`, `peek_slice` (walk ring/loans by stream position). When `rx_read` passes a loan's end, `release(token)`.
- `reset()` (which clears the ring) and a new `Drop for Socket` release every loan. `swap_buffers` needs no change: it copies the ring's reserved bytes verbatim and loans are keyed by stream position, which the swap preserves.

### virtio-net (kernel/src/virtio_net.rs)
- Spare pool: 64 extra 128 KiB RX buffers (8 MiB) when GUEST_TSO is on. Pool size is constant: ring + spares + loaned.
- `recv` records the frame's buffer (virtual range, physical address) in a static "current frame" for the duration of the callback. `take(payload)` checks the payload lies inside the current frame, that the frame is not already loaned, and pops a spare; it returns the buffer's physical address as the token. After the callback, a loaned frame's descriptor is refilled with the spare instead of the same buffer.
- `release(token)` pushes the buffer onto the spare pool.
- All of this runs under the stack's `NET` lock (both `iface.poll` and `recv` hold it), so one frame is current at a time even with SMP.

### Not changed
- igc (2 KiB buffers at 2.5 Gbit/s: a loan would hold far more memory than it saves) and the loopback path: no hooks, so they copy as now.
- UDP.

## Risks
- Memory: up to 8 MiB of 128 KiB buffers can sit in sockets. A 16 KiB minimum keeps the waste at most 8×. Pool empty → copy (never fails).
- A socket dropped without `Drop` running, or a loan path that forgets to release, leaks a buffer: the pool shrinks and the path silently degrades to copying. A prof counter of loans outstanding checks this.
- Cache: the user copy now reads a buffer vhost wrote on another CPU, up to a window (1 MiB) later.

## Outcome

**The upper bound overstated the gain.** The experiment skipped the copy that reads the freshly DMA'd buffer (about 12 GB/s, cold) and kept the warm ring-to-user copy (about 25 GB/s). Loans remove the warm copy and keep the cold one, so per 5 s of MAERTS the stack's poll time fell from 2.98 s to 0.67 s while the user copy rose from 1.13 s to 2.64 s. The guest's per-byte cost now matches Linux's (0.31 vs 0.33 guest cycles per byte, host perf), and the guest halts tens of thousands of times a second: it is no longer the limit.

**What limits it now: the host sender.** With either guest the host netserver is 100% busy, half of it zeroing new pages and copying from user memory. With ferrite it spends a few percent more on socket-lock contention and ACK processing. Tried and not kept: ACK every second frame (median unchanged), a 4 or 6 MiB receive window (unchanged), a 256-entry RX ring (unchanged).

**Independent review** (before merge) found, and the code fixes: `recv_slice` could drop bytes already dequeued when a later call failed after FIN; a closed socket lingering in FIN-WAIT-2 could keep loaning data nobody reads (the hooks are now removed on close); clearing hooks leaked outstanding loans (`set_loan_hooks` now copies them into the ring first); a socket created while the spare pool was momentarily empty never got hooks; one socket could take every spare (now 32 loans per socket, 64 spares). A first version kept the 64-entry loan table inside the socket (2.6 KiB): sockets moved on 16 KiB kernel stacks overflowed them and user programs segfaulted; the queue is on the heap now.

**Also in this change:** virtio-net masks its interrupt while the stack polls and unmasks it when the poller finds the RX ring empty (as igc does), and TX completions interrupt only while TCP autocorking waits for one. That took interrupts from about 194k/s to 121–160k/s; it did not change throughput measurably.
