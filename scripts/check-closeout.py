#!/usr/bin/env python3
"""Run the pre-push, fast closeout, or full verification matrix from AGENTS.md in one command.

Usage:
    scripts/check-closeout.py [--pre-push | --fast | --differentials] [--from STEP] [--dry-run]

Modes (ordered fail-fast from quickest static/lint checks to heaviest test suites):
- `--pre-push`: fast local pre-push gate: `fmt`, `records check`, cached `xtask`,
  `clippy --all-targets`, and `nextest --exclude rizzdb-bench --profile ci`.
- `--fast`: fast local issue-close gate (dev profile only — no cold `--release` builds):
  `fmt`, `records check`, uncached `xtask`, `clippy --all-targets`, `clippy --lib --bins`,
  `rustdoc (default)`, `cargo check -p rizzdb --no-default-features`, `doctests`, and
  `nextest --profile ci`. Heavy release/per-crate/nightly matrices (`loom`, `check-bench-plain`,
  `clippy --release`, `PER_CRATE`, slow workspace tests, differentials, `lsm-tiny`,
  `storage-column`) stay in the default full closeout and `nightly.yml`.
- default (no mode flag): full local closeout matrix including per-crate checks, `loom`,
  `check-bench-plain`, `rustdoc --all-features`, `clippy --release`, `nextest --workspace`,
  scoped release differentials, `RIZZDB_LSM_TINY=1`, and `RIZZDB_STORAGE=column`.
- `--differentials`: only the scoped release differentials command selected by
  `[profile.differentials]` in `.config/nextest.toml`.

On Linux `x86_64`, when neither `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS` nor `RUSTFLAGS`
is set, the script automatically enables `-C link-arg=-fuse-ld=mold` (or `lld`) if installed.

Use `--from STEP` (case-insensitive substring match against step labels) to resume after fixing a
failure without re-running earlier steps, and `--dry-run` to print the plan without executing it.
"""

from __future__ import annotations

import argparse
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from collections.abc import Callable, Mapping
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NEXTEST_CONFIG = ROOT / ".config" / "nextest.toml"
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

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

Step = tuple[str, list[str], dict[str, str]]


def detect_fast_linker_env(
    base_env: Mapping[str, str],
    extra_env: Mapping[str, str],
    *,
    sys_platform: str | None = None,
    machine: str | None = None,
    which: Callable[[str], str | None] = shutil.which,
) -> tuple[dict[str, str], str | None]:
    """Return `(env_additions, linker_name)` to enable `mold` or `lld` on Linux `x86_64`.

    Leaves `RUSTFLAGS` untouched whenever the caller or step already sets `RUSTFLAGS` or
    `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS`, or on non-Linux/non-`x86_64` hosts.
    """
    plat = sys.platform if sys_platform is None else sys_platform
    arch = platform.machine() if machine is None else machine
    if plat != "linux" or arch != "x86_64":
        return {}, None
    if (
        LINUX_X86_RUSTFLAGS_VAR in base_env
        or LINUX_X86_RUSTFLAGS_VAR in extra_env
        or "RUSTFLAGS" in base_env
        or "RUSTFLAGS" in extra_env
    ):
        return {}, None
    for linker in ("mold", "lld"):
        if which(linker) is not None:
            return {LINUX_X86_RUSTFLAGS_VAR: f"-C link-arg=-fuse-ld={linker}"}, linker
    return {}, None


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
) -> list[Step]:
    """Return `(label, argv, extra_env)` tuples ordered fail-fast for the chosen mode."""
    if pre_push:
        return [
            ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
            ("records check", [sys.executable, "scripts/records.py", "check"], {}),
            ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {}),
            (
                "clippy (all targets)",
                ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
                {},
            ),
            ("nextest (ci)", list(CI_NEXTEST_CMD), {}),
        ]

    diff_step: Step = ("nextest (release differentials)", differentials_cmd(), {})
    if differentials_only:
        return [diff_step]

    # Fail-fast dev-profile prefix shared by `--fast` and full closeout: covers every CI `fast`
    # Rust gate plus `--no-default-features` and doctests without triggering cold `--release`
    # builds.
    plan: list[Step] = [
        ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {"XTASK_NO_CACHE": "1"}),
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
        ("rustdoc (default)", ["cargo", "doc", "--workspace", "--no-deps"], {"RUSTDOCFLAGS": "-D warnings"}),
        (
            "cargo check -p rizzdb --no-default-features",
            ["cargo", "check", "-p", "rizzdb", "--no-default-features", "--all-targets"],
            {},
        ),
        ("doctests", ["cargo", "test", "--doc", "--workspace"], {}),
    ]

    if fast:
        plan.append(("nextest (ci)", list(CI_NEXTEST_CMD), {}))
        return plan

    for crate in PER_CRATE:
        plan.append((f"cargo check -p {crate}", ["cargo", "check", "-p", crate, "--all-targets"], {}))

    plan.extend(
        [
            (
                "rustdoc (all features)",
                ["cargo", "doc", "--workspace", "--no-deps", "--all-features"],
                {"RUSTDOCFLAGS": "-D warnings"},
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
            (
                "clippy (release)",
                ["cargo", "clippy", "--workspace", "--all-targets", "--release", "--", "-D", "warnings"],
                {},
            ),
            ("nextest (workspace)", ["cargo", "nextest", "run", "--workspace"], {}),
            diff_step,
            ("nextest (RIZZDB_LSM_TINY=1)", ["cargo", "nextest", "run", "--workspace"], {"RIZZDB_LSM_TINY": "1"}),
            (
                "nextest (RIZZDB_STORAGE=column)",
                ["cargo", "nextest", "run", "--workspace"],
                {"RIZZDB_STORAGE": "column"},
            ),
        ]
    )
    return plan


def slice_from_step(plan: list[Step], from_step: str | None) -> list[Step]:
    """Slice `plan` starting at the first step whose label matches `from_step` (case-insensitive)."""
    if not from_step:
        return plan
    needle = from_step.lower()
    for i, (label, _, _) in enumerate(plan):
        if needle in label.lower():
            return plan[i:]
    available = ", ".join(label for label, _, _ in plan)
    raise ValueError(f"--from {from_step!r} did not match any step (available: {available})")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--pre-push",
        action="store_true",
        help="run the fast local pre-push gate (fmt, records, cached xtask, clippy, scoped ci nextest)",
    )
    mode.add_argument(
        "--fast",
        action="store_true",
        help="run fast dev-profile local closeout (all CI fast Rust checks + --no-default-features + doctests + ci nextest)",
    )
    mode.add_argument(
        "--differentials",
        action="store_true",
        help="run only the scoped release differentials step",
    )
    parser.add_argument(
        "--from",
        dest="from_step",
        metavar="STEP",
        help="resume from the first step whose label contains STEP (case-insensitive)",
    )
    parser.add_argument("--dry-run", action="store_true", help="print commands without executing them")
    args = parser.parse_args(argv)

    plan = steps(
        args.fast,
        differentials_only=args.differentials,
        pre_push=args.pre_push,
    )
    try:
        plan = slice_from_step(plan, args.from_step)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    _, detected_linker = detect_fast_linker_env(os.environ, {})
    if detected_linker is not None:
        print(f"note: using fast linker '{detected_linker}'", flush=True)
    elif (
        sys.platform == "linux"
        and platform.machine() == "x86_64"
        and LINUX_X86_RUSTFLAGS_VAR not in os.environ
        and "RUSTFLAGS" not in os.environ
    ):
        print(
            "note: neither mold nor lld found on PATH; using default ld (linking will be slower)",
            flush=True,
        )

    total_start = time.monotonic()
    for label, cmd, extra_env in plan:
        linker_env, _ = detect_fast_linker_env(os.environ, extra_env)
        effective_extra = {**linker_env, **extra_env}
        prefix = " ".join(f"{k}={v!r}" for k, v in effective_extra.items())
        shown = f"{prefix} {' '.join(cmd)}".strip()
        print(f"==> {label}: {shown}", flush=True)
        if args.dry_run:
            continue
        env = os.environ.copy()
        env.update(effective_extra)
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
