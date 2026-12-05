#!/bin/sh
# Build ferrite's disk root filesystem: everything scripts/mkinitramfs.sh puts in
# an initramfs (busybox, glibc, CPython, the test binaries) plus stock Arch
# tools from this host with their shared-library closures and data files, and
# user/rootfs/init (zsh on the console).
#   mkrootfs.sh DIR          copy into DIR, e.g. a mounted ext4 partition (run
#                            as a normal user: only that copy uses sudo, so
#                            files end up owned by root)
#   mkrootfs.sh -i IMG [SZ]  make an ext4 image of SZ (default 3G) for QEMU,
#                            with the features ferrite writes
# TOOLS overrides the tool list.
set -e
cd "$(dirname "$0")/.."
[ "$(id -u)" = 0 ] && { echo "mkrootfs: run as a normal user" >&2; exit 1; }
TOOLS=${TOOLS:-"zsh curl wget btop htop fastfetch nvim less jq file lspci lsusb evtest aplay speaker-test tmux rsync git ip"}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
R=$T/root; mkdir -p "$R"
FULL=1 BINS="$TOOLS" ./scripts/mkinitramfs.sh "$T/base.cpio" user/rootfs/init
(cd "$R" && cpio -idm --quiet < "$T/base.cpio")
add_libs() { ldd "$1" 2>/dev/null | awk '/=> \//{print $3}' | while read -r l; do [ -e "$R/usr/lib/$(basename "$l")" ] || cp -L "$l" "$R/usr/lib/"; done; }
# data the tools read at run time: nvim runtime, parsers and Lua modules, the
# C.UTF-8 locale (tmux), git helpers, PCI/USB names, ALSA config, terminfo
for d in /usr/share/nvim /usr/lib/nvim /usr/lib/lua /usr/share/lua /usr/lib/locale/C.utf8 /usr/lib/git-core /usr/share/git-core /usr/share/hwdata /usr/share/alsa \
         /usr/share/terminfo/t /usr/share/terminfo/s /usr/share/terminfo/l /usr/share/terminfo/x; do
  [ -e "$d" ] && mkdir -p "$R$(dirname "$d")" && cp -a "$d" "$R$(dirname "$d")/"
done
find "$R/usr/lib/git-core" "$R/usr/lib/nvim" "$R/usr/lib/lua" -type f 2>/dev/null | while read -r f; do add_libs "$f"; done
mkdir -p "$R/run" "$R/var/tmp" "$R/usr/local/bin" && chmod 1777 "$R/tmp" "$R/var/tmp"
cp user/rootfs/zshrc "$R/root/.zshrc"
echo ferrite > "$R/etc/hostname"
printf 'NAME=ferrite\nID=ferrite\nPRETTY_NAME="ferrite (Arch userland)"\n' > "$R/etc/os-release"
printf 'root:x:0:0:root:/root:/usr/bin/zsh\n' > "$R/etc/passwd"
printf '/usr/bin/zsh\n/bin/sh\n' > "$R/etc/shells"
if [ "$1" = -i ]; then
  rm -f "$2"; mkfs.ext4 -q -F -L ferrite -b 4096 -m 0 -O ^has_journal,^metadata_csum -E root_owner=0:0 -d "$R" "$2" "${3:-3G}"
  echo "mkrootfs: $2 ($(du -sh "$R" | cut -f1) of files)"
else
  [ -d "$1" ] || { echo "usage: mkrootfs.sh DIR | -i IMG [SIZE]" >&2; exit 1; }
  (cd "$R" && find . -mindepth 1 | sort | sudo cpio -pdm -R 0:0 --quiet "$(realpath "$1")")
  echo "mkrootfs: wrote $(du -sh "$R" | cut -f1) to $1"
fi
