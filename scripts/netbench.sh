#!/bin/sh
# Network benchmarks: ferrite vs Linux, same QEMU line, tap + vhost-net.
# The tap lives in its own network namespace (fbench, 10.99.0.1/24) with no
# route anywhere else; the host-side netserver/iperf3 run inside it.
# vCPU, vhost worker and server are pinned to separate P-cores.
# Usage: netbench.sh [runs] [kernels]   e.g. netbench.sh 5 "ferrite linux linux-tuned"
# linux-tuned boots with the same flags as bench-fair.sh (mitigations=off etc.).
# Each guest also runs netperf over 127.0.0.1 (lo_* rows).
set -e
cd "$(dirname "$0")/.."
RUNS=${1:-3}; KERNELS=${2:-"ferrite linux"}; T=${T:-4}
VCPU=${VCPU:-4}; VHOST=${VHOST:-6}; SRV=${SRV:-8}
NS=fbench; TAP=ftap0; ME=$(id -un)
TOOLS=build/tools
[ -x $TOOLS/netperf/src/netperf ] && [ -x $TOOLS/iperf/src/iperf3 ] || { echo "build netperf/iperf3 under $TOOLS first"; exit 1; }
cargo build -q --release $CARGO_FLAGS
setup() {
  sudo ip netns add $NS 2>/dev/null || true
  sudo ip netns exec $NS ip link set lo up
  sudo ip netns exec $NS ip link show $TAP >/dev/null 2>&1 || sudo ip netns exec $NS ip tuntap add $TAP mode tap user $ME vnet_hdr
  sudo ip netns exec $NS ip addr replace 10.99.0.1/24 dev $TAP
  sudo ip netns exec $NS ip link set $TAP up
}
setup
nsrun() { sudo ip netns exec $NS sudo -u $ME "$@"; }
# servers
sudo ip netns exec $NS pkill -x netserver 2>/dev/null || true
sudo ip netns exec $NS pkill -x iperf3 2>/dev/null || true
nsrun taskset -c $SRV $TOOLS/netperf/src/netserver -L 10.99.0.1 >/dev/null
nsrun sh -c "taskset -c $SRV $TOOLS/iperf/src/iperf3 -s -B 10.99.0.1 -D"
trap 'sudo ip netns exec $NS pkill -x netserver; sudo ip netns exec $NS pkill -x iperf3' EXIT
# guest
mkdir -p build/netbench
cat > build/netbench/init.sh <<IN
#!/bin/sh
mount -t proc proc /proc; mount -t devtmpfs dev /dev 2>/dev/null; mount -t sysfs sys /sys 2>/dev/null
net-up
H=10.99.0.1
echo "@@BEGIN"
${TESTS:-
for t in TCP_RR TCP_CRR; do printf "%s=" \$t; netperf -H \$H -t \$t -l $T -P 0 -- -o THROUGHPUT,MEAN_LATENCY 2>&1 | tail -1; done
for t in TCP_STREAM TCP_MAERTS; do printf "%s=" \$t; netperf -H \$H -t \$t -l $T -P 0 -- -o THROUGHPUT 2>&1 | tail -1; done
printf "UDP_RR="; netperf -H \$H -t UDP_RR -l $T -P 0 -- -o THROUGHPUT,MEAN_LATENCY 2>&1 | tail -1
ip link set lo up 2>/dev/null; netserver -L 127.0.0.1 >/dev/null 2>&1; sleep 0.5
for t in TCP_RR TCP_CRR UDP_RR; do printf "lo_%s=" \$t; netperf -H 127.0.0.1 -t \$t -l $T -P 0 -- -o THROUGHPUT,MEAN_LATENCY 2>&1 | tail -1; done
printf "lo_TCP_STREAM="; netperf -H 127.0.0.1 -t TCP_STREAM -l $T -P 0 -- -o THROUGHPUT 2>&1 | tail -1
}
echo "@@END"
poweroff -f
IN
BINS="curl $PWD/$TOOLS/netperf/src/netperf $PWD/$TOOLS/netperf/src/netserver $PWD/$TOOLS/iperf/src/iperf3" ./scripts/mkinitramfs.sh build/netbench/rd.cpio build/netbench/init.sh
for run in $(seq 1 $RUNS); do
  for k in $KERNELS; do
    if [ $k = linux ]; then KERNEL=/boot/vmlinuz-linux; APPEND="console=ttyS0 quiet panic=-1 ip=10.99.0.2/24,10.99.0.1 $LINUX_ARGS"
    elif [ $k = linux-tuned ]; then KERNEL=/boot/vmlinuz-linux; APPEND="console=ttyS0 quiet panic=-1 ip=10.99.0.2/24,10.99.0.1 mitigations=off nokaslr audit=0 clocksource=tsc tsc=reliable nowatchdog nmi_watchdog=0 $LINUX_ARGS"
    else KERNEL=target/x86_64-unknown-none/release/ferrite; APPEND="ip=10.99.0.2/24,10.99.0.1 $FERRITE_ARGS"; fi
    out=build/netbench/$k.$run.raw
    sudo ip netns exec $NS sudo -u $ME taskset -c $VCPU timeout -s KILL 120 qemu-system-x86_64 -machine q35 -enable-kvm -cpu host,+invtsc -smp 1 -m 1G \
      -display none -monitor none -serial file:$out -no-reboot \
      -netdev tap,id=n0,ifname=$TAP,script=no,downscript=no,vhost=on -device virtio-net-pci,netdev=n0,disable-legacy=on \
      -kernel $KERNEL -initrd build/netbench/rd.cpio -append "$APPEND" &
    qpid=$!
    sleep 1
    for tid in $(pgrep -f "^vhost-" 2>/dev/null) $(ps -eLo tid,comm | awk '$2 ~ /^vhost-/{print $1}'); do taskset -pc $VHOST $tid >/dev/null 2>&1 || true; done
    wait $qpid || true
    echo "== $k run $run"; sed -n '/@@BEGIN/,/@@END/p' $out | tr -d '\r' | grep -v @@
  done
done
