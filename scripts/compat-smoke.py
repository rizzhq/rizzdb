#!/usr/bin/env python3
"""Short PostgreSQL and ORM compatibility smoke for the push gate.

Runs, against a debug `rizzdb-server`, the parts of the nightly `pg-compat` and `orm-compat`
jobs that take seconds and catch what used to reach only nightly (decimal scales in TPC-H,
SQLAlchemy numeric round-trips, portal shapes):

- `scripts/verify-pg-compat.py --suite pg-regress --suite pgwire` against a live PostgreSQL 19;
- `scripts/verify-orm-compat.py --only sqlalchemy-upstream,sqlalchemy-orm,psycopg`.

The TLP/4-way, isolation and SQLsmith suites and the other ORMs stay in `nightly.yml`.

Without `--require`, a missing prerequisite (PostgreSQL 19 binaries, `psycopg`, `sqlalchemy`,
`pytest`, or running as root, which `initdb` refuses) skips the smoke with a message saying
what is missing; push CI passes `--require`, so there it fails instead.
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PG_MAJOR = 19
ORM_SUITES = "sqlalchemy-upstream,sqlalchemy-orm,alembic,psycopg"
SERVER = ROOT / "target" / "debug" / "rizzdb-server"


def pg_bin_dir(explicit: str | None, major: int) -> Path | None:
    """The PostgreSQL binaries' directory: `explicit`, or the Debian/Ubuntu layout for `major`."""
    candidates = [Path(explicit)] if explicit else [Path(f"/usr/lib/postgresql/{major}/bin")]
    for d in candidates:
        if (d / "initdb").is_file() and (d / "postgres").is_file():
            return d
    return None


def missing_prerequisites(pg_bin: Path | None, major: int) -> list[str]:
    """What the smoke needs and this host lacks."""
    missing = []
    if pg_bin is None:
        missing.append(f"PostgreSQL {major} binaries (initdb, postgres)")
    for module in ("psycopg", "sqlalchemy", "alembic", "pytest"):
        if importlib.util.find_spec(module) is None:
            missing.append(f"python module {module}")
    if hasattr(os, "geteuid") and os.geteuid() == 0:
        missing.append("a non-root user (initdb refuses root)")
    return missing


def build_server() -> int:
    """Builds the debug `rizzdb-server` the smoke runs against."""
    return subprocess.run(
        ["cargo", "build", "-p", "rizzdb-server", "--bin", "rizzdb-server"], cwd=ROOT, check=False
    ).returncode


def smoke_commands(server: Path, pg_bin: Path, major: int) -> list[list[str]]:
    """The two verification runs, in order."""
    return [
        [
            sys.executable,
            str(ROOT / "scripts" / "verify-pg-compat.py"),
            "--pg-bin",
            str(pg_bin),
            "--expect-pg-major",
            str(major),
            "--server-bin",
            str(server),
            "--suite",
            "pg-regress",
            "--suite",
            "pgwire",
        ],
        [
            sys.executable,
            str(ROOT / "scripts" / "verify-orm-compat.py"),
            "--server-bin",
            str(server),
            "--only",
            ORM_SUITES,
        ],
    ]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Short pg-compat and orm-compat smoke.")
    ap.add_argument(
        "--require",
        action="store_true",
        help="fail instead of skipping when a prerequisite is missing",
    )
    ap.add_argument(
        "--pg-bin", help=f"PostgreSQL binaries (default: /usr/lib/postgresql/{PG_MAJOR}/bin)"
    )
    ap.add_argument(
        "--expect-pg-major",
        type=int,
        default=PG_MAJOR,
        help=f"PostgreSQL major version (default {PG_MAJOR})",
    )
    ap.add_argument(
        "--server-bin",
        type=Path,
        help="a built rizzdb-server (default: build target/debug/rizzdb-server)",
    )
    args = ap.parse_args(argv)

    pg_bin = pg_bin_dir(args.pg_bin, args.expect_pg_major)
    missing = missing_prerequisites(pg_bin, args.expect_pg_major)
    if missing:
        what = "; ".join(missing)
        if args.require:
            print(f"compat-smoke: missing {what}", file=sys.stderr)
            return 1
        print(f"compat-smoke: SKIPPED, missing {what} (push CI runs it with --require)")
        return 0
    assert pg_bin is not None
    server = args.server_bin
    if server is None:
        if build_server() != 0:
            print("compat-smoke: cargo build -p rizzdb-server failed", file=sys.stderr)
            return 1
        server = SERVER
    for cmd in smoke_commands(server, pg_bin, args.expect_pg_major):
        res = subprocess.run(cmd, cwd=ROOT, check=False)
        if res.returncode != 0:
            print(f"compat-smoke: failed: {' '.join(cmd)}", file=sys.stderr)
            return res.returncode
    print("compat-smoke: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
