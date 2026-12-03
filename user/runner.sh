#!/bin/sh
# PID 1 for comparison runs: run every test and print delimited output.
export PATH=/bin:/sbin:/usr/bin:/usr/sbin HOME=/root
mount -t proc proc /proc 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
cd /tmp
echo "@@BEGIN"
for t in $(ls /tests | sort); do
  case "$t" in *.sh) cmd="sh /tests/$t";; *) cmd="/tests/$t";; esac
  echo "=== $t"
  $cmd </dev/null 2>&1
  echo "--- exit=$?"
done
echo "@@END"
poweroff -f
