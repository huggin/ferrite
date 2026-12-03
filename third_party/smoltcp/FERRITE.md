# ferrite changes to smoltcp 0.14.0

- `iface/neighbor.rs`, `iface/interface/mod.rs`: neighbor discovery is rate-limited per address instead of with one global window. Upstream's global window made the first TCP connect after a DNS lookup wait 1 s for the gateway's ARP. Measured with curl on QEMU user networking: 1.009 s → ~0.01 s to connect, the same as Linux.
