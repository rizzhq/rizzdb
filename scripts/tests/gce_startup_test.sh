#!/usr/bin/env bash
# Self-test of `scripts/bench/gce-startup.sh`'s failure paths with stubbed tools (Phase 30b
# item 12, spec "Test plan": "a dry run of the startup script's failure paths with stubbed
# tools"; the review of items 9-12, rows 2-5, 8-11). Each case sources the startup script's
# functions (RIZZDB_STARTUP_LIB=1) in a subshell, points its paths into a scratch directory,
# puts stubs of `gcloud`, `curl`, `git`, `fio`, `sync`, `time` and `sleep` (and argv-logging
# wrappers of `jq` and `base64`) first on PATH, a fake DuckDB CLI in a zip and a fake
# `rizzdb-experiment`, runs one step, and checks the exit code, `status`, `failures.txt` and
# that the VM delete was called. Nothing leaves the machine: the stubs refuse to run unless
# they are the ones on PATH, and the cases that run commands need the script's paths to be
# variables (no hard-coded /mnt or /usr/bin/time). Then every suite's dry run must exit 0.
# Run by `scripts/check-scripts.sh`; alone: `scripts/tests/gce_startup_test.sh`.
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
if ! grep -q 'RIZZDB_STARTUP_LIB' "$script"; then
  echo "gce_startup_test: $script has no RIZZDB_STARTUP_LIB mode; not sourcing it" >&2
  exit 1
fi
failed=0
cases=0

# ---- stubs ---------------------------------------------------------------------------------

# gcloud: logs its arguments; `storage cp` fails while $STUB_DIR/upload-fails exists, or its
# first N times with N in upload-fails-n.
cat > "$stubs/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "gcloud $*" >> "$STUB_LOG"
if [ "$1 $2" = "storage cp" ]; then
  if [ -e "$STUB_DIR/upload-fails" ]; then
    echo "ERROR: (gcloud.storage.cp) stubbed failure" >&2; exit 1
  fi
  if [ -e "$STUB_DIR/upload-fails-n" ]; then
    n=$(cat "$STUB_DIR/upload-fails-n"); k=$(cat "$STUB_DIR/upload-count" 2>/dev/null || echo 0)
    echo $((k + 1)) > "$STUB_DIR/upload-count"
    if [ "$k" -lt "$n" ]; then echo "ERROR: (gcloud.storage.cp) stubbed failure $k" >&2; exit 1; fi
  fi
fi
exit 0
EOF
# curl: the metadata server's answers (a token, the boot image, a name for anything else),
# Secret Manager's (the GitHub token, only for a Bearer header read from a file, `-H @FILE`,
# whose text goes to $STUB_DIR/headers), else "downloads" $STUB_DIR/duckdb.zip to the -o file
# (the URL to $STUB_DIR/urls); fails while curl-fails exists. Each argv also goes to $ARGV_LOG.
cat > "$stubs/curl" <<'EOF'
#!/usr/bin/env bash
echo "curl $*" >> "$STUB_LOG"
echo "curl $*" >> "${ARGV_LOG:-/dev/null}"
[ -e "$STUB_DIR/curl-fails" ] && { echo "curl: (22) stubbed 404" >&2; exit 22; }
out= url= hdr=
while [ $# -gt 0 ]; do
  case $1 in
    -o) out=$2; shift ;;
    -H) case $2 in @*) hdr=$(cat "${2#@}"); echo "$hdr" >> "$STUB_DIR/headers" ;; esac; shift ;;
    http*) url=$1 ;;
  esac
  shift
done
case $url in
  */instance/service-accounts/default/token) echo '{"access_token": "tok-SEKRET-1"}'; exit 0 ;;
  */instance/image) echo "projects/debian-cloud/global/images/debian-12-bookworm-v20261120"; exit 0 ;;
  */computeMetadata/v1/*) echo "md-${url##*/}"; exit 0 ;;
  https://secretmanager.googleapis.com/*)
    [ "$hdr" = "Authorization: Bearer tok-SEKRET-1" ] || { echo "curl: (22) 401" >&2; exit 22; }
    printf '{"payload": {"data": "%s"}}\n' "$(printf gh-SEKRET-2 | base64 -w0)"; exit 0 ;;
esac
echo "$url" >> "$STUB_DIR/urls"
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
# time -v [-o FILE] CMD...: runs CMD; with -o, writes a resource line to FILE.
cat > "$stubs/time" <<'EOF'
#!/usr/bin/env bash
o=
[ "$1" = -v ] && shift
if [ "$1" = -o ]; then o=$2; shift 2; fi
"$@"; rc=$?
[ -z "$o" ] || echo "Maximum resident set size (kbytes): 1" > "$o"
exit "$rc"
EOF
# sleep N: logged, not slept (the upload's backoff).
printf '#!/usr/bin/env bash\necho "sleep $*" >> "$STUB_LOG"\n' > "$stubs/sleep"
# git: logs argv and the GIT_CONFIG_* it got; `clone URL DIR` creates DIR/.git.
cat > "$stubs/git" <<'EOF'
#!/usr/bin/env bash
echo "git $*" >> "$STUB_LOG"
echo "git $*" >> "${ARGV_LOG:-/dev/null}"
echo "${GIT_CONFIG_COUNT:-}|${GIT_CONFIG_KEY_0:-}|${GIT_CONFIG_VALUE_0:-}" >> "$STUB_DIR/git-env"
if [ "$1" = clone ]; then mkdir -p "${!#}/.git"; fi
exit 0
EOF
# jq and base64: log argv, then run the real tool (the tokens pass through them on stdin).
for tool in jq base64; do
  real=$(command -v "$tool")
  printf '#!/usr/bin/env bash\necho "%s $*" >> "${ARGV_LOG:-/dev/null}"\nexec %s "$@"\n' \
    "$tool" "$real" > "$stubs/$tool"
done
chmod +x "$stubs"/*
# A PATH of stubs and argv-logging wrappers only (the clone case): any other command fails.
only="$scratch/only"
mkdir -p "$only"
for tool in curl git gcloud jq base64; do ln -s "$stubs/$tool" "$only/$tool"; done
for tool in bash cat mkdir; do
  real=$(command -v "$tool")
  printf '#!%s\necho "%s $*" >> "${ARGV_LOG:-/dev/null}"\nexec %s "$@"\n' \
    "$(command -v bash)" "$tool" "$real" > "$only/$tool"
  chmod +x "$only/$tool"
done

# The fake DuckDB CLI (inside the zip curl hands out): logs its arguments; prints a timer line
# per query; fails on the load (duck-fails-load), on a query whose text has the word in
# duck-fails-query, on a step of as many SELECTs as duck-fails-rounds holds, or on the export
# (duck-fails-results); prints an error but exits 0 for a step of as many SELECTs as
# duck-error-rounds holds (0: the load and the export); prints nothing for a step of as many
# as duck-empty-rounds holds; writes each `COPY (...) TO 'F'` from
# $STUB_DIR/duckdb-results/<basename F>, or, for a tagged name (q1.duckdb-current.csv) that is
# not there, from the untagged one.
mkdir -p "$scratch/zipsrc"
cat > "$scratch/zipsrc/duckdb" <<'EOF'
#!/usr/bin/env bash
echo "duckdb $*" >> "$STUB_LOG"
input=$(cat)
n=$(grep -c 'SELECT' <<< "$input")
rounds() { [ -e "$STUB_DIR/$1" ] && [ "$(cat "$STUB_DIR/$1")" = "$2" ]; }
if grep -q 'CREATE TABLE' <<< "$input"; then
  [ -e "$STUB_DIR/duck-fails-load" ] && { echo "IO Error: stubbed load failure"; exit 1; }
  rounds duck-error-rounds 0 && { echo "IO Error: stubbed load error, exit 0"; exit 0; }
  echo "loaded"; exit 0
fi
if grep -q '^COPY' <<< "$input"; then
  [ -e "$STUB_DIR/duck-fails-results" ] && { echo "IO Error: stubbed export failure"; exit 1; }
  rounds duck-error-rounds 0 && { echo "IO Error: stubbed export error, exit 0"; exit 0; }
  grep -oE "TO '[^']+'" <<< "$input" | sed -E "s/TO '(.*)'/\1/" | while read -r f; do
    b=$(basename "$f")
    [ -e "$STUB_DIR/duckdb-results/$b" ] || b=$(sed -E 's/\.duckdb-[^.]*\.csv$/.duckdb.csv/' <<< "$b")
    cp "$STUB_DIR/duckdb-results/$b" "$f"
  done
  exit 0
fi
if [ -e "$STUB_DIR/duck-fails-query" ] && grep -q "$(cat "$STUB_DIR/duck-fails-query")" <<< "$input"; then
  echo "Binder Error: stubbed query failure"; exit 1
fi
if rounds duck-fails-rounds "$n"; then
  echo "Run Time (s): real 0.010 user 0.010 sys 0.000"; echo "Out of Memory Error: stubbed"; exit 1
fi
rounds duck-empty-rounds "$n" && exit 0
for _ in $(seq "$n"); do echo "Run Time (s): real 0.010 user 0.010 sys 0.000"; done
if rounds duck-error-rounds "$n"; then echo "Binder Error: stubbed, exit 0"; fi
exit 0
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

# The fake measurement binary: `eshop-analytics` prints its report's cache line (false with
# analytics-no-drop) and exits with the code in analytics-exit (default 0); anything else
# prints its arguments and exits with the code in cmd-exit (default 0).
mkdir -p "$scratch/bin"
cat > "$scratch/bin/rizzdb-experiment" <<'EOF'
#!/usr/bin/env bash
echo "rizzdb-experiment $*" >> "$STUB_LOG"
if [ "$1" = eshop-analytics ]; then
  if [ -e "$STUB_DIR/analytics-no-drop" ]; then echo "    caches_dropped: false,"
  else echo "    caches_dropped: true,"; fi
  exit "$(cat "$STUB_DIR/analytics-exit" 2>/dev/null || echo 0)"
fi
echo "ran: $*"
exit "$(cat "$STUB_DIR/cmd-exit" 2>/dev/null || echo 0)"
EOF
chmod +x "$scratch/bin/rizzdb-experiment"

# ---- one case ------------------------------------------------------------------------------

# setup_case NAME: a fresh case directory with the analytics inputs and RizzDB's results.
setup_case() {
  case_dir="$scratch/case-$1"
  rm -rf "$case_dir"
  mkdir -p "$case_dir/out/analytics-results" "$case_dir/mnt/nvme/analytics" "$case_dir/opt" \
    "$case_dir/stub/duckdb-results" "$case_dir/mnt/pd"
  cp "$scratch/duckdb.zip" "$case_dir/stub/duckdb.zip"
  : > "$case_dir/stub/log"
  : > "$case_dir/drop_caches"
  local a=$case_dir/mnt/nvme/analytics
  printf 'CREATE TABLE order_lines AS SELECT 1;\nCHECKPOINT;\n' > "$a/duckdb-load.sql"
  printf 'SELECT 1 AS q1;\nSELECT 2 AS q2;\nSELECT 3 AS q3;\n' > "$a/duckdb-queries.sql"
  local q
  for q in 1 2 3; do
    printf "COPY (SELECT %s) TO '%s/q%s.duckdb.csv' (HEADER, DELIMITER ',');\n" \
      "$q" "$case_dir/out/analytics-results" "$q" >> "$a/duckdb-results.sql"
  done
  printf 'sum\n42\n' > "$case_dir/out/analytics-results/q1.rizzdb.csv"
  printf 'category,sum\n1,10\n2,20\n' > "$case_dir/out/analytics-results/q2.rizzdb.csv"
  printf 'category,sum\n2,5\n' > "$case_dir/out/analytics-results/q3.rizzdb.csv"
  printf 'sum\n42\n' > "$case_dir/stub/duckdb-results/q1.duckdb.csv"
  # DuckDB's group order differs; the comparison sorts (the queries have no ORDER BY).
  printf 'category,sum\n2,20\n1,10\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
  printf 'category,sum\n2,5\n' > "$case_dir/stub/duckdb-results/q3.duckdb.csv"
  printf 'checks: [\n    1,\n    2,\n    3,\n],\n' > "$case_dir/out/eshop-analytics.txt"
}

# The script's paths must be variables before any case runs a measured command here: a
# hard-coded /mnt or /usr/bin/time would write to this machine (review row 11).
hardcoded=$(grep -nE '/mnt/|/mnt$|/usr/bin/time' "$script" | grep -vE '^[0-9]+:\s*#|^[0-9]+:(MNT=/mnt|TIME=/usr/bin/time)$')

# run_case NAME STEP...: runs STEP in a subshell with the startup script's functions; sets rc
# (read by the checks).
run_case() {
  shift
  (
    export STUB_LOG="$case_dir/stub/log" STUB_DIR="$case_dir/stub"
    PATH="${CASE_PATH:-$stubs:$PATH}"
    local_stubs=${CASE_PATH:-$stubs}
    if [ "$(command -v gcloud)" != "$local_stubs/gcloud" ] || [ "$(command -v curl)" != "$local_stubs/curl" ] \
      || [ "$(command -v git)" != "$local_stubs/git" ]; then
      echo "gce_startup_test: the stubs are not first on PATH" >&2; exit 99
    fi
    # shellcheck disable=SC1090,SC1091 # the script under test, sourced for its functions
    RIZZDB_STARTUP_LIB=1 source "$script"
    # Assigned here, after the script's own values (shellcheck cannot see the use).
    # shellcheck disable=SC2034,SC2030
    {
      OUT=$case_dir/out MNT=$case_dir/mnt NVME=$case_dir/mnt/nvme PD=$case_dir/mnt/pd
      DUCKDB_DIR=$case_dir/opt DROP_CACHES=$case_dir/drop_caches TIME=$stubs/time
      SLEEP=$stubs/sleep COMPARE=$root/scripts/bench/compare-results.py
      DUCKDB_SHA256=${CASE_SHA:-$zip_sha} DUCKDB_CURRENT_SHA256=${CASE_SHA_CURRENT:-$zip_sha}
      BIN=$scratch/bin VBIN=$scratch/bin REPO=$case_dir/repo
      BUCKET=test-bucket RUN=test-run NAME=test-vm ZONE=test-zone PROJECT=test-project
      COMMIT=test-commit SUITE=test-suite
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
    echo "--- stdout" >&2; cat "$case_dir/stdout" >&2 2>/dev/null
    echo "--- failures.txt" >&2; cat "$case_dir/out/failures.txt" >&2 2>/dev/null
    failed=1
  fi
}

# expect_fatal NAME NEEDLE: the step failed the run: exit 1, status `failed`, NEEDLE in
# failures.txt, the status uploaded and the VM deleted.
expect_fatal() {
  check "$1" '[ "$rc" -eq 1 ]'
  check "$1" '[ "$(cat "$case_dir/out/status" 2>/dev/null)" = failed ]'
  check "$1" "grep -qF -- \"$2\" \"\$case_dir/out/failures.txt\""
  check "$1" 'grep -q "gcloud compute instances delete test-vm" "$case_dir/stub/log"'
}

# expect_ok NAME: the step passed: exit 0, no status, no failures.txt, no VM delete.
expect_ok() {
  check "$1" '[ "$rc" -eq 0 ] && [ ! -e "$case_dir/out/status" ] && [ ! -e "$case_dir/out/failures.txt" ]'
  check "$1" '! grep -q "instances delete" "$case_dir/stub/log"'
}

# ---- cases ---------------------------------------------------------------------------------

fio_then_flag() { fio_disk nvme && echo "flag: $(fio_p50_us nvme)"; }
setup_case fio-ok
run_case fio-ok fio_then_flag
check fio-ok '[ "$rc" -eq 0 ] && [ ! -e "$case_dir/out/status" ]'
check fio-ok 'grep -q "nvme fio fdatasync p50 ns: 812000" "$case_dir/out/fio-gate.txt"'
check fio-ok 'grep -qx "flag: 812" "$case_dir/stdout"'
check fio-ok "grep -q -- \"--directory=\$case_dir/mnt/nvme \" \"\$case_dir/stub/log\""

setup_case fio-fails
touch "$case_dir/stub/fio-fails"
run_case fio-fails fio_disk pd
expect_fatal fio-fails "fio-pd exit 1"

setup_case fio-no-p50
touch "$case_dir/stub/fio-no-p50"
run_case fio-no-p50 fio_disk nvme overwrite
expect_fatal fio-no-p50 "fio-nvme-overwrite: no fdatasync p50"

# Review row 9: five attempts, with 5, 10, 20 and 40 s between them, then the run fails.
setup_case upload-fails
touch "$case_dir/stub/upload-fails"
run_case upload-fails upload
expect_fatal upload-fails "upload: gcloud storage cp failed 5 times"
check upload-fails '[ "$(grep -c "gcloud storage cp" "$case_dir/stub/log")" -eq 6 ]'
check upload-fails '[ "$(grep "^sleep" "$case_dir/stub/log" | tr "\n" " ")" = "sleep 5 sleep 10 sleep 20 sleep 40 " ]'
check upload-fails 'grep -q "final upload failed" "$case_dir/stdout"'

setup_case upload-recovers
echo 2 > "$case_dir/stub/upload-fails-n"
run_case upload-recovers upload
expect_ok upload-recovers
check upload-recovers '[ "$(grep -c "gcloud storage cp" "$case_dir/stub/log")" -eq 3 ]'
check upload-recovers '[ "$(grep "^sleep" "$case_dir/stub/log" | tr "\n" " ")" = "sleep 5 sleep 10 " ]'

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
expect_fatal query-fails "duckdb: cold q2 threads=4 exit 1"

setup_case no-drop
rm "$case_dir/drop_caches"; mkdir "$case_dir/drop_caches"
run_case no-drop duckdb_side
expect_fatal no-drop "cannot drop the page cache"

setup_case duckdb-ok
run_case duckdb-ok duckdb_side
expect_ok duckdb-ok
check duckdb-ok 'grep -q "duckdb.zip: OK" "$case_dir/out/duckdb-install.txt"'
check duckdb-ok 'grep -q "q1: 0.0100 (5 rounds)" "$case_dir/out/duckdb.txt"'
check duckdb-ok 'grep -qx "== duckdb v1.1.3 (duckdb-install.txt)" "$case_dir/out/duckdb.txt"'
# Item 9: each cold query in its own process after its own drop (2 thread counts x 3 queries),
# and all three results equal.
check duckdb-ok '[ "$(grep -c "^== cold threads=[41] q[123]$" "$case_dir/out/duckdb.txt")" -eq 6 ]'
check duckdb-ok '[ "$(grep -c "^sync$" "$case_dir/stub/log")" -eq 6 ]'
check duckdb-ok '[ "$(tr -d "\n" < "$case_dir/drop_caches")" = 3 ]'
check duckdb-ok '[ "$(grep -c "^q[123]: equal: " "$case_dir/out/crosscheck.txt")" -eq 3 ]'
check duckdb-ok 'grep -qx "duckdb v1.1.3: compare-results.py --min-rows 1" "$case_dir/out/crosscheck.txt"'
check duckdb-ok '[ -s "$case_dir/out/analytics-results/q2.duckdb.csv" ]'
# Review row 4: every DuckDB process runs with -bail (load, 6 cold, 2 warm, extra, export).
check duckdb-ok '[ "$(grep -c "^duckdb -bail " "$case_dir/stub/log")" -eq 11 ]'
check duckdb-ok '! grep "^duckdb " "$case_dir/stub/log" | grep -v "^duckdb -bail "'
check duckdb-ok 'grep -q "/releases/download/v1.1.3/duckdb_cli-linux-amd64.zip$" "$case_dir/stub/urls"'

# Review row 4: the warm and extra warm steps fail the run; a step whose output lacks a query's
# timer line, or that prints an error but exits 0, fails it too.
setup_case warm-fails
echo 9 > "$case_dir/stub/duck-fails-rounds"
run_case warm-fails duckdb_side
expect_fatal warm-fails "duckdb: warm threads=4 exit 1"

setup_case extra-fails
echo 15 > "$case_dir/stub/duck-fails-rounds"
run_case extra-fails duckdb_side
expect_fatal extra-fails "duckdb: extra warm exit 1"

setup_case cold-empty
echo 1 > "$case_dir/stub/duck-empty-rounds"
run_case cold-empty duckdb_side
expect_fatal cold-empty "duckdb: cold q1 threads=4: 0 Run Time lines, expected 1"

setup_case warm-empty
echo 9 > "$case_dir/stub/duck-empty-rounds"
run_case warm-empty duckdb_side
expect_fatal warm-empty "duckdb: warm threads=4: 0 Run Time lines, expected 9"

setup_case extra-empty
echo 15 > "$case_dir/stub/duck-empty-rounds"
run_case extra-empty duckdb_side
expect_fatal extra-empty "duckdb: extra warm: 0 Run Time lines, expected 15"

setup_case cold-error-exit-0
echo 1 > "$case_dir/stub/duck-error-rounds"
run_case cold-error-exit-0 duckdb_side
expect_fatal cold-error-exit-0 "duckdb: cold q1 threads=4 printed an error"

setup_case warm-error-exit-0
echo 9 > "$case_dir/stub/duck-error-rounds"
run_case warm-error-exit-0 duckdb_side
expect_fatal warm-error-exit-0 "duckdb: warm threads=4 printed an error"

setup_case extra-error-exit-0
echo 15 > "$case_dir/stub/duck-error-rounds"
run_case extra-error-exit-0 duckdb_side
expect_fatal extra-error-exit-0 "duckdb: extra warm printed an error"

setup_case load-error-exit-0
echo 0 > "$case_dir/stub/duck-error-rounds"
run_case load-error-exit-0 duckdb_side
expect_fatal load-error-exit-0 "duckdb: load printed an error"

setup_case results-differ
printf 'category,sum\n1,10\n2,21\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
run_case results-differ duckdb_side
expect_fatal results-differ "crosscheck: q2 differs from DuckDB's or is missing (exit 1"
check results-differ 'grep -q "only right: 2,21" "$case_dir/out/crosscheck.txt"'

setup_case row-missing
printf 'category,sum\n1,10\n' > "$case_dir/stub/duckdb-results/q2.duckdb.csv"
run_case row-missing duckdb_side
expect_fatal row-missing "crosscheck: q2 differs"

# Review row 6: two header-only results fail the cross-check (--min-rows 1).
setup_case both-empty
printf 'sum\n' > "$case_dir/out/analytics-results/q1.rizzdb.csv"
printf 'sum\n' > "$case_dir/stub/duckdb-results/q1.duckdb.csv"
run_case both-empty duckdb_side
expect_fatal both-empty "crosscheck: q1 differs"
check both-empty 'grep -q "too few rows: 0 and 0 (at least 1)" "$case_dir/out/crosscheck.txt"'

setup_case rizzdb-missing
rm "$case_dir/out/analytics-results/q3.rizzdb.csv"
run_case rizzdb-missing duckdb_side
expect_fatal rizzdb-missing "crosscheck: q3 differs from DuckDB's or is missing (exit 2"

setup_case export-fails
touch "$case_dir/stub/duck-fails-results"
run_case export-fails duckdb_side
expect_fatal export-fails "duckdb: results export exit 1"

# Review row 2: the current DuckDB release beside the pinned one, with its own files, its own
# install directory and database, and its own cross-check, which must pass too.
setup_case current-ok
run_case current-ok duckdb_side "" v9.9.9 "$zip_sha" -current
expect_ok current-ok
check current-ok 'grep -q "/releases/download/v9.9.9/duckdb_cli-linux-amd64.zip$" "$case_dir/stub/urls"'
check current-ok 'grep -q "duckdb-current.zip: OK" "$case_dir/out/duckdb-install-current.txt"'
check current-ok '[ -x "$case_dir/opt/duckdb-current.d/duckdb" ] && [ ! -e "$case_dir/opt/duckdb" ]'
check current-ok 'grep -qx "== duckdb v9.9.9 (duckdb-install-current.txt)" "$case_dir/out/duckdb-current.txt"'
check current-ok '[ "$(grep -c "^q[123]: equal: .*q[123]\.duckdb-current\.csv)$" "$case_dir/out/crosscheck-current.txt")" -eq 3 ]'
check current-ok '[ ! -e "$case_dir/out/duckdb.txt" ] && [ ! -e "$case_dir/out/analytics-results/q1.duckdb.csv" ]'
check current-ok 'grep -q "^duckdb -bail $case_dir/mnt/nvme/duck-current.db$" "$case_dir/stub/log"'

setup_case current-differs
printf 'category,sum\n1,10\n2,21\n' > "$case_dir/stub/duckdb-results/q2.duckdb-current.csv"
run_case current-differs duckdb_side "" v9.9.9 "$zip_sha" -current
expect_fatal current-differs "crosscheck-current: q2 differs"

# Defined here, run in run_case's subshell after the script's values were set (SC2031).
# shellcheck disable=SC2031
current_side() { duckdb_side "" "$DUCKDB_CURRENT_VERSION" "$DUCKDB_CURRENT_SHA256" -current; }
setup_case current-sha
CASE_SHA_CURRENT=1111111111111111111111111111111111111111111111111111111111111111 \
  run_case current-sha current_side
expect_fatal current-sha "duckdb-install-current: download, SHA-256 check (expected 1111"

if [ -n "$hardcoded" ]; then
  cases=$((cases + 1)); failed=1
  echo "gce_startup_test: FAIL paths: hard-coded /mnt or /usr/bin/time (the measured-command cases are not run):" >&2
  echo "$hardcoded" >&2
else
  # Review row 11: run_cmd works in the variables' directories, records the exit code and goes on.
  setup_case cmd-ok
  run_case cmd-ok run_cmd probe "$scratch/bin/rizzdb-experiment" probe --x 1
  expect_ok cmd-ok
  check cmd-ok 'grep -qx "ran: probe --x 1" "$case_dir/out/probe.txt"'
  check cmd-ok 'grep -q "^wall_seconds: " "$case_dir/out/probe.time" && grep -q "Maximum resident" "$case_dir/out/probe.time"'
  check cmd-ok '[ -d "$case_dir/mnt/nvme/analytics" ] && [ ! -e "$case_dir/mnt/nvme/commit-disk" ]'

  setup_case cmd-fails
  echo 3 > "$case_dir/stub/cmd-exit"
  run_case cmd-fails run_cmd probe "$scratch/bin/rizzdb-experiment" probe
  check cmd-fails '[ "$rc" -eq 0 ] && [ ! -e "$case_dir/out/status" ]'
  check cmd-fails 'grep -qx "probe exit 3" "$case_dir/out/failures.txt"'

  # Review row 5: a crashed eshop-analytics is reported as such; a run without the page-cache
  # drop fails; with both, the DuckDB side runs (and with RIZZDB_DUCKDB_CURRENT, twice).
  setup_case analytics-crash
  echo 101 > "$case_dir/stub/analytics-exit"
  run_case analytics-crash suite_analytics
  expect_fatal analytics-crash "eshop-analytics exit 101 (eshop-analytics.txt)"
  check analytics-crash '! grep -q "page cache" "$case_dir/out/failures.txt"'

  setup_case analytics-no-drop
  touch "$case_dir/stub/analytics-no-drop"
  run_case analytics-no-drop suite_analytics
  expect_fatal analytics-no-drop "eshop-analytics: the page cache was not dropped before the cold queries"

  setup_case analytics-ok
  run_case analytics-ok suite_analytics
  expect_ok analytics-ok
  check analytics-ok '[ "$(grep -c "^q[123]: equal: " "$case_dir/out/crosscheck.txt")" -eq 3 ]'
  check analytics-ok '[ ! -e "$case_dir/out/crosscheck-current.txt" ]'
  check analytics-ok 'grep -q "$case_dir/mnt/nvme/analytics$" "$case_dir/out/analytics-du.txt"'

  # shellcheck disable=SC2034 # read by suite_analytics
  run_both() { local RIZZDB_DUCKDB_CURRENT=1; suite_analytics; }
  setup_case analytics-both
  run_case analytics-both run_both
  expect_ok analytics-both
  check analytics-both '[ "$(grep -c "^q[123]: equal: " "$case_dir/out/crosscheck.txt")" -eq 3 ]'
  check analytics-both '[ "$(grep -c "^q[123]: equal: " "$case_dir/out/crosscheck-current.txt")" -eq 3 ]'
  check analytics-both 'grep -q "/v1.1.3/" "$case_dir/stub/urls" && grep -q "/v1.5.6/" "$case_dir/stub/urls"'
fi

# Review row 8: the fallback clone, run with a PATH of stubs and argv-logging wrappers only:
# neither token (nor the header made of the GitHub one) is ever a command-line argument; curl
# got the Bearer header from a file, git the Basic header from its environment. A command named
# by an absolute path would bypass PATH: clone_repo names none.
setup_case clone
gh_basic=$(printf 'x-access-token:gh-SEKRET-2' | base64 -w0)
ARGV_LOG=$case_dir/stub/argv CASE_PATH=$only run_case clone clone_repo
check clone "! sed -n '/^clone_repo() {/,/^}/p' \"\$script\" | grep -E '(^|[|;&(]|\\\$\\()[[:space:]]*/(usr|bin|sbin)/'"
check clone '[ "$rc" -eq 0 ] && [ -d "$case_dir/repo/.git" ]'
check clone '! grep -q "command not found" "$case_dir/stdout"'
check clone '[ -s "$case_dir/stub/argv" ] && grep -q "^git clone " "$case_dir/stub/argv" && grep -q "^jq " "$case_dir/stub/argv"'
check clone "! grep -E 'SEKRET|$gh_basic' \"\$case_dir/stub/argv\""
check clone 'grep -qx "Authorization: Bearer tok-SEKRET-1" "$case_dir/stub/headers"'
check clone "grep -qx '1|http.https://github.com/.extraheader|Authorization: Basic $gh_basic' \"\$case_dir/stub/git-env\""
check clone 'grep -q "^git -C $case_dir/repo checkout -q test-commit$" "$case_dir/stub/argv"'

# Review row 10: host.txt records the boot image the VM resolved (not pinned).
setup_case host
run_case host host_info
check host '[ "$rc" -eq 0 ]'
check host 'grep -qx "image: projects/debian-cloud/global/images/debian-12-bookworm-v20261120" "$case_dir/out/host.txt"'
check host 'grep -qx "commit: test-commit" "$case_dir/out/host.txt"'

# Every suite's dry run exits 0 (the dry run writes nothing).
mapfile -t suites < <(RIZZDB_SUITE_DRY=1 RIZZDB_STARTUP_LIB=1 bash -c "source '$script'; suite_list")
if [ "${#suites[@]}" -lt 10 ]; then
  echo "gce_startup_test: FAIL suite list: ${suites[*]}" >&2; failed=1
fi
for s in "${suites[@]}"; do
  cases=$((cases + 1))
  if ! RIZZDB_SUITE_DRY=1 bash "$script" "$s" > "$scratch/dry-$s.txt" 2>&1; then
    echo "gce_startup_test: FAIL dry run of suite $s" >&2; cat "$scratch/dry-$s.txt" >&2; failed=1
  fi
done

# Item 10 and review row 2 (amendment row 114): the close suite's three runs take seeds 1, 2
# and 3, with distinct output names; P2's equal-work runs once, with seed 1; the analytics
# comparison against the pinned and the current DuckDB; the half-load run without extra
# arguments is unchanged.
# shellcheck disable=SC2034 # read by the checks
dry="$scratch/dry-p3-close.txt"
case_dir=$scratch
for seed in 1 2 3; do
  for name in eshop-nvme eshop-half-nvme wa-lsm-100; do
    check "seed-$seed" "grep -qE '^$name-s$seed: .* --seed $seed( |\$)' \"\$dry\""
  done
done
check seeds-distinct '[ "$(cut -d: -f1 "$dry" | sort | uniq -d | wc -l)" -eq 0 ]'
check equal-work-once 'grep -qx "wa-eq-100-s1: /opt/nexdb/target/release/rizzdb-experiment latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100 --commit-rate 100 --seed 1" "$dry"'
check equal-work-once 'grep -qx "wa-eq-s1: /opt/nexdb/target/release/rizzdb-experiment latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100 --seed 1" "$dry"'
check equal-work-once '[ "$(grep -c "^wa-eq" "$dry")" -eq 2 ]'
check equal-work-p2 'grep -qx "wa-eq-100: /opt/nexdb/target/release/rizzdb-experiment latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100 --commit-rate 100" "$scratch/dry-p2-wa.txt"'
check duckdb-pinned-only 'grep -q "^duckdb: v1.1.3 " "$dry" && grep -q "^crosscheck: " "$dry" && ! grep -q "current" "$dry"'
check eshop-seconds '[ "$(grep -c "^eshop.*--seconds 240" "$dry")" -eq 6 ]'
check duckdb-p2-pinned-only '! grep -q "current" "$scratch/dry-p2.txt"'
check half-unchanged 'grep -qE "^eshop-half-nvme: .*eshop --dir /mnt/nvme/eshop-half --rate <50 % of eshop-nvme ops/s>$" "$scratch/dry-p2.txt"'

if [ "$failed" -ne 0 ]; then
  echo "gce_startup_test: failed" >&2
  exit 1
fi
echo "gce_startup_test: ok ($cases checks, ${#suites[@]} suites dry-run)"
