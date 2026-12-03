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
echo "root:x:0:0:root:/root:/bin/sh" > "$ROOT"/etc/passwd
echo "root:x:0:" > "$ROOT"/etc/group
if [ -n "$INIT" ]; then cp "$INIT" "$ROOT"/init; chmod +x "$ROOT"/init; fi
(cd "$ROOT" && find . | sort | cpio -o -H newc --quiet) > "$OUT"
