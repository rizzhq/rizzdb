#!/usr/bin/env bash
# Self-test of `scripts/bench/gce-startup.sh`'s failure paths with stubbed tools (Phase 30b
# item 12, spec "Test plan": "a dry run of the startup script's failure paths with stubbed
# tools"). Each case sources the startup script's functions (NEXDB_STARTUP_LIB=1) in a
# subshell, points its paths into a scratch directory, puts stubs of `gcloud`, `curl`, `fio`,
# `sync` and `time` first on PATH and a fake DuckDB CLI in a zip, runs one step, and checks
# the exit code, `status`, `failures.txt` and that the VM delete was called. Nothing leaves
# the machine: the stubs refuse to run unless they are the ones on PATH. Then every suite's
# dry run must exit 0. Run by `scripts/check-scripts.sh`; alone: `scripts/tests/gce_startup_test.sh`.
# The checks are strings `eval`ed by `check`, so their expansions are meant to wait (SC2016).
# shellcheck disable=SC2016
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
script="$root/scripts/bench/gce-startup.sh"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
stubs="$scratch/stubs"
mkdir -p "$stubs"
# A script without the library mode would run its VM setup (apt-get, mkfs) here when sourced.
if ! grep -q 'NEXDB_STARTUP_LIB' "$script"; then
  echo "gce_startup_test: $script has no NEXDB_STARTUP_LIB mode; not sourcing it" >&2
  exit 1
fi
failed=0
cases=0

# ---- stubs ---------------------------------------------------------------------------------

# gcloud: logs its arguments; `storage cp` fails while $scratch/upload-fails exists.
cat > "$stubs/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "gcloud $*" >> "$STUB_LOG"
if [ "$1 $2" = "storage cp" ] && [ -e "$STUB_DIR/upload-fails" ]; then
  echo "ERROR: (gcloud.storage.cp) stubbed failure" >&2; exit 1
fi
exit 0
EOF
# curl: "downloads" $STUB_DIR/duckdb.zip to the -o file; fails while curl-fails exists.
cat > "$stubs/curl" <<'EOF'
#!/usr/bin/env bash
echo "curl $*" >> "$STUB_LOG"
[ -e "$STUB_DIR/curl-fails" ] && { echo "curl: (22) stubbed 404" >&2; exit 22; }
out=
while [ $# -gt 0 ]; do [ "$1" = -o ] && { out=$2; shift; }; shift; done
cp "$STUB_DIR/duckdb.zip" "$out"
EOF
# fio: a JSON with a p50, or exit 1 (fio-fails), or no p50 (fio-no-p50).
cat > "$stubs/fio" <<'EOF'
#!/usr/bin/env bash
echo "fio $*" >> "$STUB_LOG"
[ -e "$STUB_DIR/fio-fails" ] && { echo "fio: stubbed failure" >&2; exit 1; }
if [ -e "$STUB_DIR/fio-no-p50" ]; then echo '{"jobs": [{"sync": {}}]}'; exit 0; fi
echo '{"jobs": [{"sync": {"lat_ns": {"percentile": {"50.000000": 812000}}}}]}'
EOF
printf '#!/usr/bin/env bash\necho sync >> "$STUB_LOG"\n' > "$stubs/sync"
# time -v CMD...: runs CMD.
printf '#!/usr/bin/env bash\nshift\nexec "$@"\n' > "$stubs/time"
chmod +x "$stubs"/*

# The fake DuckDB CLI (inside the zip curl hands out): prints a timer line per query; fails
# on the load (duck-fails-load), on a query whose text has the word in duck-fails-query, or
# on the export (duck-fails-results); writes each `COPY (...) TO 'F'` from
# $STUB_DIR/duckdb-results/<basename F>.
mkdir -p "$scratch/zipsrc"
cat > "$scratch/zipsrc/duckdb" <<'EOF'
#!/usr/bin/env bash
input=$(cat)
if grep -q 'CREATE TABLE' <<< "$input"; then
  [ -e "$STUB_DIR/duck-fails-load" ] && { echo "IO Error: stubbed load failure"; exit 1; }
  echo "loaded"; exit 0
fi
if grep -q '^COPY' <<< "$input"; then
  [ -e "$STUB_DIR/duck-fails-results" ] && { echo "IO Error: stubbed export failure"; exit 1; }
  grep -oE "TO '[^']+'" <<< "$input" | sed -E "s/TO '(.*)'/\1/" | while read -r f; do
    cp "$STUB_DIR/duckdb-results/$(basename "$f")" "$f"
  done
  exit 0
fi
if [ -e "$STUB_DIR/duck-fails-query" ] && grep -q "$(cat "$STUB_DIR/duck-fails-query")" <<< "$input"; then
  echo "Binder Error: stubbed query failure"; exit 1
fi
grep -c 'SELECT' <<< "$input" | while read -r n; do
  for _ in $(seq "$n"); do echo "Run Time (s): real 0.010 user 0.010 sys 0.000"; done
done
EOF
chmod +x "$scratch/zipsrc/duckdb"
python3 -I - "$scratch/zipsrc/duckdb" "$scratch/duckdb.zip" <<'EOF'
import sys
import zipfile

info = zipfile.ZipInfo("duckdb")
info.external_attr = 0o755 << 16
with zipfile.ZipFile(sys.argv[2], "w") as z, open(sys.argv[1], "rb") as f:
    z.writestr(info, f.read())
EOF
zip_sha=$(sha256sum "$scratch/duckdb.zip" | cut -d' ' -f1)

# ---- one case ------------------------------------------------------------------------------

# setup_case NAME: a fresh case directory with the analytics inputs and NexDB's results.
setup_case() {
  case_dir="$scratch/case-$1"
  rm -rf "$case_dir"
  mkdir -p "$case_dir/out/analytics-results" "$case_dir/nvme/analytics" "$case_dir/opt" \
    "$case_dir/stub/duckdb-results" "$case_dir/nvme/pd"
  cp "$scratch/duckdb.zip" "$case_dir/stub/duckdb.zip"
  : > "$case_dir/stub/log"
  : > "$case_dir/drop_caches"
  printf 'CREATE TABLE order_lines AS SELECT 1;\nCHECKPOINT;\n' > "$case_dir/nvme/analytics/duckdb-load.sql"
  printf 'SELECT 1 AS q1;\nSELECT 2 AS q2;\nSELECT 3 AS q3;\n' > "$case_dir/nvme/analytics/duckdb-queries.sql"
  local q
  for q in 1 2 3; do
    printf "COPY (SELECT %s) TO '%s/q%s.duckdb.csv' (HEADER, DELIMITER ',');\n" \
      "$q" "$case_dir/out/analytics-results" "$q" >> "$case_dir/nvme/analytics/duckdb-results.sql"
  done
  printf 'sum\n42\n' > "$case_dir/out/analytics-results/q1.nexdb.csv"
  printf 'category,sum\n1,10\n2,20\n' > "$case_dir/out/analytics-results/q2.nexdb.csv"
  printf 'category,sum\n2,5\n' > "$case_dir/out/analytics-results/q3.nexdb.csv"
  printf 'sum\n42\n' > "$case_dir/stub/duckdb-results/q1.duckdb.csv"
  # DuckDB's group order differs; the comparison sorts (the queries have no ORDER BY).
  printf 'category,sum\n2,20\n1,10\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
  printf 'category,sum\n2,5\n' > "$case_dir/stub/duckdb-results/q3.duckdb.csv"
  printf 'checks: [\n    1,\n    2,\n    3,\n],\n' > "$case_dir/out/eshop-analytics.txt"
}

# run_case NAME STEP...: runs STEP in a subshell with the startup script's functions; sets rc
# (read by the checks).
run_case() {
  shift
  (
    export STUB_LOG="$case_dir/stub/log" STUB_DIR="$case_dir/stub"
    PATH="$stubs:$PATH"
    if [ "$(command -v gcloud)" != "$stubs/gcloud" ] || [ "$(command -v curl)" != "$stubs/curl" ]; then
      echo "gce_startup_test: the stubs are not first on PATH" >&2; exit 99
    fi
    # shellcheck disable=SC1090,SC1091 # the script under test, sourced for its functions
    NEXDB_STARTUP_LIB=1 source "$script"
    # Assigned here, after the script's own values (shellcheck cannot see the use).
    # shellcheck disable=SC2034
    {
      OUT=$case_dir/out NVME=$case_dir/nvme DUCKDB_DIR=$case_dir/opt
      DROP_CACHES=$case_dir/drop_caches TIME=$stubs/time
      COMPARE=$root/scripts/bench/compare-results.py DUCKDB_SHA256=${CASE_SHA:-$zip_sha}
      BUCKET=test-bucket RUN=test-run NAME=test-vm ZONE=test-zone PROJECT=test-project
    }
    "$@"
  ) > "$case_dir/stdout" 2>&1
  # shellcheck disable=SC2034
  rc=$?
}

check() {
  cases=$((cases + 1))
  if ! eval "$2"; then
    echo "gce_startup_test: FAIL $1: $2" >&2
    echo "--- stdout" >&2; cat "$case_dir/stdout" >&2
    echo "--- failures.txt" >&2; cat "$case_dir/out/failures.txt" >&2 2>/dev/null
    failed=1
  fi
}

# expect_fatal NAME NEEDLE: the step failed the run: exit 1, status `failed`, NEEDLE in
# failures.txt, the status uploaded and the VM deleted.
expect_fatal() {
  check "$1" '[ "$rc" -eq 1 ]'
  check "$1" '[ "$(cat "$case_dir/out/status" 2>/dev/null)" = failed ]'
  check "$1" "grep -q -- \"$2\" \"\$case_dir/out/failures.txt\""
  check "$1" 'grep -q "gcloud compute instances delete test-vm" "$case_dir/stub/log"'
}

# ---- cases ---------------------------------------------------------------------------------

fio_then_flag() { fio_disk nvme && echo "flag: $(fio_p50_us nvme)"; }
setup_case fio-ok
run_case fio-ok fio_then_flag
check fio-ok '[ "$rc" -eq 0 ] && [ ! -e "$case_dir/out/status" ]'
check fio-ok 'grep -q "nvme fio fdatasync p50 ns: 812000" "$case_dir/out/fio-gate.txt"'
check fio-ok 'grep -qx "flag: 812" "$case_dir/stdout"'

setup_case fio-fails
touch "$case_dir/stub/fio-fails"
run_case fio-fails fio_disk pd
expect_fatal fio-fails "fio-pd exit 1"

setup_case fio-no-p50
touch "$case_dir/stub/fio-no-p50"
run_case fio-no-p50 fio_disk nvme overwrite
expect_fatal fio-no-p50 "fio-nvme-overwrite: no fdatasync p50"

setup_case upload-fails
touch "$case_dir/stub/upload-fails"
run_case upload-fails upload
expect_fatal upload-fails "upload: gcloud storage cp failed twice"
check upload-fails '[ "$(grep -c "gcloud storage cp" "$case_dir/stub/log")" -eq 3 ]'
check upload-fails 'grep -q "final upload failed" "$case_dir/stdout"'

setup_case download-fails
touch "$case_dir/stub/curl-fails"
run_case download-fails duckdb_side
expect_fatal download-fails "duckdb-install: download, SHA-256 check"

setup_case sha-mismatch
CASE_SHA=0000000000000000000000000000000000000000000000000000000000000000 \
  run_case sha-mismatch duckdb_side
expect_fatal sha-mismatch "duckdb-install: download, SHA-256 check (expected 0000"
check sha-mismatch '[ ! -e "$case_dir/opt/duckdb" ]'

setup_case load-fails
touch "$case_dir/stub/duck-fails-load"
run_case load-fails duckdb_side
expect_fatal load-fails "duckdb: load exit 1"

setup_case query-fails
echo "AS q2" > "$case_dir/stub/duck-fails-query"
run_case query-fails duckdb_side
expect_fatal query-fails "duckdb: cold"

setup_case no-drop
rm "$case_dir/drop_caches"; mkdir "$case_dir/drop_caches"
run_case no-drop duckdb_side
expect_fatal no-drop "cannot drop the page cache"

setup_case duckdb-ok
run_case duckdb-ok duckdb_side
check duckdb-ok '[ "$rc" -eq 0 ] && [ ! -e "$case_dir/out/status" ] && [ ! -e "$case_dir/out/failures.txt" ]'
check duckdb-ok 'grep -q "duckdb.zip: OK" "$case_dir/out/duckdb-install.txt"'
check duckdb-ok 'grep -q "q1: 0.0100 (5 rounds)" "$case_dir/out/duckdb.txt"'
check duckdb-ok '! grep -q "instances delete" "$case_dir/stub/log"'
# Item 9: each cold query in its own process after its own drop (2 thread counts x 3 queries),
# and all three results equal.
check duckdb-ok '[ "$(grep -c "^== cold threads=[41] q[123]$" "$case_dir/out/duckdb.txt")" -eq 6 ]'
check duckdb-ok '[ "$(grep -c "^sync$" "$case_dir/stub/log")" -eq 6 ]'
check duckdb-ok '[ "$(tr -d "\n" < "$case_dir/drop_caches")" = 3 ]'
check duckdb-ok '[ "$(grep -c "^equal: " "$case_dir/out/crosscheck.txt")" -eq 3 ]'
check duckdb-ok '[ -s "$case_dir/out/analytics-results/q2.duckdb.csv" ]'

setup_case results-differ
printf 'category,sum\n1,10\n2,21\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
run_case results-differ duckdb_side
expect_fatal results-differ "crosscheck: q2 differs from DuckDB's or is missing (exit 1"
check results-differ 'grep -q "only right: 2,21" "$case_dir/out/crosscheck.txt"'

setup_case row-missing
printf 'category,sum\n1,10\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
run_case row-missing duckdb_side
expect_fatal row-missing "crosscheck: q2 differs"

setup_case nexdb-missing
rm "$case_dir/out/analytics-results/q3.nexdb.csv"
run_case nexdb-missing duckdb_side
expect_fatal nexdb-missing "crosscheck: q3 differs from DuckDB's or is missing (exit 2"

setup_case export-fails
touch "$case_dir/stub/duck-fails-results"
run_case export-fails duckdb_side
expect_fatal export-fails "duckdb: results export exit 1"

# The fallback clone passes neither token as a command-line argument (the header comes from a
# file descriptor and the environment).
case_dir=$scratch
check no-token-in-argv '! grep -nE "@github\.com|-H \"Authorization: Bearer" "$script"'
check no-token-in-argv 'grep -q "GIT_CONFIG_VALUE_0=\"Authorization: Basic" "$script"'

# Every suite's dry run exits 0 (the dry run writes nothing).
mapfile -t suites < <(NEXDB_SUITE_DRY=1 NEXDB_STARTUP_LIB=1 bash -c "source '$script'; suite_list")
if [ "${#suites[@]}" -lt 10 ]; then
  echo "gce_startup_test: FAIL suite list: ${suites[*]}" >&2; failed=1
fi
for s in "${suites[@]}"; do
  cases=$((cases + 1))
  if ! NEXDB_SUITE_DRY=1 bash "$script" "$s" > "$scratch/dry-$s.txt" 2>&1; then
    echo "gce_startup_test: FAIL dry run of suite $s" >&2; cat "$scratch/dry-$s.txt" >&2; failed=1
  fi
done

# Item 10: the close suite's three runs take seeds 1, 2 and 3, with distinct output names; the
# half-load run without extra arguments is unchanged.
# shellcheck disable=SC2034 # read by the checks
dry="$scratch/dry-p3-close.txt"
for seed in 1 2 3; do
  for name in eshop-nvme eshop-half-nvme wa-lsm-100; do
    check "seed-$seed" "grep -qE '^$name-s$seed: .* --seed $seed( |\$)' \"\$dry\""
  done
done
check seeds-distinct '[ "$(cut -d: -f1 "$dry" | sort | uniq -d | wc -l)" -eq 0 ]'
check half-unchanged 'grep -qE "^eshop-half-nvme: .*eshop --dir /mnt/nvme/eshop-half --rate <50 % of eshop-nvme ops/s>$" "$scratch/dry-p2.txt"'

if [ "$failed" -ne 0 ]; then
  echo "gce_startup_test: failed" >&2
  exit 1
fi
echo "gce_startup_test: ok ($cases checks, ${#suites[@]} suites dry-run)"
