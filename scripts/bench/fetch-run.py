#!/usr/bin/env python3
"""Downloads every file of one bench run directly from GCS (`gs://rizzdb-bench-results/runs/<run>/`)
into DEST (docs/project/bench-gcp.md).

Usage:
  scripts/bench/fetch-run.py RUN [DEST]
    DEST defaults to docs/records/experiments/raw/<run>/ (ignored by git).
  scripts/bench/fetch-run.py --runs OUT
    Writes `{"active": [...], "runs": [...]}` JSON to OUT (used by manifest.py and verify-raw.py).

Environment overrides: RIZZDB_BENCH_PROJECT, RIZZDB_BENCH_ZONE, RIZZDB_BENCH_BUCKET.
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgcs


def main(argv: list[str]) -> int:
    if argv and argv[0] == "--runs":
        if len(argv) < 2 or not argv[1]:
            print("usage: scripts/bench/fetch-run.py --runs OUT", file=sys.stderr)
            return 2
        try:
            benchgcs.fetch_runs(argv[1])
        except benchgcs.FetchError as e:
            print(e, file=sys.stderr)
            return 1
        return 0

    run = argv[0] if argv else ""
    if not benchgcs.RUN_RE.fullmatch(run):
        print(benchgcs.RUN_USAGE, file=sys.stderr)
        return 2
    dest = (
        argv[1]
        if len(argv) > 1 and argv[1]
        else str(benchgcs.ROOT / "docs/records/experiments/raw" / run)
    )
    try:
        files = benchgcs.fetch_run(run, dest)
    except benchgcs.FetchError as e:
        print(e, file=sys.stderr)
        return 1
    except OSError as e:
        print(f"fetch-run: {e}", file=sys.stderr)
        return 1
    print(f"fetch-run: {run}: {len(files)} files into {dest}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
