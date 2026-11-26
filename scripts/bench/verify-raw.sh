#!/usr/bin/env bash
# Phase 28 (spec, "Raw output"): compares every file under docs/experiments/raw/<run>/ with the
# bench bucket's copy by SHA-256 (downloaded through the gateway by scripts/bench/fetch-run.sh
# into a temporary directory: sequential requests, one retry, then the script stops). Prints the
# counts `compared`, `equal`, `different`, `absent` and each file that is not equal, and exits
# non-zero unless every file is equal. The gateway answers 404 for any storage error, so a file
# is `absent` only when its run's listing does not name it (or the gateway lists no such run).
#
# Usage: scripts/bench/verify-raw.sh [LIST]
#   LIST, if given, receives one line per compared file: `status<TAB>path<TAB>bytes`.
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
gw="${NEXDB_BENCH_GW:-https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app}"
raw="$root/docs/experiments/raw"
list="${1:-/dev/null}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

if [ ! -d "$raw" ]; then
  echo "verify-raw: ${raw#"$root"/} does not exist" >&2
  exit 1
fi
code=$(curl -s -S -o "$work/runs.json" -w '%{http_code}' "$gw/runs" 2>/dev/null) || code="curl error"
if [ "$code" != 200 ]; then
  sleep 2
  code=$(curl -s -S -o "$work/runs.json" -w '%{http_code}' "$gw/runs" 2>/dev/null) || code="curl error"
fi
case "$code" in
  200) ;;
  401 | 403)
    echo "verify-raw: $gw/runs: HTTP $code, the gateway refused the key; run on the 'nexdb' environment, whose proxy injects it (docs/bench-gcp.md)" >&2
    exit 1
    ;;
  *)
    echo "verify-raw: $gw/runs: $code after one retry" >&2
    exit 1
    ;;
esac
bucket_runs=$(python3 -I -c '
import json, sys
for run in json.load(open(sys.argv[1]))["runs"]:
    print(run)
' "$work/runs.json") || {
  echo "verify-raw: the run list is not the gateway's JSON" >&2
  exit 1
}

compared=0 equal=0 different=0 absent=0
: >"$list"
mapfile -d '' local_runs < <(find "$raw" -mindepth 1 -maxdepth 1 -type d -print0 | sort -z)
for dir in "${local_runs[@]}"; do
  run="${dir##*/}"
  if grep -qxF -- "$run" <<<"$bucket_runs"; then
    if ! "$root/scripts/bench/fetch-run.sh" "$run" "$work/runs/$run" >/dev/null; then
      echo "verify-raw: fetching run $run failed; stopped" >&2
      exit 1
    fi
  fi
  while IFS= read -r -d '' path; do
    rel="${path#"$raw"/}"
    bytes=$(stat -c %s "$path")
    copy="$work/runs/$rel"
    compared=$((compared + 1))
    if [ ! -f "$copy" ]; then
      status=absent
      absent=$((absent + 1))
    elif [ "$(sha256sum <"$path")" = "$(sha256sum <"$copy")" ]; then
      status=equal
      equal=$((equal + 1))
    else
      status=different
      different=$((different + 1))
    fi
    printf '%s\t%s\t%s\n' "$status" "$rel" "$bytes" >>"$list"
    if [ "$status" != equal ]; then
      echo "$status: $rel ($bytes bytes)"
    fi
  done < <(find "$dir" -type f -print0 | sort -z)
done
# Files directly under raw/ belong to no run.
while IFS= read -r -d '' path; do
  rel="${path#"$raw"/}"
  bytes=$(stat -c %s "$path")
  compared=$((compared + 1))
  absent=$((absent + 1))
  printf 'absent\t%s\t%s\n' "$rel" "$bytes" >>"$list"
  echo "absent: $rel ($bytes bytes, outside any run directory)"
done < <(find "$raw" -mindepth 1 -maxdepth 1 -type f -print0 | sort -z)

echo "compared $compared"
echo "equal $equal"
echo "different $different"
echo "absent $absent"
[ "$equal" -eq "$compared" ]
