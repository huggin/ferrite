# Network plan

**Goal, set by the owner on 2026-12-03:** userspace zsh and curl run on ferrite, and curl reaches a remote server over the IP stack. After that, benchmarks compare ferrite against a tuned Linux on the same QEMU setup. CUDA comes after this.

## Proposal

1. **Device.** QEMU `virtio-net-pci,disable-legacy=on`: virtio 1.x modern PCI only, no legacy I/O-port interface.
   - Driver: split virtqueues, one RX/TX pair, INTx through the IOAPIC first and MSI-X next.
   - Features: VERSION_1, MAC, STATUS and MRG_RXBUF first. Checksum offload, TSO/GSO and EVENT_IDX come next, once a throughput benchmark shows the gap.
   - The physical machine's I225-V (igc) is a later driver.
2. **Backend.** QEMU `-netdev user` (slirp) to reach the internet without root: guest 10.0.2.15, gateway 10.0.2.2, DNS 10.0.2.3. Benchmarks use tap with vhost-net on an isolated bridge that has no uplink and no link to enp5s0, with the identical device line for Linux and ferrite.
3. **IP stack.** smoltcp (Ethernet, ARP, IPv4/IPv6, ICMP, UDP, TCP with Cubic/Reno, DHCPv4), polled from the NIC interrupt and from a timer at smoltcp's `poll_at`. Loopback is a separate 64 KiB-MTU interface, as in Asterinas.
4. **Sockets.**
   - AF_INET and AF_INET6 for SOCK_STREAM and SOCK_DGRAM, with nonblocking mode and connect returning EINPROGRESS.
   - poll/epoll through the existing wait queues.
   - SO_ERROR, SO_REUSEADDR, SO_RCVBUF/SNDBUF, TCP_NODELAY, getsockname/getpeername, shutdown, MSG_PEEK/DONTWAIT.
   - AF_NETLINK/NETLINK_ROUTE answering RTM_GETLINK, GETADDR and GETROUTE dumps, enough for glibc's getaddrinfo (`__check_pf`) and `ip addr`/`ip route`.
5. **Configuration.** DHCPv4 inside the kernel at boot, or static from a cmdline `ip=`. `/etc/resolv.conf`, `/etc/hosts`, `/etc/nsswitch.conf` and CA certificates go in the initramfs.
6. **Userspace.** Arch's dynamic zsh and curl (27 shared libraries, OpenSSL) with their `ldd` closure copied into the initramfs. Test: `curl -sS https://example.com` matches the output under Linux on the same QEMU setup.
7. **Benchmarks against Linux.** Same QEMU command line, Linux with KVM paravirt features matched:
   - TCP loopback throughput and latency.
   - Guest-to-host throughput and request/response latency over tap+vhost.
   - connect/accept rate.
   - curl time-to-first-byte against a local HTTP server.
   - The existing syscall suite.

## Open questions

- Is smoltcp fast enough to match Linux on throughput and latency? Is there a better simple Rust stack, or a design (Asterinas aster-bigtcp, Fuchsia netstack3, Redox) to take ideas from?
- Which virtio-net features matter most for throughput in a KVM guest, and what does Linux's virtio_net use by default?
- slirp, passt or tap for the "reach a remote server" test, and what is fair for benchmarks?
- What do curl and glibc actually need from the kernel? This means syscalls, socket options, netlink, and getrandom.

## Research findings (2026-12-03)

- **Stack.** smoltcp 0.14 (Aug 2026) has RFC Reno/CUBIC, fast retransmit, faster checksums and TSO hooks. It has no SACK, PMTU discovery or listen backlog, and sockets are found by a linear scan. Its README reports 15.4 Gbps on userspace loopback.
- **Asterinas aster-bigtcp** keeps smoltcp's TCP state machine and replaces dispatch with a jhash socket table, per-socket locks and 128 KiB buffers. Its paper beats Linux on loopback lat_tcp (2.7 vs 5.3 µs) and bw_tcp (7647 vs 6216 MB/s) and is about even on virtio ([paper](https://arxiv.org/html/2506.03876v1), [source](https://github.com/asterinas/asterinas/tree/main/kernel/libs/aster-bigtcp)).
- **Other stacks.** Fuchsia netstack3 is too large to embed. Unikraft's lwIP beats Linux 1.7–2.7× on nginx/Redis, but the comparison isn't like-for-like.
- **virtio-net.** QEMU 11.1 offers csum/gso/tso/mrg_rxbuf/event_idx/indirect. Kernel vhost-net has no packed ring, so packed rings are pointless here. Linux reaches about 40 Gbps guest-to-host with offloads, and TSO plus checksum offload is worth about +60%.
- **Backends.**
  - slirp is about 45 Mbit/s and suits only the function test.
  - passt is faster, but not installed here.
  - tap+vhost-net, with the tap inside its own network namespace so it cannot touch enp5s0, is the fair benchmark backend.
- **glibc and curl on this host** (`strace-curl-files-dns.txt`):
  - Resolver: `getrandom`, eventfd wakeups, an AF_INET6 DGRAM probe, a UDP resolver using `IP_RECVERR`, `sendmmsg`, and per-result `connect`+`getsockname`+`connect(AF_UNSPEC)`.
  - netlink: RTM_GETADDR. If `socket()` fails, glibc assumes both IPv4 and IPv6, but a half-working netlink socket makes glibc abort.
  - TCP: TCP_NODELAY, SO_KEEPALIVE and TCP_KEEPIDLE/INTVL/CNT, then EINPROGRESS → POLLOUT → SO_ERROR, then MSG_NOSIGNAL sends.

## Critique findings (independent review of the draft against the code)

- **Interrupts.**
  - The IDT and `irq::dispatch` only handle vectors 0–63 and 240–255. MSI vectors now come from a small table at 56–63; a real vector allocator for 64–239 follows.
  - INTx would need ACPI `_PRT` (AML) and level triggering, so go straight to MSI-X.
- **Socket layer.** It is AF_UNIX-only: `sock()` downcasts to the concrete type, and non-SOL_SOCKET levels return EOPNOTSUPP. glibc's resolver drops its socket if `IP_RECVERR` fails. Use one socket trait for all families, a shared syscall front end, and one file per family.
- **Scheduling.** `sched::wake` reschedules only when the CPU is idle, so a woken reader can wait a full time slice. This hurts RR latency.
- **Virtqueues.**
  - Ring memory comes from the write-back direct map.
  - Fill the RX ring before DRIVER_OK.
  - Ordering: Release on `avail.idx`, Acquire on `used.idx`, and a full fence before reading `used.flags`.
- **Simplifications.**
  - Drop in-kernel DHCP; use a static `ip=` because slirp's addresses are fixed.
  - Drop MRG_RXBUF at first (fixed 2 KiB buffers).
  - Netlink can wait, since glibc falls back when `socket()` fails.
  - AF_INET6 connect must fail at once with ENETUNREACH, so curl doesn't wait out its happy-eyeballs delay.
- **Polling.** Not in the timer interrupt and not in a kernel thread. Poll inline after send/connect/close, and do receive work at interrupt exit and in idle with a 64-packet budget, using NAPI-style mask/drain/unmask. Use one persistent `poll_at` deadline.
- **Performance ceiling.** Without TSO/GSO in smoltcp (a fork) or another stack, bulk TCP throughput will trail Linux. Latency and connection rate are reachable once socket lookup is hashed.
- **Fair benchmarks.**
  - Pin the vCPU, the vhost worker and the host netperf to three separate P-cores.
  - Show two Linux rows: stock, and offloads off with `mitigations=off`.
  - Use static netperf/iperf3, and report the median of at least 5 interleaved runs.

## Revised plan

| # | Step | Test |
|---|------|------|
| 0 | Socket trait and shared front end; AF_UNIX in its own file | AF_UNIX tests unchanged |
| 1 | MSI vector table, MSI-X enable | device raises counted interrupts |
| 2 | virtqueue and virtio-net (VERSION_1, MAC, STATUS; 2 KiB RX buffers) | ARP reply from 10.0.2.2 |
| 3 | smoltcp, static `ip=`; poll inline, at interrupt exit and in idle; one `poll_at` deadline | ping 10.0.2.2 |
| 4 | AF_INET TCP/UDP with options, backlog pool, loopback interface; AF_INET6 → ENETUNREACH | C tests identical to Linux |
| 5 | zsh + curl initramfs | `curl https://example.com` |
| 6 | Benchmark harness (tap+vhost in a netns, pinned) | report checked in |
| 7 | Speed, each gated on a gap: EVENT_IDX, checksum offload, hashed lookup, TSO/GRO | beats the previous numbers |
| 8 | AF_NETLINK, then IPv6 | `ip addr`, `curl -6` |
