# ferrite changes to smoltcp 0.14.0

- `iface/neighbor.rs`, `iface/interface/mod.rs`: neighbor discovery is rate-limited per address instead of with one global window. Upstream's global window made the first TCP connect after a DNS lookup wait 1 s for the gateway's ARP. Measured with curl on QEMU user networking: 1.009 s → ~0.01 s to connect, the same as Linux.
- `phy/mod.rs`, `iface/interface/mod.rs`: loopback inside the one Ethernet interface. A destination that is one of the interface's own addresses or in 127/8 resolves to the interface's own MAC without ARP, and `PacketMeta::local` tells the device's transmit token so it can queue the frame straight back to its receive side. ferrite configures 127.0.0.1/8 next to the NIC address, so loopback and the NIC share one socket set.
