#!/bin/sh
# Fetch NVIDIA's open GPU kernel modules at the version matching the host's
# libcuda (the RM core and UVM must match userspace exactly) into build/nvidia.
set -e
cd "$(dirname "$0")/.."
V=${NV_VERSION:-$(cat /sys/module/nvidia/version 2>/dev/null || echo 620.73.04)}
D=build/nvidia/src-$V
[ -d "$D/.git" ] || git clone -q --depth 1 --branch "$V" https://github.com/NVIDIA/open-gpu-kernel-modules "$D"
ln -sfn "src-$V" build/nvidia/src
echo "$D"
