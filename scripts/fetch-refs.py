#!/usr/bin/env python3
"""Shallow-clone open-source databases used as design references into refs/ (gitignored).
Re-running updates existing clones. See docs/references.md for what to study in each.
A repository that fails to clone is reported and skipped, so one unreachable upstream does not
fail the cloud environment's setup script.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

REPOS = [
    ("postgres", "https://github.com/postgres/postgres.git"),
    ("sqlite", "https://github.com/sqlite/sqlite.git"),
    ("datafusion", "https://github.com/apache/datafusion.git"),
    ("duckdb", "https://github.com/duckdb/duckdb.git"),
    ("leveldb", "https://github.com/google/leveldb.git"),
    ("toydb", "https://github.com/erikgrinaker/toydb.git"),
    ("redb", "https://github.com/cberner/redb.git"),
    ("tigerbeetle", "https://github.com/tigerbeetle/tigerbeetle.git"),
    ("roaring-rs", "https://github.com/RoaringBitmap/roaring-rs.git"),
    ("tikv", "https://github.com/tikv/tikv.git"),
    ("tiflash", "https://github.com/pingcap/tiflash.git"),
    ("rocksdb", "https://github.com/facebook/rocksdb.git"),
    ("arrow-rs", "https://github.com/apache/arrow-rs.git"),
    ("sqlparser-rs", "https://github.com/apache/datafusion-sqlparser-rs.git"),
    ("sqllogictest-rs", "https://github.com/risinglightdb/sqllogictest-rs.git"),
    ("pgwire", "https://github.com/sunng87/pgwire.git"),
    ("clickhouse", "https://github.com/ClickHouse/ClickHouse.git"),
]


def git(*args: str) -> bool:
    try:
        return subprocess.run(["git", *args], check=False).returncode == 0
    except OSError as e:
        print(f"fetch-refs: git: {e}", file=sys.stderr)
        return False


def main() -> int:
    refs = ROOT / "refs"
    refs.mkdir(exist_ok=True)
    failed = []
    for name, url in REPOS:
        d = refs / name
        if (d / ".git").is_dir():
            print(f"updating {name}")
            if not (git("-C", str(d), "fetch", "-q", "--depth", "1", "origin", "HEAD")
                    and git("-C", str(d), "reset", "-q", "--hard", "FETCH_HEAD")):
                failed.append(name)
        else:
            print(f"cloning {name}")
            if not git("clone", "-q", "--depth", "1", url, str(d)):
                shutil.rmtree(d, ignore_errors=True)
                failed.append(name)
    if failed:
        print(f"not fetched: {' '.join(failed)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
