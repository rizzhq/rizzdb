#!/usr/bin/env python3
"""Phase 28 (spec, "Raw output"): downloads every file of one bench run through the gateway
(`GET /runs/<run>` for the list, `GET /runs/<run>/files/<name>` for each) into DEST. Requests
are sequential; a failed request is retried once (after 2 s), then the script stops. Each body
is written to `<file>.part` and moved to its name only on HTTP 200 (removed otherwise), and
DEST is created only once the listing has been read, so a failure leaves no error body under a
result's name. The gateway needs the key the `rizzdb` environment's proxy injects
(docs/project/bench-gcp.md). A failure message tells apart, as far as the status and body show: the
egress proxy refusing the connection (CONNECT answered 403/407; not retried), the gateway
refusing the key (HTTP 401 with its `unauthorized` body), and any other 401/403 after the
connection was made (status and body start printed, no cause guessed). The gateway answers 404
for any storage error, so a 404 for a listed file is an error. HTTPS_PROXY and the system CA
bundle are honoured as urllib does by default.

Usage: scripts/bench/fetch-run.py RUN [DEST]
  DEST defaults to docs/records/experiments/raw/<run>/ (ignored by git).
       scripts/bench/fetch-run.py --runs OUT
  writes the gateway's run list (`GET /runs`) to OUT, with the same retry and messages (used
  by manifest.py and verify-raw.py).
  RIZZDB_BENCH_GW overrides the gateway URL. RIZZDB_BENCH_KEY, if set, is sent as the
  `X-Bench-Key` header, for callers with no proxy that injects it (the bench workflow,
  .github/workflows/bench.yml).
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgw


def main(argv: list[str]) -> int:
    if argv and argv[0] == "--runs":
        if len(argv) < 2 or not argv[1]:
            print("usage: scripts/bench/fetch-run.py --runs OUT", file=sys.stderr)
            return 2
        try:
            benchgw.fetch_runs(argv[1])
        except benchgw.FetchError as e:
            print(e, file=sys.stderr)
            return 1
        return 0

    run = argv[0] if argv else ""
    if not benchgw.RUN_RE.fullmatch(run):
        print(benchgw.RUN_USAGE, file=sys.stderr)
        return 2
    dest = (
        argv[1]
        if len(argv) > 1 and argv[1]
        else str(benchgw.ROOT / "docs/records/experiments/raw" / run)
    )
    try:
        files = benchgw.fetch_run(run, dest)
    except benchgw.FetchError as e:
        print(e, file=sys.stderr)
        return 1
    except OSError as e:
        print(f"fetch-run: {e}", file=sys.stderr)
        return 1
    print(f"fetch-run: {run}: {len(files)} files into {dest}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
