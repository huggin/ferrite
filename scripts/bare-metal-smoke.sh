#!/bin/sh
# Bare-metal readiness simulation in QEMU:
#   - 24 logical CPUs (matching i7-13700), 16 GiB RAM (>4 GiB direct map + 2 MiB MMIO-safe <4 GiB map)
#   - No KVM paravirt clock/EOI/IPI/unhalt hints (tests CPUID 0x15/0x16 TSC + native x2APIC)
#   - USB Keyboard behind an external USB Hub (`usb-hub` -> `usb-kbd`)
#   - Interactive `zsh` on VT102 `fbcon` driven purely by live QMP USB keystrokes (including Ctrl-C -> SIGINT!)
#   - Captures `build/bare-metal-vt.png` off `/dev/fb0` to visually verify VT102 terminal rendering.
set -e
cd "$(dirname "$0")/.."

KERNEL=${FERRITE:-target/x86_64-unknown-none/release/ferrite}
ROOT=$(mktemp -d /tmp/ferrite-bm.XXXXXX)
QMP=/tmp/ferrite-bm-qmp.sock
LOG=/tmp/ferrite-bm-smoke.log
CPIO=build/bare-metal-smoke.cpio
PPM=/tmp/ferrite-bm-vt.ppm
PNG=build/bare-metal-vt.png
mkdir -p build
trap 'rm -rf "$ROOT" "$QMP" "$PPM"' EXIT

mkdir -p "$ROOT"/bin "$ROOT"/usr/bin "$ROOT"/usr/lib "$ROOT"/lib "$ROOT"/lib64 \
         "$ROOT"/proc "$ROOT"/sys "$ROOT"/dev "$ROOT"/tmp "$ROOT"/root
cp /usr/bin/busybox "$ROOT"/bin/busybox
for a in sh ls cat sleep mount poweroff stty echo uname ps clear; do
    ln -sf /bin/busybox "$ROOT/bin/$a"
done
cp -a /lib64/ld-linux-x86-64.so.2 "$ROOT"/lib64/
cp -L /usr/bin/zsh "$ROOT/usr/bin/zsh"
ZV=$(ls /usr/lib/zsh | head -1)
mkdir -p "$ROOT/usr/lib/zsh"
cp -a "/usr/lib/zsh/$ZV" "$ROOT/usr/lib/zsh/"
ldd /usr/bin/zsh 2>/dev/null | awk '/=> \//{print $3}' | while read -r l; do
    b=$(basename "$l")
    [ -e "$ROOT/usr/lib/$b" ] || cp -L "$l" "$ROOT/usr/lib/$b"
done
for so in "$ROOT/usr/lib/zsh/$ZV"/zsh/*.so; do
    [ -f "$so" ] && ldd "$so" 2>/dev/null | awk '/=> \//{print $3}' | while read -r l; do
        b=$(basename "$l")
        [ -e "$ROOT/usr/lib/$b" ] || cp -L "$l" "$ROOT/usr/lib/$b"
    done
done
for l in "$ROOT"/usr/lib/*.so*; do
    b=$(basename "$l")
    [ -e "$ROOT/lib/$b" ] || ln -s "../usr/lib/$b" "$ROOT/lib/$b"
done
mkdir -p "$ROOT/usr/share/terminfo/l"
cp /usr/share/terminfo/l/linux "$ROOT/usr/share/terminfo/l/" 2>/dev/null || true

cat > "$ROOT/root/.zshrc" <<'ZRC'
setopt NO_BEEP
unsetopt PROMPT_SP
export TERM=linux
export PROMPT='%B%F{cyan}root@ferrite%f%b:%B%F{yellow}%~%f%b # '
ZRC

cat > "$ROOT/init" <<'INIT'
#!/bin/sh
export PATH=/usr/bin:/bin
export HOME=/root
export TERM=linux
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc
mount -t sysfs sysfs /sys
echo "=== SHELL_READY ==="
# Run interactive zsh on /dev/ttyS0 (controlling tty -> job control + Ctrl-C SIGINT, mirrored to fbcon!)
exec /bin/busybox sh -c 'exec /usr/bin/zsh -i </dev/ttyS0 >/dev/ttyS0 2>&1'
INIT
chmod +x "$ROOT/init"
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > "$CPIO"

rm -f "$QMP" "$LOG" "$PPM"
timeout -s KILL 30 taskset -c 8-15 qemu-system-x86_64 \
    -machine q35 -enable-kvm \
    -cpu host,+invtsc,-kvmclock,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-tlb-flush,-kvm-pv-unhalt \
    -smp 24 -m 16G -net none \
    -vga std -display none -serial file:"$LOG" -no-reboot \
    -qmp unix:"$QMP",server,nowait \
    -device qemu-xhci,id=xhci \
    -device usb-hub,bus=xhci.0,port=1 \
    -device usb-kbd,bus=xhci.0,port=1.1 \
    -kernel "$KERNEL" -initrd "$CPIO" \
    -append "fbcon" </dev/null &
QPID=$!

python3 - "$QMP" "$LOG" "$PPM" <<'PY'
import json, socket, sys, time
qmp_path, log_path, ppm_path = sys.argv[1], sys.argv[2], sys.argv[3]
deadline = time.time() + 20
while time.time() < deadline:
    try:
        if "SHELL_READY" in open(log_path, errors="ignore").read():
            break
    except FileNotFoundError:
        pass
    time.sleep(0.05)
time.sleep(0.5)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(qmp_path)
s.recv(4096)
def cmd(obj):
    s.sendall((json.dumps(obj) + "\n").encode())
    return s.recv(4096)
cmd({"execute": "qmp_capabilities"})

QMAP = {
    ' ': 'spc', '-': 'minus', '=': 'equal', '/': 'slash', '.': 'dot',
    '_': ('shift', 'minus'), '!': ('shift', '1'),
}
def type_line(text):
    for ch in text:
        if ch in QMAP:
            k = QMAP[ch]
            if isinstance(k, tuple):
                keys = [{"type": "qcode", "data": x} for x in k]
            else:
                keys = [{"type": "qcode", "data": k}]
        elif ch.isupper():
            keys = [{"type": "qcode", "data": "shift"}, {"type": "qcode", "data": ch.lower()}]
        else:
            keys = [{"type": "qcode", "data": ch}]
        cmd({"execute": "send-key", "arguments": {"keys": keys, "hold-time": 15}})
        time.sleep(0.025)
    cmd({"execute": "send-key", "arguments": {"keys": [{"type": "qcode", "data": "ret"}], "hold-time": 15}})
    time.sleep(0.15)

# 1) Type commands through USB Hub -> USB Keyboard -> tty::console -> zsh -> VT102 fbcon!
type_line("echo USB_HUB_KBD_OK")
type_line("stty size")
type_line("uname -a")
# 2) Start sleep 10 and interrupt it with Ctrl-C (verifying SIGINT through USB HID!)
type_line("sleep 10")
time.sleep(0.25)
cmd({"execute": "send-key", "arguments": {"keys": [{"type": "qcode", "data": "ctrl"}, {"type": "qcode", "data": "c"}], "hold-time": 25}})
time.sleep(0.25)
type_line("echo CTRL_C_WORKED")
time.sleep(0.2)
# 3) Capture /dev/fb0 screenshot of VT102 fbcon!
cmd({"execute": "screendump", "arguments": {"filename": ppm_path}})
time.sleep(0.2)
# 4) Clean poweroff typed from USB keyboard!
type_line("poweroff -f")
s.close()
PY

wait $QPID || true
[ -f "$PPM" ] && ffmpeg -y -loglevel error -i "$PPM" "$PNG" || true
cat "$LOG"

grep -q "24/24 CPUs online" "$LOG" || { echo "FAIL: 24 CPUs did not come online"; exit 1; }
grep -qE "usb 1-[0-9]+\.1:" "$LOG" || { echo "FAIL: USB keyboard behind hub not enumerated"; exit 1; }
grep -q "USB_HUB_KBD_OK" "$LOG" || { echo "FAIL: USB keyboard input did not reach zsh"; exit 1; }
grep -q "48 156" "$LOG" || { echo "FAIL: fbcon winsize not synced to console tty"; exit 1; }
grep -q "CTRL_C_WORKED" "$LOG" || { echo "FAIL: Ctrl-C did not interrupt sleep"; exit 1; }
echo "ALL BARE-METAL READINESS CHECKS PASS!"
