#!/bin/sh
# Boot a kernel under QEMU/KVM with an initramfs, serial on stdio.
# Usage: run.sh [ferrite|linux] INITRAMFS [extra kernel args]
set -e
K=${1:-ferrite}; RD=${2:-build/initramfs.cpio}; shift 2 || true
TIMEOUT=${TIMEOUT:-60}
if [ "$K" = linux ]; then
  KERNEL=/boot/vmlinuz-linux; APPEND="console=ttyS0 quiet panic=-1 $*"
else
  KERNEL=${FERRITE:-target/x86_64-unknown-none/debug/ferrite}; APPEND="$*"
fi
exec timeout -s KILL $TIMEOUT qemu-system-x86_64 -machine q35 -enable-kvm -cpu host,+invtsc -smp 1 -m ${MEM:-1G} \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 \
  -kernel "$KERNEL" -initrd "$RD" -append "$APPEND"
