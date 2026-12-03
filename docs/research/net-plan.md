# Network plan (draft for research and critique)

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
