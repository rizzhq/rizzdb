#!/bin/bash
# Startup script of a one-shot RizzDB measurement VM (docs/bench-gcp.md, Phase 18 spec "Suites").
# Reads its job from instance metadata, measures, uploads to Cloud Storage after every
# command, deletes itself.
#
# Dry run (no VM, no setup): RIZZDB_SUITE_DRY=1 bash gce-startup.sh <suite>
#
# Phase 30b item 12: a failure of the DuckDB side (download, SHA-256 check, load, a query, the
# result export), of `fio`, of the upload or of the result cross-check fails the run at once
# (`die`: failures.txt, status `failed`, uploaded, the VM deleted), as `set -e` would; a
# measured command that exits non-zero is still recorded and the suite goes on (status
# `partial`). The self-test of these paths, with stubbed tools, is
# `scripts/tests/gce_startup_test.sh` (it sources this file with RIZZDB_STARTUP_LIB=1, which
# defines the functions and returns).
set -uo pipefail
export HOME=/root
REPO=/opt/nexdb
BIN=$REPO/target/release
# Phase 29a (criterion 5): the `verify` build (shadow validator, test hooks) for `correctness`,
# `recovery`'s ratio and `scan-costs`; every timed step runs the measurement build in $BIN.
VBIN=$REPO/target/verify/release
# P2's pinned DuckDB and the SHA-256 of its release zip (duckdb_cli-linux-amd64.zip; the hash
# P2's runs recorded in duckdb-install.txt). A new version needs its zip's hash here.
DUCKDB_VERSION=v1.1.3
DUCKDB_SHA256=efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43
# Phase 30b close protocol step 3 (amendment row 114): the current DuckDB release beside P2's,
# pinned the same way. v1.5.6 is the newest release whose duckdb_cli-linux-amd64.zip the
# GitHub release URL served on 2026-11-28 (the zip downloaded twice, both hashing to this);
# the tags v2.0.0 and v2.0.1 exist, but that URL answers 404 for them.
DUCKDB_CURRENT_VERSION=v1.5.6
DUCKDB_CURRENT_SHA256=6e89deac1ebbc36eed0291caf8b567b030c7b86ac35998f71854e22b3c5d5e2f
DUCKDB_DIR=/opt
# The disks' mount points, the page-cache knob, the timing tool, the upload's backoff and the
# result comparison (variables so the self-test can point them elsewhere; review of items
# 9-12, row 11: no command below names /mnt or /usr/bin/time itself).
MNT=/mnt
NVME=$MNT/nvme
PD=$MNT/pd
DROP_CACHES=/proc/sys/vm/drop_caches
TIME=/usr/bin/time
SLEEP='sleep'
COMPARE=$REPO/scripts/bench/compare-results.py

# ---- suites (functions, so a dry run can list them) -------------------------------------

suite_smoke() {
  fio_disk nvme
  fio_disk pd
  for d in nvme pd; do
    run_cmd "commit-disk-$d" "$BIN/rizzdb-experiment" commit-disk --dir "$MNT/$d/commit-disk"
  done
}

suite_baseline() {
  fio_disk nvme
  fio_disk pd
  for d in nvme pd; do
    run_cmd "commit-disk-$d" "$BIN/rizzdb-experiment" commit-disk --dir "$MNT/$d/commit-disk" \
      --fio-p50-us "$(fio_p50_us "$d")"
  done
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  run_cmd eshop-pd "$BIN/rizzdb-experiment" eshop --dir "$PD/eshop"
  eshop_half eshop-paced-nvme "$NVME/eshop-paced" eshop-nvme
  run_cmd latency-reference "$BIN/rizzdb-experiment" latency --seconds 60
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm
  run_cmd wa-lsm "$BIN/rizzdb-experiment" latency --seconds 600 --storage lsm
  run_cmd wa-column "$BIN/rizzdb-experiment" latency --seconds 600 --storage column
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000
  run_cmd recovery-lsm "$VBIN/rizzdb-experiment" recovery --storage lsm --rows 1000000
  run_cmd recovery-column "$VBIN/rizzdb-experiment" recovery --storage column --rows 1000000
}

# Phase 20 item 4: group commit on both disks, with and without WAL preallocation (exits 2, 5,
# 6), then the e-shop closed loop and paced at half its rate (as suite_baseline).
# The preallocated runs are gated against fio's overwrite job (the file written in full first,
# no fallocate): a preallocated WAL segment is overwritten in place, so fio's default job
# (unwritten extents converted on every write) is not comparable.
suite_commit() {
  commit_disks
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  eshop_half eshop-paced-nvme "$NVME/eshop-paced" eshop-nvme
}

# commit_disks: suite_commit's fio jobs and group-commit runs (Phase 20 item 4), also the
# first part of suite_p2.
commit_disks() {
  fio_disk nvme
  fio_disk pd
  fio_disk nvme overwrite
  fio_disk pd overwrite
  for d in nvme pd; do
    run_cmd "commit-disk-$d" "$BIN/rizzdb-experiment" commit-disk --dir "$MNT/$d/commit-disk" \
      --fio-p50-us "$(fio_p50_us "$d")"
    run_cmd "commit-disk-prealloc-$d" "$BIN/rizzdb-experiment" commit-disk \
      --dir "$MNT/$d/commit-disk" --preallocate --fio-p50-us "$(fio_p50_us "$d" overwrite)"
  done
}

# Phase 21 (exits 5 and 7): the LSM read path and the CPU baseline on SimVfs (decision log
# row 4), the e-shop and the analytics comparison on NVMe. Three runs before item 1a and three
# after item 9; criteria compare medians.
suite_reads() {
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  run_cmd eshop-analytics "$BIN/rizzdb-experiment" eshop-analytics --dir "$NVME/analytics" \
    --lines "${RIZZDB_LINES:-10000000}" --csv "$NVME/lines.csv"
}

# Phase 23 (exits 8, 10, 11): suite_reads plus the e-shop paced at a fixed rate (180 ops/s,
# RIZZDB_RATE to override), the same in the pre and the post runs, so latencies compare at
# equal load (Phase 21 retro). The history gate reads the paced run's service-time p99 and
# needs >= 2000 history samples; RIZZDB_PACED_SECONDS lengthens the run if a run falls short.
suite_indexes() {
  suite_reads
  run_cmd eshop-paced-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop-paced" \
    --rate "${RIZZDB_RATE:-180}" --seconds "${RIZZDB_PACED_SECONDS:-120}"
}

# Phase 24 (exits 3, 4, 5, 7): the LSM reads (with the fixed per-query cost kinds), the LSM
# commit latency, the e-shop closed loop and paced at 180 ops/s (RIZZDB_RATE,
# RIZZDB_PACED_SECONDS as suite_indexes), and the selectivity sweep facet-sel on SimVfs. No
# eshop-analytics (spec decision 11). The same in the pre and the post runs.
# Phase 24b (exit 6): the pre runs use this suite unchanged; with RIZZDB_FACET_SEL_MULTI=1 (set
# by suite_facets-multi, which the post runs use) a sixth command runs facet-sel --multi (one
# three-position index per table) after the unchanged facet-sel. The pre code refuses --multi.
suite_facets() {
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  run_cmd eshop-paced-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop-paced" \
    --rate "${RIZZDB_RATE:-180}" --seconds "${RIZZDB_PACED_SECONDS:-120}"
  run_cmd facet-sel "$BIN/rizzdb-experiment" facet-sel --rows 1000000 --iterations 5
  if [ -n "${RIZZDB_FACET_SEL_MULTI:-}" ]; then
    run_cmd facet-sel-multi "$BIN/rizzdb-experiment" facet-sel --rows 1000000 --iterations 5 \
      --multi
  fi
}

# Phase 24b post runs (p24b-post-1..3): suite_facets with the facet-sel --multi run. The
# gateway passes no environment to the VM, so the suite sets the variable itself; the paced
# overrides keep their defaults.
suite_facets-multi() {
  local RIZZDB_FACET_SEL_MULTI=1
  suite_facets
}

# Phase 25a (exits 3-6, 8, 9, 13): the same in the pre and the post runs. lsm-reads runs the
# reference, LSM and column-primary tables (the column-primary and ids-only kinds); latency is
# index-only (decision 8); the e-shop closed loop, then paced at 180 ops/s with the analytics
# thread paced at 5 queries/s (decision 16); facet-sel (sel_col and sel_proj compacted, decision
# 17); write amplification at 100 commits/s; the analytics comparison with DuckDB.
suite_columns() {
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm \
    --representations index
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  run_cmd eshop-paced-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop-paced" \
    --rate "${RIZZDB_RATE:-180}" --seconds "${RIZZDB_PACED_SECONDS:-120}" --analytics-rate 5
  run_cmd facet-sel "$BIN/rizzdb-experiment" facet-sel --rows 1000000 --iterations 5
  run_cmd wa-lsm-100 "$BIN/rizzdb-experiment" latency --seconds 600 --storage lsm \
    --commit-rate 100
  suite_analytics
}

# Phase 25a (exit 9, decision log row 5): the analytics comparison at 50 M lines. The gateway
# passes no environment to the VM, so the suite sets RIZZDB_LINES itself (row 26).
suite_analytics-50m() {
  local RIZZDB_LINES=50000000
  suite_analytics
}

# Phase 26 (exit 4, decision log row 38: equal work): the pre run p26-pre-1 on item 26a/0's
# engine (unchanged), and the criterion-6 part of the post runs. wa-eq-100 and wa-eq commit
# the same 600 000 transactions at 100 commits/s and at the default rate (≈ 1 000), with
# checkpoints and gc rounds counted in commits (finding M1); P1's 600-s run at 100 and
# 30 commits/s is reported beside them; lsm-reads --unsettled reads an unsettled level 0
# (finding M4). All on SimVfs (row 4: a byte ratio).
suite_ops-pre() {
  wa_runs
  run_cmd wa-lsm-30 "$BIN/rizzdb-experiment" latency --seconds 600 --storage lsm \
    --commit-rate 30
  run_cmd lsm-reads-unsettled "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000 \
    --unsettled
  # Exit 9's recovery gate needs a pre figure; the p25b-post runs (suite columns) have none.
  run_cmd recovery-lsm-pre "$VBIN/rizzdb-experiment" recovery --storage lsm --rows 1000000
}

# Phase 26 post runs (p26-post-1..3; exits 4, 8, 9): suite_ops-pre plus the no-regression runs
# compared with p25b-post-1..3 (the same arguments as suite_columns), and exit 8's
# backup-nvme (item 26b/4): 20 backups of a 1 M-row LSM database under 100 commits/s on the
# NVMe disk, a window of equal length without, a restore check. backup-pd is cut (the spec's
# cut-list item 2: every export copies, so a second file system measures nothing new).
suite_ops() {
  suite_ops-pre
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  run_cmd eshop-paced-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop-paced" \
    --rate "${RIZZDB_RATE:-180}" --seconds "${RIZZDB_PACED_SECONDS:-120}" --analytics-rate 5
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm \
    --representations index
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000
  # Spec note 71 (reported, not gated): six flushed rounds of updates left in level 0.
  run_cmd lsm-reads-unsettled-updates "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 \
    --ops 20000 --unsettled-updates 6
  run_cmd recovery-lsm "$VBIN/rizzdb-experiment" recovery --storage lsm --rows 1000000
  run_cmd backup-nvme "$BIN/rizzdb-experiment" backup --dir "$NVME/backup" \
    --dest "$NVME/backup-dest" --rows 1000000 --commit-rate 100 --backups 20
}

# wa_runs: criterion 6's equal-work runs and P1's 600-s run at 100 commits/s (suite_ops-pre's
# first three commands, the runs behind p26-post-1..3; also suite p2-wa).
wa_runs() {
  run_cmd wa-eq-100 "$BIN/rizzdb-experiment" latency --storage lsm --commits 600000 \
    --checkpoint-commits 6000 --gc-commits 100 --commit-rate 100
  run_cmd wa-eq "$BIN/rizzdb-experiment" latency --storage lsm --commits 600000 \
    --checkpoint-commits 6000 --gc-commits 100
  run_cmd wa-lsm-100 "$BIN/rizzdb-experiment" latency --seconds 600 --storage lsm \
    --commit-rate 100
}

# Phase 26 lsm-reads rerun (p26-reads-1..3): after the bench's settle fix (1422cae), only
# exit 9's lsm-reads, with suite_ops' arguments, compared with p25b-post-1..3.
suite_ops-reads() {
  run_cmd lsm-reads "$BIN/rizzdb-experiment" lsm-reads --rows 1000000 --ops 20000
}

# Phase 27 item 27a/1 (exit 1; spec "Item 27a/1", decision 18, review rows 2, 18): Q3's
# profile at the Phase 26 close, p27-profile-1. In this order:
# 1. the standard release build (the VM's normal build): eshop-analytics 10 M with the DuckDB
#    side, as suite_analytics: the profile's reference, the prediction's base (decision 5) and
#    the no-regression base (decision 13);
# 2. scan-costs at 2 M lines from the `verify` build ($VBIN; it reports the gated kernel
#    counters, Phase 29a): the GCP constants and Q3's step replicas (summing to Q3's warm time,
#    exit 1);
# 3. the profiling build in target/prof (frame pointers, line tables), linux-perf, and two
#    eshop-analytics --reuse --only-query 3 runs of it on step 1's directory under
#    perf record -e cpu-clock -g (the VM has no PMU), their perf report --no-children and
#    perf annotate of the top symbols as text, and a perf stat run; the profiling build's Q3
#    is reported beside step 1's (q3-profile-summary.txt).
suite_q3-profile() {
  local RIZZDB_LINES=10000000
  suite_analytics
  run_cmd scan-costs "$VBIN/rizzdb-experiment" scan-costs --dir "$NVME/scan-costs" \
    --lines 2000000
  if [ -n "$DRY" ]; then echo "scan-costs-cleanup: rm -rf $NVME/scan-costs*";
  else rm -rf "$NVME"/scan-costs*; fi
  q3_perf
}

# q3_perf: step 3 of suite_q3-profile.
q3_perf() {
  local prof=/opt/nexdb/target/prof/release/rizzdb-experiment data="$NVME/perf" k
  local q3=(eshop-analytics --dir "$NVME/analytics" --lines "$RIZZDB_LINES" --reuse --only-query 3)
  if [ -n "$DRY" ]; then
    echo "perf-install: apt-get install -y linux-perf"
  else
    apt-get install -y -qq linux-perf > "$OUT/perf-install.txt" 2>&1 \
      || echo "perf-install exit $?" >> "$OUT/failures.txt"
    # Kernel symbols in the reports (root reads them anyway; recorded in perf-install.txt).
    sysctl -w kernel.kptr_restrict=0 kernel.perf_event_paranoid=-1 >> "$OUT/perf-install.txt" 2>&1
    perf --version >> "$OUT/perf-install.txt" 2>&1
    mkdir -p "$data"
  fi
  run_cmd prof-build env CARGO_TARGET_DIR=target/prof RUSTFLAGS=-Cforce-frame-pointers=yes \
    CARGO_PROFILE_RELEASE_DEBUG=line-tables-only cargo build --release -q -p rizzdb-bench
  if [ -z "$DRY" ] && [ ! -x "$prof" ]; then
    echo "q3-perf skipped: no profiling build" >> "$OUT/failures.txt"; upload; return 0
  fi
  for k in 1 2; do
    run_cmd "q3-perf-$k" perf record -e cpu-clock -g -o "$data/q3-$k.data" -- "$prof" "${q3[@]}"
    perf_text "q3-perf-$k-report" report -i "$data/q3-$k.data" --no-children --stdio \
      --percent-limit 0.5
    perf_text "q3-perf-$k-report-flat" report -i "$data/q3-$k.data" --no-children --stdio \
      -g none --sort dso,symbol
    perf_text "q3-perf-$k-annotate" annotate -i "$data/q3-$k.data" --stdio --percent-limit 2
  done
  run_cmd q3-perf-stat perf stat -e cpu-clock,task-clock,context-switches,cpu-migrations,page-faults \
    -- "$prof" "${q3[@]}"
  if [ -n "$DRY" ]; then
    echo "q3-profile-summary: Q1-Q3 warm median of eshop-analytics, q3-perf-1, q3-perf-2, q3-perf-stat"
    return 0
  fi
  for f in eshop-analytics q3-perf-1 q3-perf-2 q3-perf-stat; do
    echo "$f ($( [ "$f" = eshop-analytics ] && echo standard || echo profiling ) build): $(grep -h 'Q1-Q3 warm median' "$OUT/$f.txt")"
  done > "$OUT/q3-profile-summary.txt" 2>&1
  rm -rf "$data"
  upload
}

# perf_text NAME ARGS...: `perf ARGS` to NAME.txt (a text output of a recorded profile); a
# failure is written to failures.txt.
perf_text() {
  local name=$1; shift
  if [ -n "$DRY" ]; then echo "$name: perf $*"; return 0; fi
  perf "$@" > "$OUT/$name.txt" 2> "$OUT/$name.err" || echo "$name exit $?" >> "$OUT/failures.txt"
  upload
}

# Phase 27 item 27b/0 (spec "Suites"): P2's criteria 1-4 and 7 (P1 2, 4, 6, 8) on one host and
# commit, in the order of the spec's table. The half-load run follows Phase 18's protocol
# unchanged (decisions 7, 19): half of this run's closed-loop ops/s, no executor, no
# preallocation, analytics unpaced. The 50 M analytics line writes its files with the suffix
# -50m, in a fresh directory and DuckDB file.
suite_p2() {
  commit_disks
  run_cmd eshop-nvme "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop"
  eshop_half eshop-half-nvme "$NVME/eshop-half" eshop-nvme eshop-half-rate
  local RIZZDB_LINES=10000000
  suite_analytics
  if [ -n "$DRY" ]; then
    echo "analytics-50m-cleanup: rm -rf $NVME/analytics; rm -f $NVME/duck.db* $NVME/lines.csv"
  else
    rm -rf "$NVME/analytics"; rm -f "$NVME"/duck.db* "$NVME/lines.csv"
  fi
  RIZZDB_LINES=50000000
  suite_analytics -50m
  run_cmd latency-reference "$BIN/rizzdb-experiment" latency --seconds 60
  run_cmd latency-lsm "$BIN/rizzdb-experiment" latency --seconds 60 --storage lsm \
    --representations index
  run_cmd recovery-lsm "$VBIN/rizzdb-experiment" recovery --storage lsm --rows 1000000
  run_cmd recovery-column "$VBIN/rizzdb-experiment" recovery --storage column --rows 1000000
  run_cmd correctness "$VBIN/rizzdb-experiment" correctness --seconds 600
  # Decision 16: the big table with its bitmap and ordered indexes on the NVMe file system.
  run_cmd ltm-lsm "$BIN/rizzdb-memory" larger-than-memory --dir "$NVME/ltm" --budget-mib 64 \
    --seconds 300 --representations --ordered
  run_cmd ltm-column "$BIN/rizzdb-memory" larger-than-memory --dir "$NVME/ltm" --budget-mib 64 \
    --seconds 300 --storage column --ordered
}

# Phase 27 item 27b/0: criterion 6's runs (decision 17), as in p26-post-1..3.
suite_p2-wa() {
  wa_runs
}

# Phase 30b item 10 (spec "Close measurement protocol", step 1, as amended by decision row
# 114): the close launch's three runs take seeds 1, 2 and 3 (P2's three launches all ran the
# CLI's default seed 1). Each run: the commands of P2's criteria 1-3 (commit-disk on both
# disks with and without preallocation, the e-shop closed loop and at half its rate, which
# report the commit rate, the checkout and facet percentiles and the largest commit) and
# criterion 6's run at 100 commits/s with checkpoints (wa-lsm-100); every file carries the
# suffix -s<seed>. The fio gates run once, before the runs; the analytics comparison once,
# after them (step 3), against P2's pinned DuckDB (the current release is cut, row 128); then P2's criterion-6 equal-work pair (wa_runs' wa-eq-100 and wa-eq,
# 600 000 commits each) once, with seed 1: three of them do not fit the four-hour limit. The
# longest command (wa-eq-100, about 6 100 s at P2's 97.8 commits/s) runs last, so a run that
# reaches the limit loses only it. The e-shop's measured seconds are 240 (row 130: the user's
# choice; one checkpoint at full load, three would not fit the limit).
suite_p3-close() {
  local eshop_seconds=240 seed d
  fio_disk nvme
  fio_disk pd
  fio_disk nvme overwrite
  fio_disk pd overwrite
  for seed in 1 2 3; do
    for d in nvme pd; do
      run_cmd "commit-disk-$d-s$seed" "$BIN/rizzdb-experiment" commit-disk \
        --dir "$MNT/$d/commit-disk" --fio-p50-us "$(fio_p50_us "$d")"
      run_cmd "commit-disk-prealloc-$d-s$seed" "$BIN/rizzdb-experiment" commit-disk \
        --dir "$MNT/$d/commit-disk" --preallocate --fio-p50-us "$(fio_p50_us "$d" overwrite)"
    done
    run_cmd "eshop-nvme-s$seed" "$BIN/rizzdb-experiment" eshop --dir "$NVME/eshop" \
      --seed "$seed" --seconds "$eshop_seconds"
    eshop_half "eshop-half-nvme-s$seed" "$NVME/eshop-half" "eshop-nvme-s$seed" \
      "eshop-half-rate-s$seed" --seed "$seed" --seconds "$eshop_seconds"
    run_cmd "wa-lsm-100-s$seed" "$BIN/rizzdb-experiment" latency --seconds 600 --storage lsm \
      --commit-rate 100 --seed "$seed"
  done
  local RIZZDB_LINES=10000000
  suite_analytics
  run_cmd wa-eq-s1 "$BIN/rizzdb-experiment" latency --storage lsm --commits 600000 \
    --checkpoint-commits 6000 --gc-commits 100 --seed 1
  run_cmd wa-eq-100-s1 "$BIN/rizzdb-experiment" latency --storage lsm --commits 600000 \
    --checkpoint-commits 6000 --gc-commits 100 --commit-rate 100 --seed 1
}

# suite_analytics [SUFFIX]: the analytics comparison at RIZZDB_LINES (default 10 M); every file
# it and duckdb_side write carries SUFFIX (default none). With RIZZDB_DUCKDB_CURRENT set, the
# DuckDB side runs a second time with the current release (files -current, Phase 30b close
# protocol step 3); both cross-checks must pass.
suite_analytics() {
  local sfx=${1:-}
  # Phase 30b item 9: each query's full result to analytics-results$sfx/ (the cross-check's
  # input); each cold query after a page-cache drop on its own open, which must have worked.
  run_cmd "eshop-analytics$sfx" "$BIN/rizzdb-experiment" eshop-analytics --dir "$NVME/analytics" \
    --lines "${RIZZDB_LINES:-10000000}" --csv "$NVME/lines.csv" --results "$OUT/analytics-results$sfx"
  # Review of items 9-12, row 5: a crash is reported as one, not as a missed page-cache drop.
  if [ -z "$DRY" ] && [ "$LAST_RC" -ne 0 ]; then
    die "eshop-analytics$sfx exit $LAST_RC (eshop-analytics$sfx.txt)"
  fi
  if [ -z "$DRY" ] && ! grep -q 'caches_dropped: true' "$OUT/eshop-analytics$sfx.txt"; then
    die "eshop-analytics$sfx: the page cache was not dropped before the cold queries"
  fi
  # Phase 25a (exit 3, bytes per row on disk): the database directory's bytes after the run.
  if [ -n "$DRY" ]; then echo "analytics-du$sfx: du -sb $NVME/analytics";
  else du -sb "$NVME/analytics" > "$OUT/analytics-du$sfx.txt" 2>&1; upload; fi
  duckdb_side "$sfx"
  if [ -n "${RIZZDB_DUCKDB_CURRENT:-}" ]; then
    duckdb_side "$sfx" "$DUCKDB_CURRENT_VERSION" "$DUCKDB_CURRENT_SHA256" -current
  fi
}

# ---- helpers -----------------------------------------------------------------------------

DRY=${RIZZDB_SUITE_DRY:-}

# run_cmd NAME CMD...: runs one command outside the ERR trap, records output, wall time, peak
# RSS and a failure line, then uploads the run directory. The exit code is in LAST_RC.
LAST_RC=0
run_cmd() {
  local name=$1; shift
  LAST_RC=0
  if [ -n "$DRY" ]; then echo "$name: $*"; return 0; fi
  echo "== $name: $* ($(date -Is))"
  mkdir -p "$NVME/commit-disk" "$NVME/eshop" "$NVME/eshop-paced" "$NVME/analytics" \
    "$PD/commit-disk" "$PD/eshop"
  local t0=$SECONDS rc
  "$TIME" -v -o "$OUT/$name.time" "$@" > "$OUT/$name.txt" 2>&1
  rc=$?
  LAST_RC=$rc
  echo "wall_seconds: $((SECONDS - t0))" >> "$OUT/$name.time"
  [ "$rc" -eq 0 ] || echo "$name exit $rc" >> "$OUT/failures.txt"
  # Free the disk for the next command (each command uses its own directory).
  rm -rf "$NVME/commit-disk" "$PD/commit-disk" "$NVME"/eshop* "$PD"/eshop* \
    "$NVME"/backup* "$NVME"/ltm*
  upload
  return 0
}

# fio_disk DISK [overwrite]: 4 KiB writes + fdatasync for 30 s; with "overwrite", into a file
# written in full first and without fallocate (--fallocate=none --overwrite=1), like a
# preallocated WAL segment. Output fio-DISK[-overwrite].json.
fio_disk() {
  local d=$1 mode=${2:-}
  local tag=$d extra=()
  if [ "$mode" = overwrite ]; then tag=$d-overwrite; extra=(--fallocate=none --overwrite=1); fi
  if [ -n "$DRY" ]; then
    echo "fio-$tag: fio 4 KiB write + fdatasync 30 s on $MNT/$d ${extra[*]}"; return 0
  fi
  # Phase 30b item 12: a failing fio, or an output without the p50, fails the run (before, the
  # gate was dropped and the run went on).
  local rc=0
  fio --name="fsync-$tag" --directory="$MNT/$d" --rw=write --bs=4k --size=256m --fdatasync=1 \
      --ioengine=sync --runtime=30 --time_based ${extra[@]+"${extra[@]}"} --output-format=json \
      > "$OUT/fio-$tag.json" || rc=$?
  rm -f "$MNT/$d/fsync-$tag"*
  [ "$rc" -eq 0 ] || die "fio-$tag exit $rc (fio-$tag.json)"
  local p50
  p50=$(jq -r '.jobs[0].sync.lat_ns.percentile["50.000000"] // empty' "$OUT/fio-$tag.json" 2>/dev/null)
  [ -n "$p50" ] || die "fio-$tag: no fdatasync p50 in fio-$tag.json"
  echo "$tag fio fdatasync p50 ns: $p50" >> "$OUT/fio-gate.txt"
  upload
}

# fio_p50_us DISK [overwrite]: that fio run's fdatasync p50 in µs (Phase 10 gate); fio_disk
# made sure it is there.
fio_p50_us() {
  local tag=$1${2:+-$2}
  [ -n "$DRY" ] && { echo "<fio p50 of $tag>"; return 0; }
  local ns
  ns=$(jq -r '.jobs[0].sync.lat_ns.percentile["50.000000"]' "$OUT/fio-$tag.json")
  echo "$((ns / 1000))"
}

# half_rate NAME: 50 % of the closed-loop ops/s of an eshop run (Phase 18 spec). Phase 27: no
# fallback rate; with no ops/s figure (or one below 2) it prints nothing and fails.
half_rate() {
  [ -n "$DRY" ] && { echo "<50 % of $1 ops/s>"; return 0; }
  local ops
  ops=$(grep -oP '[0-9.]+(?= ops/s)' "$OUT/$1.txt" 2>/dev/null | head -1)
  [ -n "$ops" ] || return 1
  awk -v o="$ops" 'BEGIN { r = int(o / 2); if (r < 1) exit 1; printf "%d", r }'
}

# eshop_half NAME DIR SRC [RATEFILE [ARGS...]]: the e-shop paced at half_rate SRC in DIR
# (Phase 18's protocol), with ARGS added (Phase 30b item 10: the seed and the seconds; RATEFILE
# may be empty). Without a figure the run is skipped and written to failures.txt; with
# RATEFILE the rate used is written to RATEFILE.txt.
eshop_half() {
  local name=$1 dir=$2 src=$3 ratefile=${4:-} rate
  shift $(($# < 4 ? $# : 4))
  if ! rate=$(half_rate "$src"); then
    echo "$name skipped: no ops/s figure of at least 2 in $src.txt" >> "$OUT/failures.txt"; upload; return 0
  fi
  if [ -n "$ratefile" ]; then
    if [ -n "$DRY" ]; then echo "$ratefile: the rate used ($rate)";
    else echo "rate: $rate ops/s (half of $src)" > "$OUT/$ratefile.txt"; fi
  fi
  run_cmd "$name" "$BIN/rizzdb-experiment" eshop --dir "$dir" --rate "$rate" "$@"
}

# duckdb_install VERSION SHA256 [SUFFIX [TAG]]: downloads DuckDB VERSION's CLI and checks the
# zip's SHA-256 before unpacking it (Phase 30b item 12); any failure fails the run. Without TAG
# (P2's pinned version) to $DUCKDB_DIR/duckdb.zip and $DUCKDB_DIR/duckdb, as P2's runs; with
# TAG to $DUCKDB_DIR/duckdb$TAG.zip and $DUCKDB_DIR/duckdb$TAG.d/duckdb. The log is
# duckdb-install$SUFFIX$TAG.txt; DUCK is set to the CLI's path.
duckdb_install() {
  local version=$1 sha=$2 sfx=${3:-} tag=${4:-}
  local zip=$DUCKDB_DIR/duckdb$tag.zip dir=$DUCKDB_DIR${tag:+/duckdb$tag.d}
  if ! {
    mkdir -p "$dir" \
      && curl -sSfL -o "$zip" \
        "https://github.com/duckdb/duckdb/releases/download/$version/duckdb_cli-linux-amd64.zip" \
      && echo "$sha  $zip" | sha256sum -c - \
      && unzip -o -q "$zip" -d "$dir" && sha256sum "$zip" "$dir/duckdb"
  } > "$OUT/duckdb-install$sfx$tag.txt" 2>&1; then
    die "duckdb-install$sfx$tag: download, SHA-256 check (expected $sha) or unzip of $version failed (duckdb-install$sfx$tag.txt)"
  fi
  DUCK=$dir/duckdb
}

# drop_page_cache: sync and drop the page cache before a cold query; a failure fails the run.
drop_page_cache() {
  if ! { sync && echo 3 > "$DROP_CACHES"; }; then die "cannot drop the page cache ($DROP_CACHES)"; fi
}

# duck_step LABEL N [timed]: one DuckDB CLI process (-bail: it stops at the first error) on the
# SQL from stdin (a file: see duckdb_side), against duckdb_side's $db, its output appended to $log and left in
# $OUT/duckdb-step.tmp. Review of items 9-12, row 4: the exit status alone is not trusted; the
# step fails the run on a non-zero exit, on an error line (`... Error: ...`), or unless the
# output holds exactly N `Run Time` lines (one per timed query; 0 for the load and the export).
# With `timed`, the process runs under $TIME -v (the load's resource figures).
duck_step() {
  local label=$1 want=$2 tmp=$OUT/duckdb-step.tmp rc=0 got
  if [ "${3:-}" = timed ]; then "$TIME" -v "$duck" -bail "$db" > "$tmp" 2>&1 || rc=$?
  else "$duck" -bail "$db" > "$tmp" 2>&1 || rc=$?; fi
  cat "$tmp" >> "$log"
  [ "$rc" -eq 0 ] || die "$name: $label exit $rc ($name.txt)"
  if grep -qE '^([A-Za-z]+ )*Error: ' "$tmp"; then die "$name: $label printed an error ($name.txt)"; fi
  got=$(grep -c '^Run Time (s): real ' "$tmp")
  [ "$got" -eq "$want" ] || die "$name: $label: $got Run Time lines, expected $want ($name.txt)"
}

# duckdb_side [SUFFIX [VERSION SHA256 TAG]]: DuckDB's load and queries over lines.csv, its full
# results as CSV, and the cross-check against eshop-analytics' (scripts/bench/compare-results.py
# --min-rows 1, every row of every query); every file carries SUFFIX and TAG (default none).
# Without VERSION, P2's pinned DuckDB; with it (Phase 30b close protocol step 3, the current
# release, TAG -current) its own install, database (duck$TAG.db), log (duckdb$SUFFIX$TAG.txt),
# result files (qN.duckdb$TAG.csv) and cross-check (crosscheck$SUFFIX$TAG.txt). Phase 30b items
# 9 and 12: each cold query runs in a fresh CLI process after a page-cache drop (before, one
# process ran Q1-Q3 after one drop); a failure of any step (duck_step), or a difference, fails
# the run.
duckdb_side() {
  local sfx=${1:-} version=${2:-$DUCKDB_VERSION} sha=${3:-$DUCKDB_SHA256} tag=${4:-}
  local name=duckdb$sfx$tag
  if [ -n "$DRY" ]; then
    echo "$name: $version (duckdb-install$sfx$tag, SHA-256 checked), load lines.csv, Q1-Q3 each cold (own process after a page-cache drop) and warm at threads 4 and 1, 5 extra warm rounds at threads 1, results to analytics-results$sfx/q1-q3.duckdb$tag.csv; every step -bail, its Run Time lines counted"
    echo "crosscheck$sfx$tag: compare-results.py --min-rows 1 analytics-results$sfx/qN.rizzdb.csv against qN.duckdb$tag.csv, N = 1..3 (a difference fails the run)"
    return 0
  fi
  duckdb_install "$version" "$sha" "$sfx" "$tag"
  local db=$NVME/duck$tag.db sql=$NVME/analytics/duckdb-load.sql q=$NVME/analytics/duckdb-queries.sql
  local results_sql=$NVME/analytics/duckdb-results.sql duck=$DUCK
  # Each step's SQL goes through a file, not a pipe: duck_step must not run in a subshell,
  # or its die would end only that subshell.
  local log=$OUT/$name.txt step=$OUT/duckdb-sql.tmp threads i rc
  echo "== duckdb $version (duckdb-install$sfx$tag.txt)" > "$log"
  echo "== load" >> "$log"
  duck_step load 0 timed < "$sql"
  for threads in 4 1; do
    for i in 1 2 3; do
      drop_page_cache
      echo "== cold threads=$threads q$i" >> "$log"
      { echo "SET threads = $threads;"; echo ".timer on"; sed -n "${i}p" "$q"; } > "$step"
      duck_step "cold q$i threads=$threads" 1 < "$step"
    done
    echo "== warm threads=$threads (3 rounds)" >> "$log"
    { echo "SET threads = $threads;"; echo ".timer on"; cat "$q" "$q" "$q"; } > "$step"
    duck_step "warm threads=$threads" 9 < "$step"
  done
  # Decision 6 (reported only, not the gated reading above): five more warm rounds at
  # threads=1 and each query's mean real time over them.
  echo "== extra warm threads=1 (5 rounds, reported only)" >> "$log"
  { echo "SET threads = 1;"; echo ".timer on"; cat "$q" "$q" "$q" "$q" "$q"; } > "$step"
  duck_step "extra warm" 15 < "$step"
  {
    echo "== extra warm threads=1 mean of 5 rounds (real s)"
    grep -oP 'Run Time \(s\): real \K[0-9.]+' "$OUT/duckdb-step.tmp" \
      | awk '{ s[(NR - 1) % 3] += $1; n[(NR - 1) % 3]++ }
             END { for (i = 0; i < 3; i++) if (n[i]) printf "q%d: %.4f (%d rounds)\n", i + 1, s[i] / n[i], n[i] }'
  } >> "$log"
  # The full results, once, outside the timed passes (eshop-analytics wrote the SQL with the
  # results directory in it; a TAG renames the files).
  echo "== results" >> "$log"
  sed "s/\.duckdb\.csv'/.duckdb$tag.csv'/g" "$results_sql" > "$step"
  duck_step "results export" 0 < "$step"
  rm -f "$OUT/duckdb-step.tmp" "$step"
  local res=$OUT/analytics-results$sfx out=$OUT/crosscheck$sfx$tag.txt
  echo "duckdb $version: compare-results.py --min-rows 1" > "$out"
  for i in 1 2 3; do
    rc=0
    python3 "$COMPARE" --min-rows 1 "$res/q$i.rizzdb.csv" "$res/q$i.duckdb$tag.csv" \
      > "$OUT/crosscheck.tmp" 2>&1 || rc=$?
    sed "s/^/q$i: /" "$OUT/crosscheck.tmp" >> "$out"; rm -f "$OUT/crosscheck.tmp"
    [ "$rc" -eq 0 ] || die "crosscheck$sfx$tag: q$i differs from DuckDB's or is missing (exit $rc, crosscheck$sfx$tag.txt)"
  done
  upload
}

suite_list() { declare -F | awk '{print $3}' | grep '^suite_' | sed 's/^suite_//' | grep -v '^list$'; }

# upload: copies the run directory to the bucket; five attempts, 5, 10, 20 and 40 s apart
# (75 s in all), then the run fails (Phase 30b item 12: before, a failed upload was ignored;
# review of items 9-12, row 9: two immediate attempts lost a launch's data to a short outage).
upload() {
  [ -n "$DRY" ] && return 0
  local err k
  for k in 1 2 3 4 5; do
    if err=$(gcloud storage cp -r "$OUT"/* "gs://$BUCKET/runs/$RUN/" 2>&1 > /dev/null); then
      return 0
    fi
    echo "upload attempt $k failed: $err"
    [ "$k" -eq 5 ] || "$SLEEP" $((5 << (k - 1)))
  done
  die "upload: gcloud storage cp failed 5 times: $(echo "$err" | tail -1)"
}

# finish STATUS: writes the status, uploads (best effort: an upload failure has already been
# recorded, and finishing must not recurse into die) and deletes the VM.
finish() {
  echo "finished: $(date -Is) status=$1"; echo "$1" > "$OUT/status"
  gcloud storage cp -r "$OUT"/* "gs://$BUCKET/runs/$RUN/" > /dev/null 2>&1 \
    || echo "final upload failed: status $1 is not in the bucket"
  gcloud compute instances delete "$NAME" --zone="$ZONE" --project="$PROJECT" --quiet
}

# die MESSAGE: fails the run now: MESSAGE to failures.txt, status `failed`, upload, delete.
die() {
  echo "fatal: $*"
  echo "$*" >> "$OUT/failures.txt"
  finish failed
  exit 1
}

# ---- VM steps (functions, so the self-test can run them with stubs) ---------------------

MD=http://metadata.google.internal/computeMetadata/v1
md() { curl -sf -H 'Metadata-Flavor: Google' "$MD/$1"; }

# clone_repo: the fallback clone of $COMMIT to $REPO, with a read-only token from Secret
# Manager (the gateway's bootstrap has normally cloned it already). Phase 30b item 12 (as the
# gateway's bootstrap, item 11): neither token is a command-line argument; curl reads the
# header from a file descriptor, git from its environment.
clone_repo() {
  local TOKEN GH
  TOKEN=$(md instance/service-accounts/default/token | jq -r .access_token)
  GH=$(curl -sf -H @<(printf 'Authorization: Bearer %s\n' "$TOKEN") \
    "https://secretmanager.googleapis.com/v1/projects/$PROJECT/secrets/github-nexdb-read/versions/latest:access" \
    | jq -r .payload.data | base64 -d)
  GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.https://github.com/.extraheader \
    GIT_CONFIG_VALUE_0="Authorization: Basic $(printf 'x-access-token:%s' "$GH" | base64 -w0)" \
    git clone -q https://github.com/rizzhq/rizzdb.git "$REPO"
  unset GH TOKEN; git -C "$REPO" checkout -q "$COMMIT"
}

# host_info: host.txt's machine, boot image, kernel, CPU, memory and disks. Review of items
# 9-12, row 10: the image family is not pinned (debian-12, for its security updates), so the
# image the VM booted is recorded.
host_info() {
  { echo "commit: $COMMIT"; echo "suite: $SUITE"; echo "machine: $(md instance/machine-type | awk -F/ '{print $NF}')"
    echo "image: $(md instance/image || echo unknown)"
    echo "zone: $ZONE"; echo "kernel: $(uname -r)"; echo "ulimit_n: $(ulimit -n)"; lscpu | grep -E 'Model name|^CPU\(s\)'
    free -g | head -2; lsblk -o NAME,MODEL,SIZE,ROTA,MOUNTPOINT; mount | grep "$MNT/" || true
  } > "$OUT/host.txt"
}

if [ -n "${RIZZDB_STARTUP_LIB:-}" ]; then
  # shellcheck disable=SC2317 # reached only when the file is executed, not sourced
  return 0 2> /dev/null || exit 0
fi

if [ -n "$DRY" ]; then
  OUT=/tmp/dry; "suite_${1:-smoke}"; exit 0
fi

# ---- VM setup ----------------------------------------------------------------------------

COMMIT=$(md instance/attributes/nexdb-commit)
SUITE=$(md instance/attributes/nexdb-suite || echo smoke)
RUN=$(md instance/attributes/nexdb-run)
BUCKET=$(md instance/attributes/nexdb-bucket)
PROJECT=$(md project/project-id)
ZONE=$(md instance/zone | awk -F/ '{print $NF}')
NAME=$(md instance/name)
OUT=/var/rizzdb-run; mkdir -p "$OUT"
exec > >(tee -a "$OUT/run.log") 2>&1
trap 'finish failed; exit 1' ERR
set -eE
echo "run=$RUN commit=$COMMIT suite=$SUITE start=$(date -Is)"
declare -F "suite_$SUITE" > /dev/null || { echo "unknown suite $SUITE"; false; }

# Open files: the LSM keeps one descriptor per run file (about 24 per million lines at the
# analytics load); the inherited soft limit of 1024 failed the 50 M line run (p25-analytics-50m-1).
# Raise it to 1 Mi, or to the hard limit if that is lower; recorded in host.txt.
ulimit -n 1048576 || ulimit -n "$(ulimit -Hn)" || true

# Disks: the local NVMe SSD and the pd-balanced comparison disk.
apt-get update -qq && apt-get install -y -qq build-essential git fio jq pkg-config python3 time unzip >/dev/null
mount_disk() { mkfs.ext4 -q -F "$1"; mkdir -p "$2"; mount -o noatime "$1" "$2"; }
mount_disk /dev/disk/by-id/google-local-nvme-ssd-0 "$NVME"
mount_disk /dev/disk/by-id/google-nexdb-pd "$PD"

# Host metadata.
host_info

# Source: the gateway's bootstrap has already cloned the commit to /opt/nexdb; a VM started
# with this script directly clones it here (clone_repo).
if [ ! -d "$REPO/.git" ]; then clone_repo; fi
cd "$REPO"
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none >/dev/null
# shellcheck disable=SC1091 # rustup writes this file on the VM at run time (not in the repository)
. "$HOME/.cargo/env"
rustup toolchain install "$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)" --profile minimal >/dev/null
T0=$(date +%s); cargo build --release -q -p rizzdb-bench; echo "build_seconds: $(( $(date +%s) - T0 ))" >> "$OUT/host.txt"
CARGO_TARGET_DIR=target/verify cargo build --release -q -p rizzdb-bench --features verify
upload

trap - ERR
set +e
"suite_$SUITE"
if [ -s "$OUT/failures.txt" ]; then finish partial; else finish ok; fi
