#!/bin/sh
# Run the test suite on ferrite and on mainline Linux in identical QEMU VMs
# and diff the outputs. Usage: compare.sh [test-name-glob]
set -e
cd "$(dirname "$0")/.."
cargo build -q 2>&1 | grep -E '^error' && exit 1
./scripts/build-tests.sh
mkdir -p build/cmp
./scripts/mkinitramfs.sh build/cmp/tests.cpio user/runner.sh
extract() { sed -n '/@@BEGIN/,/@@END/p' | tr -d '\r' | grep -v '@@'; }
TIMEOUT=${TIMEOUT:-120} ./scripts/run.sh linux build/cmp/tests.cpio > build/cmp/linux.raw 2>&1 || true
TIMEOUT=${TIMEOUT:-120} ./scripts/run.sh ferrite build/cmp/tests.cpio > build/cmp/ferrite.raw 2>&1 || true
extract < build/cmp/linux.raw > build/cmp/linux.out
extract < build/cmp/ferrite.raw > build/cmp/ferrite.out
total=$(grep -c '^=== ' build/cmp/linux.out || true)
# per-test verdicts
awk '/^=== /{name=$2} {print > ("build/cmp/l." name)}' build/cmp/linux.out
awk '/^=== /{name=$2} {print > ("build/cmp/f." name)}' build/cmp/ferrite.out
pass=0; fail=""
for f in build/cmp/l.*; do
  n=${f#build/cmp/l.}
  if cmp -s "$f" "build/cmp/f.$n" 2>/dev/null; then pass=$((pass+1)); else fail="$fail $n"; fi
done
rm -f build/cmp/l.* build/cmp/f.*
echo "PASS $pass/$total"
[ -n "$fail" ] && echo "FAIL:$fail" && diff build/cmp/linux.out build/cmp/ferrite.out | head -${DIFFLINES:-60}
[ -z "$fail" ]
