#!/usr/bin/env python3
"""Compares every file under docs/records/experiments/raw/<run>/ with the bench GCS bucket's copy
by SHA-256 (downloaded directly from GCS via benchgcs.py into a temporary directory).

Prints counts `compared`, `equal`, `different`, `absent` and each non-equal file, exiting non-zero
unless every file is equal and at least one was compared.

Usage: scripts/bench/verify-raw.py [LIST]
  LIST, if given, receives one line per compared file: `status<TAB>path<TAB>bytes`.
Environment overrides: RIZZDB_BENCH_PROJECT, RIZZDB_BENCH_ZONE, RIZZDB_BENCH_BUCKET.
"""

from __future__ import annotations

import hashlib
import json
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgcs

ROOT = benchgcs.ROOT


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def files_under(d: Path) -> list[Path]:
    return sorted(p for p in d.rglob("*") if p.is_file() and not p.is_symlink())


def verify(raw: Path, work: Path, list_path: str) -> int:
    """Compares `raw` with the bucket; returns the exit status."""
    shown = raw.relative_to(ROOT) if raw.is_relative_to(ROOT) else raw
    if not raw.is_dir():
        print(f"verify-raw: {shown} does not exist", file=sys.stderr)
        return 1
    try:
        benchgcs.fetch_runs(work / "runs.json")
    except benchgcs.FetchError as e:
        print(e, file=sys.stderr)
        return 1
    try:
        bucket_runs = set(json.loads((work / "runs.json").read_text(encoding="utf-8"))["runs"])
    except (ValueError, KeyError, TypeError, OSError):
        print("verify-raw: the run list is not valid bench JSON", file=sys.stderr)
        return 1

    counts = {"equal": 0, "different": 0, "absent": 0}
    compared = 0
    with open(list_path, "w", encoding="utf-8") as lst:

        def record(status: str, rel: str, size: int, note: str = "") -> None:
            nonlocal compared
            compared += 1
            counts[status] += 1
            lst.write(f"{status}\t{rel}\t{size}\n")
            if status != "equal":
                print(f"{status}: {rel} ({size} bytes{note})")

        local_runs = sorted(p for p in raw.iterdir() if p.is_dir() and not p.is_symlink())
        for d in local_runs:
            run = d.name
            if run in bucket_runs:
                try:
                    benchgcs.fetch_run(run, work / "runs" / run)
                except (benchgcs.FetchError, OSError) as e:
                    print(e, file=sys.stderr)
                    print(f"verify-raw: fetching run {run} failed; stopped", file=sys.stderr)
                    return 1
            for path in files_under(d):
                rel = path.relative_to(raw).as_posix()
                copy = work / "runs" / rel
                size = path.stat().st_size
                if not copy.is_file():
                    record("absent", rel, size)
                elif sha256(path) == sha256(copy):
                    record("equal", rel, size)
                else:
                    record("different", rel, size)
        for path in sorted(p for p in raw.iterdir() if p.is_file() and not p.is_symlink()):
            record("absent", path.name, path.stat().st_size, ", outside any run directory")

    print(f"compared {compared}")
    print(f"equal {counts['equal']}")
    print(f"different {counts['different']}")
    print(f"absent {counts['absent']}")
    if compared == 0:
        print(f"verify-raw: no file under {shown} was compared", file=sys.stderr)
        return 1
    return 0 if counts["equal"] == compared else 1


def main(argv: list[str]) -> int:
    list_path = argv[0] if argv and argv[0] else "/dev/null"
    raw = ROOT / "docs" / "records" / "experiments" / "raw"
    with tempfile.TemporaryDirectory() as work:
        return verify(raw, Path(work), list_path)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
