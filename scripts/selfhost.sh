#!/bin/sh
# Self-hosting test: pack rustc + cargo + rust-lld + gcc-linker + vendored ferrite
# sources into an initramfs, boot ferrite (SMP=8, MEM=8G), compile & run a Rust
# program, then compile the ferrite kernel itself (`cargo build --offline`) inside ferrite!
set -e
cd "$(dirname "$0")/.."

SMP=${SMP:-8}
MEM=${MEM:-8G}
KERNEL=${1:-ferrite}
TIMEOUT=${TIMEOUT:-180}

TC=${RUSTUP_HOME:-$HOME/.rustup}/toolchains/nightly-2026-10-11-x86_64-unknown-linux-gnu
GCC_LIB=$(dirname "$(gcc -print-libgcc-file-name)")

mkdir -p build/selfhost
if [ "$KERNEL" = ferrite ]; then
    cargo build -q --release
    KBIN=target/x86_64-unknown-none/release/ferrite
fi

if [ ! -f build/selfhost/initramfs.cpio ] || [ "${REBUILD_RD:-0}" = 1 ]; then
    echo "[selfhost] staging rootfs..."
    ROOT=$(mktemp -d /tmp/ferrite-selfhost.XXXXXX)
    trap 'rm -rf "$ROOT"' EXIT

    mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/usr/bin "$ROOT"/usr/lib "$ROOT"/lib "$ROOT"/lib64 \
             "$ROOT"/proc "$ROOT"/sys "$ROOT"/tmp "$ROOT"/dev "$ROOT"/root \
             "$ROOT"/rust/bin "$ROOT"/rust/lib "$ROOT"/rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld \
             "$ROOT"/rust/lib/rustlib/x86_64-unknown-linux-gnu/lib \
             "$ROOT"/rust/lib/rustlib/x86_64-unknown-none/lib \
             "$ROOT/$GCC_LIB" "$ROOT"/src

    # Busybox coreutils
    cp /usr/bin/busybox "$ROOT"/bin/
    for a in sh ash ls cat cp mv rm mkdir rmdir ln chmod dirname basename head tail grep sed awk sort uniq wc env true false echo printf uname nproc date time sha256sum readlink stat touch find xargs poweroff mount umount sleep; do
        ln -s busybox "$ROOT"/bin/$a
    done
    ln -s /bin/sh "$ROOT"/usr/bin/env 2>/dev/null || true

    # System shared libraries + dynamic linker + CRT objects
    cp -a /lib64/ld-linux-x86-64.so.2 "$ROOT"/lib64/
    cp -L /lib64/ld-linux-x86-64.so.2 "$ROOT"/usr/lib/ld-linux-x86-64.so.2
    for lib in libc.so.6 libm.so.6 libdl.so.2 librt.so.1 libpthread.so.0 libutil.so.1 libgcc_s.so.1 libz.so.1; do
        cp -L "/usr/lib/$lib" "$ROOT/usr/lib/$lib"
    done
    cp -a /usr/lib/libc.so /usr/lib/libc_nonshared.a /usr/lib/libm.so /usr/lib/libmvec.so* /usr/lib/libdl.a /usr/lib/librt.a /usr/lib/libpthread.a /usr/lib/libutil.a /usr/lib/Scrt1.o /usr/lib/crt1.o /usr/lib/crti.o /usr/lib/crtn.o "$ROOT/usr/lib/" 2>/dev/null || true
    ln -s ../usr/lib "$ROOT/lib/x86_64-linux-gnu" 2>/dev/null || true

    # GCC driver + collect2 + CRT/libgcc (used purely as linker driver by rustc)
    cp /usr/bin/gcc "$ROOT/usr/bin/gcc"
    cat > "$ROOT/usr/bin/cc" <<'CCEOF'
#!/bin/sh
exec /usr/bin/gcc -fno-use-linker-plugin -fuse-ld=lld "$@"
CCEOF
    chmod +x "$ROOT/usr/bin/cc"
    cp -a "$GCC_LIB/collect2" "$GCC_LIB"/crt*.o "$GCC_LIB"/libgcc*.a "$GCC_LIB"/libgcc_s*.so "$ROOT/$GCC_LIB/" 2>/dev/null || true

    # Rust nightly-2026-10-11 toolchain (rustc, cargo, librustc_driver, libLLVM, rust-lld, host std, none target)
    cp "$TC/bin/rustc" "$TC/bin/cargo" "$ROOT/rust/bin/"
    cp -a "$TC/lib"/librustc_driver-*.so "$TC/lib"/libLLVM* "$ROOT/rust/lib/"
    cp -a "$TC/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld" "$ROOT/rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/"
    cp -a "$TC/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld"/* "$ROOT/rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld/"
    while IFS= read -r line; do
        case "$line" in
            file:lib/rustlib/x86_64-unknown-linux-gnu/lib/*)
                rel=${line#file:}
                cp -a "$TC/$rel" "$ROOT/rust/$rel"
                ;;
        esac
    done < "$TC/lib/rustlib/manifest-rust-std-x86_64-unknown-linux-gnu"
    cp -a "$TC/lib/rustlib/x86_64-unknown-none/lib"/* "$ROOT/rust/lib/rustlib/x86_64-unknown-none/lib/"

    ln -s /rust/bin/rustc "$ROOT/usr/bin/rustc"
    ln -s /rust/bin/cargo "$ROOT/usr/bin/cargo"
    ln -s /rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld "$ROOT/usr/bin/ld.lld"
    ln -s /rust/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld "$ROOT/usr/bin/ld"

    # Ferrite kernel sources + vendored crates
    cp Cargo.toml Cargo.lock "$ROOT/src/"
    cp -a kernel vdso "$ROOT/src/"
    mkdir -p "$ROOT/src/third_party" "$ROOT/src/.cargo"
    cp -a third_party/smoltcp "$ROOT/src/third_party/"
    cp .cargo/config.toml "$ROOT/src/.cargo/config.toml"

    # Patch vdso/build.sh inside /src to invoke rustc directly (no rustup needed)
    sed -i 's|TC=$(rustup which rustc --toolchain nightly-2026-10-11)|TC=/rust/bin/rustc|' "$ROOT/src/vdso/build.sh"

    # Vendor crates offline
    echo "[selfhost] vendoring crates..."
    (cd "$ROOT/src" && "$TC/bin/cargo" vendor --locked vendor >/dev/null)
    cat >> "$ROOT/src/.cargo/config.toml" <<'EOF'

[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"

[target.x86_64-unknown-linux-gnu]
linker = "cc"
EOF

    cat > "$ROOT/init" <<'EOF'
#!/bin/sh
export PATH=/rust/bin:/usr/bin:/bin:/sbin
export HOME=/root
export TMPDIR=/tmp
export RUSTC=/rust/bin/rustc
export CARGO_HOME=/tmp/cargo-home
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t tmpfs tmpfs /tmp
mkdir -p /tmp/cargo-home

echo "=== SELFHOST ENV ==="
uname -a
echo "nproc=$(nproc)"
rustc --version
cargo --version

echo "=== STEP 1: rustc compile & run hello.rs ==="
cat > /tmp/hello.rs <<'RS'
fn main() {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    println!("HELLO_FROM_SELFHOST_RUSTC cpus={}", cpus);
}
RS
t0=$(date +%s)
rustc -C linker=cc /tmp/hello.rs -o /tmp/hello
rc=$?
echo "hello_rustc_rc=$rc"
if [ "$rc" = 0 ]; then
    /tmp/hello
fi

echo "=== STEP 2: cargo build --offline (compiling ferrite kernel inside ferrite!) ==="
cd /src
t1=$(date +%s)
cargo build --offline -j "$(nproc)"
krc=$?
t2=$(date +%s)
echo "kernel_cargo_rc=$krc elapsed=$((t2 - t1))s"
if [ "$krc" = 0 ]; then
    ls -lh target/x86_64-unknown-none/debug/ferrite
    sha256sum target/x86_64-unknown-none/debug/ferrite
fi
echo "SELFHOST_EXIT=$krc"
poweroff -f
EOF
    chmod +x "$ROOT/init"

    echo "[selfhost] packing cpio..."
    (cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/selfhost/initramfs.cpio
    ls -lh build/selfhost/initramfs.cpio
fi

echo "[selfhost] booting $KERNEL (SMP=$SMP, MEM=$MEM)..."
if [ "$KERNEL" = linux ]; then
    LAPP="console=ttyS0 quiet panic=-1 mitigations=off no_kvmclock nokaslr no_kvm_pv_unhalt no_kvm_pv_tlb_flush no_kvm_pv_eoi"
    timeout -s KILL "$TIMEOUT" qemu-system-x86_64 \
        -machine q35 -enable-kvm -cpu host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-sched-yield,-kvm-steal-time,-kvm-asyncpf,-kvm-asyncpf-int \
        -smp "$SMP" -m "$MEM" -display none -monitor none -serial stdio -no-reboot \
        -kernel /boot/vmlinuz-linux -initrd build/selfhost/initramfs.cpio -append "$LAPP" </dev/null 2>&1 || true
else
    timeout -s KILL "$TIMEOUT" qemu-system-x86_64 \
        -machine q35 -enable-kvm -cpu host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-sched-yield,-kvm-steal-time,-kvm-asyncpf,-kvm-asyncpf-int \
        -smp "$SMP" -m "$MEM" -display none -monitor none -serial stdio -no-reboot \
        -device isa-debug-exit,iobase=0xf4,iosize=4 \
        -kernel "$KBIN" -initrd build/selfhost/initramfs.cpio -append "" </dev/null 2>&1 || true
fi
