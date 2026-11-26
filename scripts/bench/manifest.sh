#!/usr/bin/env bash
# Phase 28 (spec, "Raw output"): writes docs/experiments/runs.tsv, the manifest of the bench
# bucket: one line per file, `run<TAB>file<TAB>bytes<TAB>sha256`, sorted, for every run the
# gateway lists (`GET /runs`). Every file is downloaded (scripts/bench/fetch-run.sh, sequential
# requests, one retry) into a temporary directory and hashed there. If any fetch fails the
# script fails and writes nothing. Re-run after every launch, in the commit that adds the
# results document.
#
# Usage: scripts/bench/manifest.sh [OUT]   (default docs/experiments/runs.tsv)
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
gw="${NEXDB_BENCH_GW:-https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app}"
out="${1:-$root/docs/experiments/runs.tsv}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

code=$(curl -s -S -o "$work/runs.json" -w '%{http_code}' "$gw/runs" 2>/dev/null) || code="curl error"
if [ "$code" != 200 ]; then
  sleep 2
  code=$(curl -s -S -o "$work/runs.json" -w '%{http_code}' "$gw/runs" 2>/dev/null) || code="curl error"
fi
case "$code" in
  200) ;;
  401 | 403)
    echo "manifest: $gw/runs: HTTP $code, the gateway refused the key; run on the 'nexdb' environment, whose proxy injects it (docs/bench-gcp.md)" >&2
    exit 1
    ;;
  *)
    echo "manifest: $gw/runs: $code after one retry" >&2
    exit 1
    ;;
esac
names=$(python3 -I -c '
import json, sys
for run in json.load(open(sys.argv[1]))["runs"]:
    print(run)
' "$work/runs.json") || {
  echo "manifest: the run list is not the gateway's JSON" >&2
  exit 1
}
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
    printf '%s\t%s\t%s\t%s\n' "${path%%/*}" "${path#*/}" "$(stat -c %s "$path")" \
      "$(sha256sum "$path" | cut -d' ' -f1)"
  done
) | LC_ALL=C sort >"$work/runs.tsv" || exit 1
mv "$work/runs.tsv" "$out" || exit 1
echo "manifest: ${#runs[@]} runs, $(wc -l <"$out") files into ${out#"$root"/}"
