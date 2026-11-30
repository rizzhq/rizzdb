#!/usr/bin/env bash
# Phase 28 (spec, "Raw output"): writes docs/experiments/runs.tsv, the manifest of the bench
# bucket: one line per file, `run<TAB>file<TAB>bytes<TAB>sha256`, sorted, for every run the
# gateway lists (`GET /runs`). Every file is downloaded (scripts/bench/fetch-run.sh, sequential
# requests, one retry) into a temporary directory and hashed there. If any fetch fails the
# script fails and writes nothing; it also refuses (writes nothing) while `GET /runs` lists an
# active bench VM, before and after the fetches. Every line is checked (four non-empty fields)
# before the manifest replaces OUT. Re-run after every launch, in the commit that adds the
# results document.
#
# Usage: scripts/bench/manifest.sh [OUT]   (default docs/experiments/runs.tsv)
#   RIZZDB_BENCH_GW overrides the gateway URL (read by fetch-run.sh).
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${1:-$root/docs/experiments/runs.tsv}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# run_list OUT: the gateway's run list into OUT, its runs printed one per line; exits (nothing
# written) if the request fails, the JSON is not the gateway's, or a bench VM is active (any
# instance not TERMINATED, the gateway's own rule for "active"): a run may still be writing.
run_list() {
  local status
  "$root/scripts/bench/fetch-run.sh" --runs "$1" || exit 1
  python3 -I -c '
import json, sys
body = json.load(open(sys.argv[1]))
active = [a for a in body["active"] if a["status"] != "TERMINATED"]
if active:
    for a in active:
        print("manifest: VM %s (%s, run %s) is active" % (a["name"], a["status"], a["run"]),
              file=sys.stderr)
    sys.exit(3)
for run in body["runs"]:
    print(run)
' "$1"
  status=$?
  case "$status" in
    0) ;;
    3)
      echo "manifest: refused while a bench VM is active; nothing written" >&2
      exit 1
      ;;
    *)
      echo "manifest: the run list is not the gateway's JSON" >&2
      exit 1
      ;;
  esac
}
names=$(run_list "$work/runs.json") || exit 1
runs=()
if [ -n "$names" ]; then
  mapfile -t runs <<<"$names"
fi
if [ "${#runs[@]}" -eq 0 ]; then
  echo "manifest: the gateway lists no runs" >&2
  exit 1
fi

for run in "${runs[@]}"; do
  if ! "$root/scripts/bench/fetch-run.sh" "$run" "$work/runs/$run" >/dev/null; then
    echo "manifest: fetching run $run failed; nothing written" >&2
    exit 1
  fi
done

(
  cd "$work/runs" || exit 1
  find . -type f -print0 | while IFS= read -r -d '' path; do
    path="${path#./}"
    bytes=$(stat -c %s -- "$path") || exit 1
    sum=$(sha256sum -- "$path") || exit 1
    printf '%s\t%s\t%s\t%s\n' "${path%%/*}" "${path#*/}" "$bytes" "${sum%% *}"
  done
) | LC_ALL=C sort >"$work/runs.tsv" || {
  echo "manifest: listing or hashing the downloaded files failed; nothing written" >&2
  exit 1
}
# Every line: four non-empty fields, the bytes a number, the hash 64 hex digits.
bad=$(awk -F '\t' 'NF != 4 || $1 == "" || $2 == "" || $3 !~ /^[0-9]+$/ ||
  length($4) != 64 || $4 ~ /[^0-9a-f]/ { print NR ": " $0 }' "$work/runs.tsv") || exit 1
if [ -n "$bad" ] || [ ! -s "$work/runs.tsv" ]; then
  echo "manifest: malformed manifest lines (or none); nothing written:" >&2
  echo "$bad" >&2
  exit 1
fi
# A VM started while the files were fetched may be writing a run: check again, and that the run
# list is unchanged.
names_after=$(run_list "$work/runs-after.json") || exit 1
if [ "$names_after" != "$names" ]; then
  echo "manifest: the gateway's run list changed while fetching; nothing written" >&2
  exit 1
fi
mv "$work/runs.tsv" "$out" || exit 1
echo "manifest: ${#runs[@]} runs, $(wc -l <"$out") files into ${out#"$root"/}"
