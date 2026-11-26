#!/usr/bin/env bash
# Phase 28 (spec, "Raw output"): downloads every file of one bench run through the gateway
# (`GET /runs/<run>` for the list, `GET /runs/<run>/files/<name>` for each) into DEST. Requests
# are sequential; a failed request is retried once, then the script stops. The gateway needs the
# key the `nexdb` environment's proxy injects (docs/bench-gcp.md); on 401/403 the script says so.
# The gateway answers 404 for any storage error, so a 404 for a listed file is an error.
#
# Usage: scripts/bench/fetch-run.sh RUN [DEST]
#   DEST defaults to docs/experiments/raw/<run>/ (ignored by git).
#   NEXDB_BENCH_GW overrides the gateway URL.
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
gw="${NEXDB_BENCH_GW:-https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app}"
run="${1:-}"
if ! [[ "$run" =~ ^[a-z0-9][a-z0-9-]{0,39}$ ]]; then
  echo "usage: scripts/bench/fetch-run.sh RUN [DEST] (RUN as the gateway names it)" >&2
  exit 2
fi
dest="${2:-$root/docs/experiments/raw/$run}"

# get URL OUT: the body of URL into OUT; one retry; exit on a second failure.
get() {
  local url="$1" out="$2" code attempt
  for attempt in 1 2; do
    code=$(curl -s -S -o "$out" -w '%{http_code}' "$url" 2>/dev/null) || code="curl error"
    case "$code" in
      200) return 0 ;;
      401 | 403)
        echo "fetch-run: $url: HTTP $code, the gateway refused the key; run on the 'nexdb' environment, whose proxy injects it (docs/bench-gcp.md)" >&2
        exit 1
        ;;
    esac
    if [ "$attempt" -eq 1 ]; then
      sleep 2
    fi
  done
  echo "fetch-run: $url: $code after one retry" >&2
  exit 1
}

mkdir -p "$dest" || exit 1
listing="$(mktemp)"
trap 'rm -f "$listing"' EXIT
get "$gw/runs/$run" "$listing"
names=$(python3 -I -c '
import json, sys
for name in json.load(open(sys.argv[1]))["files"]:
    print(name)
' "$listing") || {
  echo "fetch-run: run $run: the listing is not the gateway's JSON" >&2
  exit 1
}
files=()
if [ -n "$names" ]; then
  mapfile -t files <<<"$names"
fi
if [ "${#files[@]}" -eq 0 ]; then
  echo "fetch-run: run $run lists no files" >&2
  exit 1
fi
for name in "${files[@]}"; do
  if ! [[ "$name" =~ ^[A-Za-z0-9._/-]{1,200}$ ]] || [[ "$name" == *..* ]]; then
    echo "fetch-run: run $run lists an unexpected file name: $name" >&2
    exit 1
  fi
  mkdir -p "$(dirname "$dest/$name")" || exit 1
  get "$gw/runs/$run/files/$name" "$dest/$name"
done
echo "fetch-run: $run: ${#files[@]} files into $dest"
