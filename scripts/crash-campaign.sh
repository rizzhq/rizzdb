#!/usr/bin/env bash
# Phase 28 (spec, "Crash campaign"): the 300-run crash campaign of Phase 26 note 63, as one
# script. 50 seeds from FIRST_SEED × storage {reference, lsm, column} × {0 %, 50 %} `Async`
# commits, each `nexdb-experiment crash --rows 300 --iterations 2` with the backup stream on (the
# binary's default), built with `--profile release-checked` (debug assertions on). Runs are
# sequential. Writes one output file per run and `summary.txt` (passed and failed counts, each
# failing run's command line) into OUT_DIR, and exits non-zero if any run failed.
#
# Usage: scripts/crash-campaign.sh [FIRST_SEED] [OUT_DIR]
#   defaults: FIRST_SEED 1, OUT_DIR target/crash-campaign (git ignores target/)
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
first="${1:-1}"
out="${2:-$root/target/crash-campaign}"
seeds=50
storages=(reference lsm column)
asyncs=(0 50)
args=(--rows 300 --iterations 2)

if ! [[ "$first" =~ ^[0-9]+$ ]]; then
  echo "crash-campaign: FIRST_SEED must be a non-negative integer, got '$first'" >&2
  exit 2
fi
last=$((first + seeds - 1))

cd "$root" || exit 2
echo "crash-campaign: building nexdb-experiment (release-checked)"
if ! cargo build --quiet --profile release-checked -p nexdb-bench --bin nexdb-experiment; then
  echo "crash-campaign: build failed" >&2
  exit 2
fi
bin="$root/target/release-checked/nexdb-experiment"

mkdir -p "$out" || exit 2
# Only what an earlier campaign wrote is removed.
rm -f "$out"/run-*.txt "$out/summary.txt"

commit="$(git -C "$root" rev-parse HEAD 2>/dev/null || echo unknown)"
dirty=""
if [ -n "$(git -C "$root" status --porcelain --untracked-files=no -- crates Cargo.toml Cargo.lock 2>/dev/null)" ]; then
  dirty=" (with uncommitted changes under crates/)"
fi
start=$(date +%s)
passed=0
failed=0
failures=()
for ((seed = first; seed <= last; seed++)); do
  for storage in "${storages[@]}"; do
    for pct in "${asyncs[@]}"; do
      name="run-${storage}-async${pct}-seed${seed}.txt"
      cmd=(crash --storage "$storage" --seed "$seed" --async-percent "$pct" "${args[@]}")
      if "$bin" "${cmd[@]}" >"$out/$name" 2>&1; then
        passed=$((passed + 1))
      else
        status=$?
        failed=$((failed + 1))
        failures+=("FAILED seed $seed: nexdb-experiment ${cmd[*]} (exit $status; output $name)")
        echo "crash-campaign: FAILED seed $seed, $storage, async $pct % (exit $status)" >&2
      fi
    done
  done
  echo "crash-campaign: seed $seed done ($passed passed, $failed failed)"
done
elapsed=$(($(date +%s) - start))

{
  echo "crash campaign: seeds $first-$last x storage {${storages[*]}} x async {${asyncs[*]}} %, ${args[*]}, backups on"
  echo "binary: nexdb-experiment, profile release-checked, commit $commit$dirty"
  echo "runs: $((passed + failed)), passed: $passed, failed: $failed, elapsed: $elapsed s"
  for f in "${failures[@]}"; do
    echo "$f"
  done
} >"$out/summary.txt"
cat "$out/summary.txt"
[ "$failed" -eq 0 ]
