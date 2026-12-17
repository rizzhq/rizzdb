#!/usr/bin/env python3
"""Verify the plain benchmark measurement build (`rizzdb-bench` without `verify` / `testing`).

Builds `rizzdb-bench` with no optional features and runs each measurement command from
`SUITES["p2"]` (`scripts/bench/gce_startup.py`) at minimal scale, failing unless each exits 0
and prints `testing: off`.

The binaries go to their own target directory (`target/bench-plain`): a workspace test
build writes `rizzdb-experiment` with `verify` into `target/debug`.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def main() -> int:
    target = ROOT / "target" / "bench-plain"
    try:
        built = (
            subprocess.run(
                ["cargo", "build", "-q", "-p", "rizzdb-bench"],
                cwd=ROOT,
                env={**os.environ, "CARGO_TARGET_DIR": str(target)},
                check=False,
            ).returncode
            == 0
        )
    except OSError:
        built = False
    if not built:
        print(
            "check-bench-plain: cargo build -p rizzdb-bench (no features) failed", file=sys.stderr
        )
        return 1
    binaries = target / "debug"
    scratch = Path(
        tempfile.mkdtemp(prefix="check-bench-plain.", dir=os.environ.get("TMPDIR") or "/tmp")
    )
    try:
        return run_checks(binaries, scratch)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def run_checks(binaries: Path, scratch: Path) -> int:
    failed = False
    runs = 0

    def scratch_dir(name: str) -> str:
        d = scratch / name
        d.mkdir(parents=True, exist_ok=True)
        return str(d)

    def check(name: str, *cmd: str) -> None:
        """Runs `cmd`, which must exit 0 and print `testing: off`."""
        nonlocal failed, runs
        runs += 1
        out = scratch / f"{name}.txt"
        try:
            with open(out, "wb") as f:
                status = subprocess.run(
                    cmd, stdout=f, stderr=subprocess.STDOUT, check=False
                ).returncode
        except OSError as e:
            out.write_text(str(e) + "\n", encoding="utf-8")
            status = 127
        lines = out.read_text(encoding="utf-8", errors="replace").splitlines()
        if status != 0:
            print(f"check-bench-plain: {name} exited {status}:", file=sys.stderr)
            print("\n".join(lines[-20:]), file=sys.stderr)
            failed = True
        elif "testing: off" not in lines:
            print(f"check-bench-plain: {name} did not print 'testing: off':", file=sys.stderr)
            print("\n".join(lines[:5]), file=sys.stderr)
            failed = True
        else:
            print(f"check-bench-plain: {name} ok")

    exp = str(binaries / "rizzdb-experiment")
    mem = str(binaries / "rizzdb-memory")
    check(
        "commit-disk",
        exp,
        "commit-disk",
        "--dir",
        scratch_dir("commit-disk"),
        "--seconds",
        "1",
        "--paced-seconds",
        "1",
    )
    check(
        "commit-disk-prealloc",
        exp,
        "commit-disk",
        "--dir",
        scratch_dir("commit-disk-prealloc"),
        "--preallocate",
        "--seconds",
        "1",
        "--paced-seconds",
        "1",
    )
    check(
        "eshop", exp, "eshop", "--dir", scratch_dir("eshop"), "--products", "1000", "--seconds", "1"
    )
    check(
        "eshop-half",
        exp,
        "eshop",
        "--dir",
        scratch_dir("eshop-half"),
        "--products",
        "1000",
        "--seconds",
        "1",
        "--rate",
        "100",
    )
    check(
        "eshop-analytics",
        exp,
        "eshop-analytics",
        "--dir",
        scratch_dir("analytics"),
        "--lines",
        "1000",
        "--csv",
        str(scratch / "lines.csv"),
    )
    check("latency-reference", exp, "latency", "--seconds", "1", "--rows", "1000")
    check(
        "latency-lsm",
        exp,
        "latency",
        "--seconds",
        "1",
        "--rows",
        "1000",
        "--storage",
        "lsm",
        "--representations",
        "index",
    )
    check("recovery-lsm", exp, "recovery", "--storage", "lsm", "--rows", "1000")
    check("recovery-column", exp, "recovery", "--storage", "column", "--rows", "1000")
    check(
        "ltm-lsm",
        mem,
        "larger-than-memory",
        "--dir",
        scratch_dir("ltm-lsm"),
        "--budget-mib",
        "1",
        "--seconds",
        "1",
        "--representations",
        "--ordered",
    )
    check(
        "ltm-column",
        mem,
        "larger-than-memory",
        "--dir",
        scratch_dir("ltm-column"),
        "--budget-mib",
        "1",
        "--seconds",
        "1",
        "--storage",
        "column",
        "--ordered",
    )
    check(
        "oltp-embedded",
        exp,
        "oltp-embedded",
        "--dir",
        scratch_dir("oltp-embedded"),
        "--rows",
        "300",
        "--reads",
        "100",
        "--scans",
        "20",
        "--sync-ops",
        "20",
        "--async-ops",
        "50",
        "--storage",
        "lsm",
    )
    check(
        "events-cohort",
        exp,
        "events-cohort",
        "--dir",
        scratch_dir("events-cohort"),
        "--users",
        "200",
        "--cohorts",
        "4",
        "--window",
        "4",
        "--batch",
        "100",
        "--reps",
        "20",
        "--storage",
        "lsm",
    )

    if failed:
        return 1
    print(f"check-bench-plain: ok ({runs} commands, testing: off)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
