#!/bin/sh
# Build an initramfs: busybox + test binaries. Usage: mkinitramfs.sh OUT.cpio [INIT]
set -e
OUT=$(realpath -m "$1"); INIT=${2:-}
ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/usr/bin "$ROOT"/usr/sbin "$ROOT"/etc "$ROOT"/tests "$ROOT"/proc "$ROOT"/sys "$ROOT"/dev "$ROOT"/tmp "$ROOT"/root
cp /usr/bin/busybox "$ROOT"/bin/busybox
for a in $(/usr/bin/busybox --list-full); do [ -e "$ROOT/$a" ] || ln -s /bin/busybox "$ROOT/$a"; done
cp build/tests/* "$ROOT"/tests/ 2>/dev/null || true
[ -d user/scripts ] && cp user/scripts/* "$ROOT"/tests/ 2>/dev/null || true
# glibc runtime for dynamically linked binaries
mkdir -p "$ROOT"/usr/lib
for l in ld-linux-x86-64.so.2 libc.so.6 libm.so.6; do cp -L /usr/lib/$l "$ROOT"/usr/lib/; done
ln -s usr/lib "$ROOT"/lib64; ln -s usr/lib "$ROOT"/lib
# FULL=1: CPython 3 (trimmed stdlib + extension deps) and the user/py tests
if [ -n "$FULL" ]; then
  PV=$(python3 -c 'import sys;print(f"python{sys.version_info[0]}.{sys.version_info[1]}")')
  cp -L /usr/bin/python3 "$ROOT"/usr/bin/python3
  rsync -a --exclude site-packages --exclude test --exclude idlelib --exclude tkinter --exclude ensurepip \
    --exclude turtledemo --exclude '__pycache__' --exclude 'config-*' /usr/lib/$PV "$ROOT"/usr/lib/
  for so in /usr/bin/python3 /usr/lib/$PV/lib-dynload/*.so; do ldd "$so" | awk '/=> \//{print $3}'; done | sort -u |
    while read -r l; do [ -e "$ROOT/usr/lib/$(basename "$l")" ] || cp -L "$l" "$ROOT"/usr/lib/; done
  for t in user/py/*.py; do cp "$t" "$ROOT"/tests/py_$(basename "$t" .py); chmod +x "$ROOT"/tests/py_$(basename "$t" .py); done
fi
echo "root:x:0:0:root:/root:/bin/sh" > "$ROOT"/etc/passwd
echo "root:x:0:" > "$ROOT"/etc/group
if [ -n "$INIT" ]; then cp "$INIT" "$ROOT"/init; chmod +x "$ROOT"/init; fi
(cd "$ROOT" && find . | sort | cpio -o -H newc --quiet) > "$OUT"
