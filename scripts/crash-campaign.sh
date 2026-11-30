#!/usr/bin/env bash
# Phase 28 (spec, "Crash campaign"): the 300-run crash campaign of Phase 26 note 63, as one
# script. 50 seeds from FIRST_SEED × storage {reference, lsm, column} × {0 %, 50 %} `Async`
# commits, each `rizzdb-experiment crash --rows 300 --iterations 2` with the backup stream on (the
# binary's default), built with `--profile release-checked` (debug assertions on) and
# `--features verify` (Phase 29a: `crash` needs the test machinery). Runs are
# sequential, each under `timeout` (a run still going after the limit is stopped and counts as
# failed, "timed out"). Writes one output file per run and `summary.txt` (passed and failed
# counts, each failing run's command line) into OUT_DIR, and exits non-zero if any run failed.
# `summary.txt` is rewritten after every seed (its status line says "in progress" until the
# end), so a campaign cut off from outside leaves the counts so far; a build failure writes it
# too. The build and the runs use the same target directory (`CARGO_TARGET_DIR`, else
# `target/`, passed to cargo as `--target-dir`), so a stale binary is never run.
#
# Usage: scripts/crash-campaign.sh [FIRST_SEED] [OUT_DIR]
#   defaults: FIRST_SEED 1, OUT_DIR target/crash-campaign (git ignores target/)
#   CRASH_CAMPAIGN_TIMEOUT: the per-run limit in seconds (default 600; a run takes ~2 s)
#   CRASH_CAMPAIGN_SEEDS: the number of seeds (default 50; fewer only to test this script)
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
first="${1:-1}"
out="${2:-$root/target/crash-campaign}"
seeds="${CRASH_CAMPAIGN_SEEDS:-50}"
limit="${CRASH_CAMPAIGN_TIMEOUT:-600}"
storages=(reference lsm column)
asyncs=(0 50)
args=(--rows 300 --iterations 2)

if ! [[ "$first" =~ ^[0-9]{1,18}$ ]]; then
  echo "crash-campaign: FIRST_SEED must be a non-negative integer, got '$first'" >&2
  exit 2
fi
first=$((10#$first)) # a leading zero is decimal, not octal
for var in CRASH_CAMPAIGN_SEEDS=$seeds CRASH_CAMPAIGN_TIMEOUT=$limit; do
  if ! [[ "${var#*=}" =~ ^[1-9][0-9]{0,5}$ ]]; then
    echo "crash-campaign: ${var%%=*} must be a positive integer, got '${var#*=}'" >&2
    exit 2
  fi
done
if ! command -v timeout >/dev/null 2>&1; then
  echo "crash-campaign: 'timeout' (coreutils) is not installed" >&2
  exit 2
fi
last=$((first + seeds - 1))

cd "$root" || exit 2
target="${CARGO_TARGET_DIR:-$root/target}"
if [[ "$target" != /* ]]; then
  target="$root/$target"
fi
bin="$target/release-checked/rizzdb-experiment"

mkdir -p "$out" || exit 2
# Only what an earlier campaign wrote is removed.
rm -f "$out"/run-*.txt "$out/summary.txt"

commit="$(git -C "$root" rev-parse HEAD 2>/dev/null || echo unknown)"
dirty=""
if [ -n "$(git -C "$root" status --porcelain --untracked-files=no -- crates tests/model tests/seed \
  Cargo.toml Cargo.lock rust-toolchain.toml 2>/dev/null)" ]; then
  dirty=" (with uncommitted changes under crates/, tests/model, tests/seed, Cargo.toml, Cargo.lock or rust-toolchain.toml)"
fi
start=$(date +%s)
passed=0
failed=0
failures=()

# summary STATUS: (re)writes summary.txt.
summary() {
  {
    echo "crash campaign: seeds $first-$last x storage {${storages[*]}} x async {${asyncs[*]}} %, ${args[*]}, backups on, per-run limit $limit s"
    echo "binary: rizzdb-experiment, profile release-checked, commit $commit$dirty"
    echo "status: $1"
    echo "runs: $((passed + failed)), passed: $passed, failed: $failed, elapsed: $(($(date +%s) - start)) s"
    for f in "${failures[@]}"; do
      echo "$f"
    done
  } >"$out/summary.txt"
}

echo "crash-campaign: building rizzdb-experiment (release-checked) into ${target#"$root"/}"
cargo build --quiet --profile release-checked --target-dir "$target" -p rizzdb-bench \
  --bin rizzdb-experiment --features verify
build=$?
if [ "$build" -ne 0 ] || [ ! -x "$bin" ]; then
  why="exit $build"
  if [ "$build" -eq 0 ]; then
    why="exit 0, but no binary at $bin"
  fi
  failures+=("BUILD FAILED: cargo build --profile release-checked --target-dir $target -p rizzdb-bench --bin rizzdb-experiment --features verify ($why)")
  summary "build failed, no run started"
  echo "crash-campaign: build failed" >&2
  cat "$out/summary.txt"
  exit 2
fi

for ((seed = first; seed <= last; seed++)); do
  for storage in "${storages[@]}"; do
    for pct in "${asyncs[@]}"; do
      name="run-${storage}-async${pct}-seed${seed}.txt"
      cmd=(crash --storage "$storage" --seed "$seed" --async-percent "$pct" "${args[@]}")
      # -k: a run that ignores SIGTERM is killed 10 s later (exit 137).
      timeout -k 10 "$limit" "$bin" "${cmd[@]}" >"$out/$name" 2>&1
      status=$?
      if [ "$status" -eq 0 ]; then
        passed=$((passed + 1))
        continue
      fi
      failed=$((failed + 1))
      if [ "$status" -eq 124 ]; then
        why="timed out after $limit s"
      else
        why="exit $status"
      fi
      failures+=("FAILED seed $seed: rizzdb-experiment ${cmd[*]} ($why; output $name)")
      echo "crash-campaign: FAILED seed $seed, $storage, async $pct % ($why)" >&2
    done
  done
  summary "in progress (seed $seed of $first-$last done)"
  echo "crash-campaign: seed $seed done ($passed passed, $failed failed)"
done

summary "complete"
cat "$out/summary.txt"
[ "$failed" -eq 0 ]
