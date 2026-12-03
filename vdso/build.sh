#!/bin/sh
# Build the vDSO shared object: vdso/build.sh OUT
set -e
D=$(dirname "$0")
TC=$(rustup which rustc --toolchain nightly-2026-10-11)
OBJ="$1.o"
$TC --edition 2024 --crate-type lib --emit=obj --crate-name ferrite_vdso --target x86_64-unknown-linux-gnu \
  -C panic=abort -C opt-level=2 -C relocation-model=pic -C target-cpu=x86-64-v3 -C debuginfo=0 \
  -C codegen-units=1 -o "$OBJ" $D/vdso.rs
ld.lld -shared -nostdlib --version-script=$D/vdso.lds -T$D/link.ld -soname=linux-vdso.so.1 --hash-style=both \
  --eh-frame-hdr -znorelro --build-id=none -zmax-page-size=4096 --gc-sections -o "$1" "$OBJ"
rm -f "$OBJ"
