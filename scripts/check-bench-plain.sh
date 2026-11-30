#!/usr/bin/env bash
# Phase 29a (criterion 5, spec "Benchmarks and harnesses"): builds `rizzdb-bench` without
# features (the measurement build: no `verify`, so no `testing` in the engine) and runs every
# measurement command of `suite_p2` (`scripts/bench/gce-startup.sh`) that the spec puts in the
# measurement build, at the smallest scale. Fails unless each exits 0 and prints
# `testing: off`. Full tier (AGENTS.md).
#
# The binaries go to their own target directory (`target/bench-plain`): a workspace test
# build writes `rizzdb-experiment` with `verify` into `target/debug`.
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
target="$root/target/bench-plain"
cd "$root" || exit 1
if ! CARGO_TARGET_DIR="$target" cargo build -q -p rizzdb-bench; then
  echo "check-bench-plain: cargo build -p rizzdb-bench (no features) failed" >&2
  exit 1
fi
bin="$target/debug"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/check-bench-plain.XXXXXX") || exit 1
trap 'rm -rf "$scratch"' EXIT

failed=0
runs=0
# check NAME COMMAND...: runs COMMAND, which must exit 0 and print `testing: off`.
check() {
  local name=$1 out status
  shift
  runs=$((runs + 1))
  out="$scratch/$name.txt"
  "$@" >"$out" 2>&1
  status=$?
  if [ "$status" -ne 0 ]; then
    echo "check-bench-plain: $name exited $status:" >&2
    tail -n 20 "$out" >&2
    failed=1
  elif ! grep -qx 'testing: off' "$out"; then
    echo "check-bench-plain: $name did not print 'testing: off':" >&2
    head -n 5 "$out" >&2
    failed=1
  else
    echo "check-bench-plain: $name ok"
  fi
}
scratch_dir() {
  mkdir -p "$scratch/$1" && echo "$scratch/$1"
}

exp="$bin/rizzdb-experiment"
mem="$bin/rizzdb-memory"
check commit-disk "$exp" commit-disk --dir "$(scratch_dir commit-disk)" --seconds 1 \
  --paced-seconds 1
check commit-disk-prealloc "$exp" commit-disk --dir "$(scratch_dir commit-disk-prealloc)" \
  --preallocate --seconds 1 --paced-seconds 1
check eshop "$exp" eshop --dir "$(scratch_dir eshop)" --products 1000 --seconds 1
check eshop-half "$exp" eshop --dir "$(scratch_dir eshop-half)" --products 1000 --seconds 1 \
  --rate 100
check eshop-analytics "$exp" eshop-analytics --dir "$(scratch_dir analytics)" --lines 1000 \
  --csv "$scratch/lines.csv"
check latency-reference "$exp" latency --seconds 1 --rows 1000
check latency-lsm "$exp" latency --seconds 1 --rows 1000 --storage lsm --representations index
check recovery-lsm "$exp" recovery --storage lsm --rows 1000
check recovery-column "$exp" recovery --storage column --rows 1000
check ltm-lsm "$mem" larger-than-memory --dir "$(scratch_dir ltm-lsm)" --budget-mib 1 \
  --seconds 1 --representations --ordered
check ltm-column "$mem" larger-than-memory --dir "$(scratch_dir ltm-column)" --budget-mib 1 \
  --seconds 1 --storage column --ordered

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "check-bench-plain: ok ($runs commands, testing: off)"
