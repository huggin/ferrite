#!/bin/sh
# Hand the spare Intel I225-V (0000:04:00.0, enp4s0, no cable) to vfio-pci so a
# QEMU guest can drive it, or give it back to the host's igc driver.
# Usage: vfio-nic.sh bind|unbind
# Only 0000:04:00.0 is ever touched. 05:00.0 (enp5s0) is the host's network
# and is refused, as is any device that is not an 8086:15f3 or that carries
# an address or the default route.
set -e
DEV=0000:04:00.0
S=/sys/bus/pci/devices/$DEV
[ "$(cat $S/vendor):$(cat $S/device)" = "0x8086:0x15f3" ] || { echo "$DEV is not an I225-V"; exit 1; }
[ "$(ls $S/iommu_group/devices)" = "$DEV" ] || { echo "IOMMU group of $DEV holds other devices"; exit 1; }
case "${1:-}" in
bind)
  if [ -d $S/net ]; then
    IF=$(ls $S/net)
    [ "$IF" = enp4s0 ] || { echo "unexpected interface $IF on $DEV"; exit 1; }
    ip -o addr show dev $IF | grep -q inet && { echo "$IF has an address; refusing"; exit 1; }
    ip route show default | grep -q "dev $IF" && { echo "$IF carries the default route; refusing"; exit 1; }
  fi
  sudo modprobe vfio-pci
  echo vfio-pci | sudo tee $S/driver_override >/dev/null
  [ -e $S/driver ] && echo $DEV | sudo tee $S/driver/unbind >/dev/null
  echo $DEV | sudo tee /sys/bus/pci/drivers_probe >/dev/null
  G=$(basename $(readlink $S/iommu_group))
  sudo chown $(id -un) /dev/vfio/$G
  echo "$DEV -> vfio-pci (/dev/vfio/$G)";;
unbind)
  echo | sudo tee $S/driver_override >/dev/null
  [ -e $S/driver ] && echo $DEV | sudo tee $S/driver/unbind >/dev/null
  echo $DEV | sudo tee /sys/bus/pci/drivers_probe >/dev/null
  echo "$DEV -> $(basename $(readlink $S/driver))";;
*) echo "usage: $0 bind|unbind"; exit 1;;
esac
