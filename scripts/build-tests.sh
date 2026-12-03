#!/bin/sh
# Compile every user/tests/*.c statically with musl.
set -e
mkdir -p build/tests
for f in user/tests/*.c; do
  n=$(basename "$f" .c)
  musl-gcc -static -O2 -Wall -o build/tests/$n "$f" -lpthread 2>&1 | grep -v '^$' || true
done
