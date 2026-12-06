#!/usr/bin/env python3
"""Run the full issue-close verification matrix from AGENTS.md in one command.

Usage:
    scripts/check-closeout.py [--fast] [--dry-run]

`--fast` skips the two alternate-mode workspace test runs (`RIZZDB_LSM_TINY=1` and
`RIZZDB_STORAGE=column`), which are the slowest steps and also run in CI's nightly workflow.
`--dry-run` prints the commands without executing them.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

PER_CRATE = (
    "rizzdb-base",
    "rizzdb-index",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-txn",
    "rizzdb-model",
)


def steps(fast: bool) -> list[tuple[str, list[str], dict[str, str]]]:
    """Return `(label, argv, extra_env)` tuples for the closeout verification matrix."""
    plan: list[tuple[str, list[str], dict[str, str]]] = [
        ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
        ("clippy (all targets)", ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"], {}),
        ("clippy (lib/bins)", ["cargo", "clippy", "--workspace", "--lib", "--bins", "--", "-D", "warnings"], {}),
        ("clippy (release)", ["cargo", "clippy", "--workspace", "--all-targets", "--release", "--", "-D", "warnings"], {}),
        ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("rustdoc (default)", ["cargo", "doc", "--workspace", "--no-deps"], {"RUSTDOCFLAGS": "-D warnings"}),
        (
            "rustdoc (all features)",
            ["cargo", "doc", "--workspace", "--no-deps", "--all-features"],
            {"RUSTDOCFLAGS": "-D warnings"},
        ),
        ("doctests", ["cargo", "test", "--doc", "--workspace"], {}),
        ("nextest (workspace)", ["cargo", "nextest", "run", "--workspace"], {}),
        (
            "nextest (release differentials)",
            ["cargo", "nextest", "run", "--workspace", "--release", "--profile", "differentials"],
            {},
        ),
        (
            "loom tests",
            [
                "cargo",
                "test",
                "-p",
                "rizzdb-txn",
                "-p",
                "rizzdb-lsm",
                "-p",
                "rizzdb-index",
                "--release",
                "--lib",
                "loom_",
            ],
            {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"},
        ),
        ("check-bench-plain", [sys.executable, "scripts/check-bench-plain.py"], {}),
    ]
    for crate in PER_CRATE:
        plan.append((f"cargo check -p {crate}", ["cargo", "check", "-p", crate, "--all-targets"], {}))
    if not fast:
        plan.append(("nextest (RIZZDB_LSM_TINY=1)", ["cargo", "nextest", "run", "--workspace"], {"RIZZDB_LSM_TINY": "1"}))
        plan.append(
            ("nextest (RIZZDB_STORAGE=column)", ["cargo", "nextest", "run", "--workspace"], {"RIZZDB_STORAGE": "column"})
        )
    return plan


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--fast", action="store_true", help="skip RIZZDB_LSM_TINY and RIZZDB_STORAGE=column runs")
    parser.add_argument("--dry-run", action="store_true", help="print commands without executing them")
    args = parser.parse_args(argv)

    total_start = time.monotonic()
    for label, cmd, extra_env in steps(args.fast):
        prefix = " ".join(f"{k}={v!r}" for k, v in extra_env.items())
        shown = f"{prefix} {' '.join(cmd)}".strip()
        print(f"==> {label}: {shown}", flush=True)
        if args.dry_run:
            continue
        env = os.environ.copy()
        env.update(extra_env)
        t0 = time.monotonic()
        res = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
        elapsed = time.monotonic() - t0
        if res.returncode != 0:
            print(f"FAILED: {label} (exit {res.returncode}, {elapsed:.1f}s)", file=sys.stderr)
            return res.returncode
        print(f"OK: {label} ({elapsed:.1f}s)", flush=True)

    print(f"All closeout checks passed in {time.monotonic() - total_start:.1f}s.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
