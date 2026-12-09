#!/usr/bin/env python3
"""Run the pre-push or full issue-close verification matrix from AGENTS.md in one command.

Usage:
    scripts/check-closeout.py [--pre-push | --fast | --differentials] [--dry-run]

`--pre-push` runs the fast local pre-push gate (`fmt`, `clippy --all-targets`, cached
`xtask check-disallowed`, `records check`, and scoped `--profile ci` tests excluding
`rizzdb-bench`); CI `fast` additionally checks `--lib --bins`, `cargo doc`, uncached `xtask`,
and `frontend`.
`--fast` runs the full closeout matrix except the two alternate-mode workspace test runs
(`RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`), which also run in CI's nightly workflow.
`--differentials` runs only the release differentials command, dynamically scoped to the exact
crates and test binaries selected by `[profile.differentials]` in `.config/nextest.toml`.
`--dry-run` prints the commands without executing them.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NEXTEST_CONFIG = ROOT / ".config" / "nextest.toml"

PER_CRATE = (
    "rizzdb-base",
    "rizzdb-index",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-txn",
    "rizzdb-model",
    "rizzdb-otel",
    "rizzdb-demo-shop",
)

CI_NEXTEST_CMD = [
    "cargo",
    "nextest",
    "run",
    "--workspace",
    "--exclude",
    "rizzdb-bench",
    "--profile",
    "ci",
]


def differentials_targets(config_path: Path = NEXTEST_CONFIG) -> tuple[list[str], bool, list[str]]:
    """Parse `[profile.differentials]` from `.config/nextest.toml`.

    Returns `(packages, include_lib, test_targets)`, sorted and deduplicated, so `cargo nextest`
    compiles only the exact test binaries selected by the `differentials` profile.
    """
    text = config_path.read_text(encoding="utf-8")
    marker = "[profile.differentials]"
    if marker not in text:
        raise ValueError(f"{marker} not found in {config_path}")
    section = text.split(marker, 1)[1]
    next_header = re.search(r"^\[", section, re.MULTILINE)
    if next_header is not None:
        section = section[: next_header.start()]

    packages: set[str] = set()
    include_lib = False
    tests: set[str] = set()
    for match in re.finditer(r"binary_id\(([^)]+)\)", section):
        bid = match.group(1).strip()
        if "::" in bid:
            pkg, test_name = bid.split("::", 1)
            packages.add(pkg)
            tests.add(test_name)
        else:
            packages.add(bid)
            include_lib = True
    if not packages:
        raise ValueError(f"no binary_id(...) entries found under {marker} in {config_path}")
    return sorted(packages), include_lib, sorted(tests)


def differentials_cmd(config_path: Path = NEXTEST_CONFIG) -> list[str]:
    """Build the scoped `cargo nextest run --release --profile differentials` command."""
    packages, include_lib, tests = differentials_targets(config_path)
    cmd = ["cargo", "nextest", "run"]
    for pkg in packages:
        cmd.extend(["-p", pkg])
    if include_lib:
        cmd.append("--lib")
    for test_name in tests:
        cmd.extend(["--test", test_name])
    cmd.extend(["--release", "--profile", "differentials"])
    return cmd


def steps(
    fast: bool,
    differentials_only: bool = False,
    pre_push: bool = False,
) -> list[tuple[str, list[str], dict[str, str]]]:
    """Return `(label, argv, extra_env)` tuples for the verification matrix."""
    if pre_push:
        return [
            ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
            (
                "clippy (all targets)",
                ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
                {},
            ),
            ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {}),
            ("records check", [sys.executable, "scripts/records.py", "check"], {}),
            ("nextest (ci)", list(CI_NEXTEST_CMD), {}),
        ]

    diff_step = ("nextest (release differentials)", differentials_cmd(), {})
    if differentials_only:
        return [diff_step]

    plan: list[tuple[str, list[str], dict[str, str]]] = [
        ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
        (
            "clippy (all targets)",
            ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
            {},
        ),
        (
            "clippy (lib/bins)",
            ["cargo", "clippy", "--workspace", "--lib", "--bins", "--", "-D", "warnings"],
            {},
        ),
        (
            "clippy (release)",
            ["cargo", "clippy", "--workspace", "--all-targets", "--release", "--", "-D", "warnings"],
            {},
        ),
        ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {"XTASK_NO_CACHE": "1"}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("rustdoc (default)", ["cargo", "doc", "--workspace", "--no-deps"], {"RUSTDOCFLAGS": "-D warnings"}),
        (
            "rustdoc (all features)",
            ["cargo", "doc", "--workspace", "--no-deps", "--all-features"],
            {"RUSTDOCFLAGS": "-D warnings"},
        ),
        ("doctests", ["cargo", "test", "--doc", "--workspace"], {}),
        ("nextest (workspace)", ["cargo", "nextest", "run", "--workspace"], {}),
        diff_step,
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
        (
            "cargo check -p rizzdb --no-default-features",
            ["cargo", "check", "-p", "rizzdb", "--no-default-features", "--all-targets"],
            {},
        ),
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
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--pre-push",
        action="store_true",
        help="run the fast local pre-push gate (fmt, clippy, cached xtask, records, scoped ci nextest)",
    )
    mode.add_argument("--fast", action="store_true", help="skip RIZZDB_LSM_TINY and RIZZDB_STORAGE=column runs")
    mode.add_argument(
        "--differentials",
        action="store_true",
        help="run only the scoped release differentials step",
    )
    parser.add_argument("--dry-run", action="store_true", help="print commands without executing them")
    args = parser.parse_args(argv)

    total_start = time.monotonic()
    for label, cmd, extra_env in steps(
        args.fast,
        differentials_only=args.differentials,
        pre_push=args.pre_push,
    ):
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
