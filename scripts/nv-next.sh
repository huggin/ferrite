#!/bin/sh
# Build with the NVIDIA core, boot, and show the next unimplemented import
# together with its Linux implementation from the open kernel modules.
cd "$(dirname "$0")/.."
cargo build -q --features nvidia 2>&1 | grep -E '^error' -A9 && exit 1
TIMEOUT=${TIMEOUT:-20} ./scripts/run.sh ferrite build/cmp/tests.cpio nvidia 2>&1 | tr -d '\r' | grep -v '^$' | sed -n '5,$p' | tail -${LINES:-8}
sym=$(TIMEOUT=20 ./scripts/run.sh ferrite build/cmp/tests.cpio nvidia 2>&1 | tr -d '\r' | sed -n 's/.*unimplemented import \([A-Za-z0-9_]*\).*/\1/p')
[ -n "$sym" ] && grep -n "NV_API_CALL\s*$sym\s*(\|^$sym\s*(\| $sym(" -A${CTX:-25} build/nvidia/src/kernel-open/nvidia/*.c | head -${CTX2:-40}
