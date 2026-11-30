#!/usr/bin/env bash
# Phase 28 (spec, "Raw output"): downloads every file of one bench run through the gateway
# (`GET /runs/<run>` for the list, `GET /runs/<run>/files/<name>` for each) into DEST. Requests
# are sequential; a failed request is retried once, then the script stops. Each body is written
# to `<file>.part` and moved to its name only on HTTP 200 (removed otherwise), and DEST is
# created only once the listing has been read, so a failure leaves no error body under a
# result's name. The gateway needs the key the `rizzdb` environment's proxy injects
# (docs/bench-gcp.md). A failure message keeps curl's error text and tells apart, as far as the
# status and body show: the egress proxy refusing the connection (CONNECT answered 403/407; not
# retried), the gateway refusing the key (HTTP 401 with its `unauthorized` body), and any other
# 401/403 after the connection was made (status and body start printed, no cause guessed). The
# gateway answers 404 for any storage error, so a 404 for a listed file is an error.
#
# Usage: scripts/bench/fetch-run.sh RUN [DEST]
#   DEST defaults to docs/experiments/raw/<run>/ (ignored by git).
#        scripts/bench/fetch-run.sh --runs OUT
#   writes the gateway's run list (`GET /runs`) to OUT, with the same retry and messages (used
#   by manifest.sh and verify-raw.sh).
#   RIZZDB_BENCH_GW overrides the gateway URL. RIZZDB_BENCH_KEY, if set, is sent as the
#   `X-Bench-Key` header (from a file, never on curl's command line), for callers with no proxy
#   that injects it (the bench workflow, .github/workflows/bench.yml).
set -uo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
gw="${RIZZDB_BENCH_GW:-https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app}"
tmp="$(mktemp -d)" || exit 1
part=""
trap 'rm -rf "$tmp"; if [ -n "$part" ]; then rm -f "$part"; fi' EXIT
auth=()
if [ -n "${RIZZDB_BENCH_KEY:-}" ]; then
  (umask 077 && printf 'X-Bench-Key: %s\n' "$RIZZDB_BENCH_KEY" >"$tmp/key.header") || exit 1
  auth=(-H "@$tmp/key.header")
fi

# body_start FILE: the first 200 bytes of FILE on one line, unprintable bytes as spaces.
body_start() {
  head -c 200 "$1" 2>/dev/null | tr -c '[:print:]' ' '
}

# get URL OUT: the body of URL into OUT (through OUT.part); one retry; exit on a second failure,
# or at once on a refusal (proxy or key).
get() {
  local url="$1" out="$2" codes code connect status attempt why=""
  part="$out.part"
  for attempt in 1 2; do
    codes=$(curl -s -S "${auth[@]}" -o "$part" -w '%{http_code} %{http_connect}' "$url" 2>"$tmp/curl.err")
    status=$?
    read -r code connect <<<"$codes"
    if [ "$status" -eq 0 ] && [ "$code" = 200 ]; then
      mv -f "$part" "$out" || exit 1
      part=""
      return 0
    fi
    if [ "$status" -ne 0 ]; then
      why="curl exit $status: $(tr '\n' ' ' <"$tmp/curl.err")"
      case "$connect" in
        403 | 407)
          rm -f "$part"
          echo "fetch-run: $url: the egress proxy refused the connection (CONNECT answered HTTP $connect), so the request never reached the gateway; this environment's network does not allow its host ($why)" >&2
          exit 1
          ;;
      esac
    else
      why="HTTP $code, body: $(body_start "$part")"
      case "$code" in
        401)
          if grep -q '"error" *: *"unauthorized"' "$part" 2>/dev/null; then
            rm -f "$part"
            echo "fetch-run: $url: the gateway refused the key ($why); run on the 'rizzdb' environment, whose proxy injects it (docs/bench-gcp.md)" >&2
            exit 1
          fi
          ;&
        403)
          rm -f "$part"
          echo "fetch-run: $url: refused after the connection was made, so not by the egress proxy ($why)" >&2
          exit 1
          ;;
      esac
    fi
    rm -f "$part"
    if [ "$attempt" -eq 1 ]; then
      sleep 2
    fi
  done
  part=""
  echo "fetch-run: $url: failed after one retry ($why)" >&2
  exit 1
}

if [ "${1:-}" = --runs ]; then
  if [ -z "${2:-}" ]; then
    echo "usage: scripts/bench/fetch-run.sh --runs OUT" >&2
    exit 2
  fi
  get "$gw/runs" "$2"
  exit 0
fi

run="${1:-}"
if ! [[ "$run" =~ ^[a-z0-9][a-z0-9-]{0,39}$ ]]; then
  echo "usage: scripts/bench/fetch-run.sh RUN [DEST] (RUN as the gateway names it)" >&2
  exit 2
fi
dest="${2:-$root/docs/experiments/raw/$run}"

get "$gw/runs/$run" "$tmp/listing.json"
names=$(python3 -I -c '
import json, sys
for name in json.load(open(sys.argv[1]))["files"]:
    print(name)
' "$tmp/listing.json") || {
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
done
mkdir -p "$dest" || exit 1
for name in "${files[@]}"; do
  mkdir -p "$(dirname "$dest/$name")" || exit 1
  get "$gw/runs/$run/files/$name" "$dest/$name"
done
echo "fetch-run: $run: ${#files[@]} files into $dest"
