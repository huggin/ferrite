#!/bin/sh
# Compile every user/tests/*.c statically with musl. The -Wno-* flags silence
# warnings about the deliberately bad pointers the error-path tests pass.
set -e
mkdir -p build/tests
for f in user/tests/*.c; do
  n=$(basename "$f" .c)
  musl-gcc -static -O2 -Wall -Wno-stringop-overflow -Wno-stringop-overread -Wno-array-bounds -Wno-format-truncation -Wno-nonnull -o build/tests/$n "$f" -lpthread 2>&1 | grep -v '^$' || true
done
# glibc, dynamically linked (the ABI libcuda needs)
for f in user/glibc/*.c; do
  n=$(basename "$f" .c)
  gcc -O2 -Wall -pthread -o build/tests/glibc_$n "$f" -ldl -lm 2>&1 | grep -v '^$' || true
done
