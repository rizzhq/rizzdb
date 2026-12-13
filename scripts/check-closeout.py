#!/usr/bin/env python3
"""Run the changed-only, pre-push, fast closeout, or full verification matrix from AGENTS.md.

Usage:
    scripts/check-closeout.py [--changed [--base REF] | --pre-push | --fast | --differentials | --check-junit] [--from STEP] [--dry-run]

Modes (ordered fail-fast from quickest static/lint checks to heaviest test suites):
- `--changed`: fast local affected-crate gate against `origin/main` (or `--base REF`, plus working
  tree): maps changed files through `cargo metadata` reverse dependencies and runs `fmt`, `records`,
  cached `xtask`, `clippy`, and `nextest --profile ci` only for affected crates (plus
  `scripts/check-scripts.py` when `scripts/` changed, and automatic full-workspace fallback when
  root config files such as `Cargo.toml` or `.config/nextest.toml` change).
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
- `--check-junit`: inspect `target/nextest/ci/junit.xml`, print an actionable slow-test report
  (`>= --warn-seconds`, default `1.0 s`), optionally append a GitHub Step Summary table, and fail
  if total CPU-slot seconds exceed `--hard-cpu-seconds`.

On Linux `x86_64`, when neither `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS` nor `RUSTFLAGS`
is set, the script automatically enables `-C link-arg=-fuse-ld=mold` (or `lld`) if installed.

Use `--from STEP` (case-insensitive substring match against step labels) to resume after fixing a
failure without re-running earlier steps, and `--dry-run` to print the plan without executing it.
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import functools
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from collections.abc import Callable, Iterable, Mapping
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NEXTEST_CONFIG = ROOT / ".config" / "nextest.toml"
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

WORKSPACE_WIDE_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "rust-toolchain.toml",
        "clippy.toml",
        ".config/nextest.toml",
        ".github/workflows/ci.yml",
    }
)

PER_CRATE = (
    "rizzdb-base",
    "rizzdb-index",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-txn",
    "rizzdb-model",
    "rizzdb-demo-shop",
)

LOOM_CRATES = (
    "rizzdb-log",
    "rizzdb-txn",
    "rizzdb-lsm",
    "rizzdb-index",
)

SHUTTLE_CRATES = ("rizzdb-txn",)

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

# Fast push-gate sampling defaults (full/nightly runs stay uncapped); never override explicit
# caller env vars (`PROPTEST_CASES`, `RIZZDB_SEED_CAP`).
CI_NEXTEST_DEFAULTS: dict[str, str] = {
    "PROPTEST_CASES": "32",
    "RIZZDB_SEED_CAP": "1",
}

Step = tuple[str, list[str], dict[str, str]]


def ci_nextest_env(base_env: Mapping[str, str]) -> dict[str, str]:
    """Return fast-tier sampling defaults for `nextest (ci)` that are not already set."""
    return {k: v for k, v in CI_NEXTEST_DEFAULTS.items() if k not in base_env}


# Target wall-time budgets from docs/testing.md (2-vCPU cloud devbox with mold): (warm_s, cold_s).
BUDGETS_SECONDS: dict[str, tuple[float, float]] = {
    "pre-push": (65.0, 330.0),
    "fast": (85.0, 450.0),
}
COLD_CLIPPY_THRESHOLD_SECONDS = 15.0
# Individual non-nextest compile/doc steps that indicate a crate-graph rebuild (e.g. after editing
# a root crate such as `rizzdb-core`, even when `clippy (all targets)` was already cached).
COLD_STEP_THRESHOLDS_SECONDS: dict[str, float] = {
    "clippy (all targets)": COLD_CLIPPY_THRESHOLD_SECONDS,
    "clippy (lib/bins)": 15.0,
    "rustdoc (default)": 15.0,
    "cargo check -p rizzdb --no-default-features": 15.0,
    "doctests": 20.0,
}
COLD_COMPILE_SUM_SECONDS: dict[str, float] = {
    "pre-push": 20.0,
    "fast": 35.0,
}
COLD_NEXTEST_BUILD_OVERHEAD_SECONDS = 25.0


def is_cold_run(
    mode: str,
    step_times: Mapping[str, float],
    junit_cpu_s: float | None = None,
) -> bool:
    """Return True when step timings show Cargo rebuilt crates/tests rather than running warm."""
    for step_name, threshold in COLD_STEP_THRESHOLDS_SECONDS.items():
        if step_times.get(step_name, 0.0) >= threshold:
            return True
    compile_sum = sum(step_times.get(name, 0.0) for name in COLD_STEP_THRESHOLDS_SECONDS)
    sum_limit = COLD_COMPILE_SUM_SECONDS.get(mode)
    if sum_limit is not None and compile_sum >= sum_limit:
        return True
    if junit_cpu_s is not None:
        nextest_s = step_times.get("nextest (ci)", 0.0)
        # Parallel nextest execution wall time is <= `junit_cpu_s`, so any large excess above
        # `junit_cpu_s` is strictly Cargo recompilation/linking of test binaries.
        if nextest_s - junit_cpu_s >= COLD_NEXTEST_BUILD_OVERHEAD_SECONDS:
            return True
    return False


def budget_warning(
    mode: str,
    total_s: float,
    step_times: Mapping[str, float],
    *,
    junit_cpu_s: float | None = None,
) -> str | None:
    """Return a non-blocking budget-drift notice if `total_s` exceeds the mode's target."""
    if mode not in BUDGETS_SECONDS:
        return None
    warm_limit, cold_limit = BUDGETS_SECONDS[mode]
    is_cold = is_cold_run(mode, step_times, junit_cpu_s=junit_cpu_s)
    kind, limit = ("cold", cold_limit) if is_cold else ("warm", warm_limit)
    if total_s <= limit:
        return None
    slowest = sorted(step_times.items(), key=lambda kv: kv[1], reverse=True)[:2]
    top = ", ".join(f"{name} {sec:.1f}s" for name, sec in slowest)
    return (
        f"note: --{mode} ({kind}) took {total_s:.1f}s (target <= {limit:.0f}s; slowest: {top}) "
        "— see docs/testing.md and consider logging via scripts/records.py suggest"
    )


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


@functools.lru_cache(maxsize=4)
def _workspace_test_targets_cached(root: Path) -> tuple[tuple[str, str], ...]:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        text=True,
    )
    meta = json.loads(raw)
    out: list[tuple[str, str]] = []
    for pkg in meta["packages"]:
        pkg_name = pkg["name"]
        for target in pkg.get("targets", []):
            if "test" in target.get("kind", []):
                out.append((pkg_name, target["name"]))
    return tuple(sorted(out))


def workspace_test_targets(root: Path = ROOT) -> list[tuple[str, str]]:
    """Return sorted `(package_name, test_binary_name)` pairs for all workspace integration tests."""
    return list(_workspace_test_targets_cached(root.resolve()))


def differentials_targets(
    config_path: Path = NEXTEST_CONFIG,
    *,
    root: Path = ROOT,
    test_targets: Iterable[tuple[str, str]] | None = None,
) -> tuple[list[str], bool, list[str]]:
    """Parse `[profile.differentials]` from `.config/nextest.toml`.

    Supports both literal `binary_id(pkg)` / `binary_id(pkg::target)` and regex `binary_id(/.../)`
    filters (resolved against workspace integration test targets from `cargo metadata`). Returns
    `(packages, include_lib, test_targets)`, sorted and deduplicated, so `cargo nextest` compiles
    only the exact test binaries selected by the `differentials` profile.
    """
    text = config_path.read_text(encoding="utf-8")
    marker = "[profile.differentials]"
    header = re.search(r"^\[profile\.differentials\]\s*$", text, re.MULTILINE)
    if header is None:
        raise ValueError(f"{marker} not found in {config_path}")
    section = text[header.end() :]
    next_header = re.search(r"^\[", section, re.MULTILINE)
    if next_header is not None:
        section = section[: next_header.start()]

    cached_targets: list[tuple[str, str]] | None = list(test_targets) if test_targets is not None else None
    packages: set[str] = set()
    include_lib = False
    tests: set[str] = set()
    for match in re.finditer(r"binary_id\(([^)]+)\)", section):
        bid = match.group(1).strip()
        if len(bid) >= 2 and bid.startswith("/") and bid.endswith("/"):
            pattern = re.compile(bid[1:-1])
            if cached_targets is None:
                cached_targets = workspace_test_targets(root)
            for pkg, test_name in cached_targets:
                if pattern.search(f"{pkg}::{test_name}"):
                    packages.add(pkg)
                    tests.add(test_name)
        elif "::" in bid:
            pkg, test_name = bid.split("::", 1)
            packages.add(pkg)
            tests.add(test_name)
        else:
            packages.add(bid)
            include_lib = True
    if not packages:
        raise ValueError(f"no binary_id(...) entries found under {marker} in {config_path}")
    return sorted(packages), include_lib, sorted(tests)


def differentials_cmd(config_path: Path = NEXTEST_CONFIG, *, root: Path = ROOT) -> list[str]:
    """Build the scoped `cargo nextest run --release --profile differentials` command."""
    packages, include_lib, tests = differentials_targets(config_path, root=root)
    cmd = ["cargo", "nextest", "run"]
    for pkg in packages:
        cmd.extend(["-p", pkg])
    if include_lib:
        cmd.append("--lib")
    for test_name in tests:
        cmd.extend(["--test", test_name])
    cmd.extend(["--release", "--profile", "differentials"])
    return cmd


# `rizzdb-txn` is the sole crate reading `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY`.
STORAGE_CONFIG_ROOT = "rizzdb-txn"

NIGHTLY_SMOKE_COLUMN_CRATES = (
    "rizzdb-txn",
    "rizzdb-query",
    "rizzdb",
    "rizzdb-server",
)

NIGHTLY_SMOKE_CRASH_FILTER = (
    "test(/^crash_loop::("
    "crash_loop_recovers_every_time_with_lsm|"
    "crash_loop_recovers_every_time_with_column_tables|"
    "async_crash_loops_recover_a_prefix_on_lsm_storage|"
    "async_crash_loops_env_seed_reproduces_both_targeted_and_untargeted_branches|"
    "multi_writer_crash_loop_recovers_every_time"
    ")$/)"
)


def storage_dependent_packages(
    root: Path = ROOT,
    *,
    normal_rdeps: Mapping[str, set[str]] | None = None,
    dev_rdeps: Mapping[str, set[str]] | None = None,
) -> list[str]:
    """Return sorted workspace crates depending (directly or transitively) on `rizzdb-txn`."""
    if normal_rdeps is None or dev_rdeps is None:
        _, normal_rdeps, dev_rdeps = load_workspace_graph(root)
    closure: set[str] = {STORAGE_CONFIG_ROOT}
    queue = collections.deque([STORAGE_CONFIG_ROOT])
    while queue:
        cur = queue.popleft()
        for nxt in normal_rdeps.get(cur, ()):
            if nxt not in closure:
                closure.add(nxt)
                queue.append(nxt)
    dev_users = {dev_user for pkg in closure for dev_user in dev_rdeps.get(pkg, ())}
    closure.update(dev_users)
    return sorted(closure)


def scoped_nextest_cmd(
    packages: Iterable[str],
    *,
    cargo_profile: str | None = None,
    profile: str | None = None,
    extra_args: Iterable[str] = (),
) -> list[str]:
    """Build a `cargo nextest run -p ...` command with optional Cargo/nextest profiles."""
    cmd = ["cargo", "nextest", "run"]
    for pkg in packages:
        cmd.extend(["-p", pkg])
    if cargo_profile:
        cmd.extend(["--cargo-profile", cargo_profile])
    if profile:
        cmd.extend(["--profile", profile])
    cmd.extend(extra_args)
    return cmd


def lsm_tiny_step(cargo_profile: str | None = None, *, root: Path = ROOT) -> Step:
    """Return the scoped `RIZZDB_LSM_TINY=1` nextest step over storage-dependent crates."""
    pkgs = storage_dependent_packages(root)
    cmd = scoped_nextest_cmd(pkgs, cargo_profile=cargo_profile)
    return ("nextest (RIZZDB_LSM_TINY=1)", cmd, {"RIZZDB_LSM_TINY": "1"})


def storage_column_step(cargo_profile: str | None = None, *, root: Path = ROOT) -> Step:
    """Return the scoped `RIZZDB_STORAGE=column` nextest step over storage-dependent crates."""
    pkgs = storage_dependent_packages(root)
    cmd = scoped_nextest_cmd(pkgs, cargo_profile=cargo_profile)
    return ("nextest (RIZZDB_STORAGE=column)", cmd, {"RIZZDB_STORAGE": "column"})


def nightly_smoke_steps(base_env: Mapping[str, str] | None = None) -> list[Step]:
    """Return fast `release-checked` cross-mode smoke steps (column, lsm-tiny, crash_loop)."""
    caller_env: Mapping[str, str] = {} if base_env is None else base_env
    ci_defaults = ci_nextest_env(caller_env)
    crash_env: dict[str, str] = {}
    if "RIZZDB_SEED_CAP" not in caller_env:
        crash_env["RIZZDB_SEED_CAP"] = "1"
    if "RIZZDB_CRASH_SEEDS" not in caller_env:
        crash_env["RIZZDB_CRASH_SEEDS"] = "2"
    return [
        (
            "nextest (release-checked column smoke)",
            scoped_nextest_cmd(
                NIGHTLY_SMOKE_COLUMN_CRATES,
                cargo_profile="release-checked",
                profile="ci",
            ),
            {**ci_defaults, "RIZZDB_STORAGE": "column"},
        ),
        (
            "nextest (release-checked lsm-tiny smoke)",
            scoped_nextest_cmd(
                ("rizzdb-txn",),
                cargo_profile="release-checked",
                profile="ci",
                extra_args=("--test", "fast"),
            ),
            {**ci_defaults, "RIZZDB_LSM_TINY": "1"},
        ),
        (
            "nextest (release-checked crash_loop smoke)",
            scoped_nextest_cmd(
                ("rizzdb-bench",),
                cargo_profile="release-checked",
                extra_args=("--test", "slow", "-E", NIGHTLY_SMOKE_CRASH_FILTER),
            ),
            crash_env,
        ),
    ]


def concurrency_check_steps(affected: Iterable[str] | None) -> list[Step]:
    """Return fast `cargo check` steps for `--cfg loom` / `--cfg shuttle` when relevant crates change."""
    if affected is None:
        need_loom = True
        need_shuttle = True
    else:
        affected_set = set(affected)
        need_loom = any(crate in affected_set for crate in LOOM_CRATES)
        need_shuttle = any(crate in affected_set for crate in SHUTTLE_CRATES)

    out: list[Step] = []
    if need_loom:
        cmd = ["cargo", "check"]
        for crate in LOOM_CRATES:
            cmd.extend(["-p", crate])
        cmd.extend(["--lib", "--profile", "test"])
        out.append(
            (
                "cargo check (loom)",
                cmd,
                {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"},
            )
        )
    if need_shuttle:
        cmd = ["cargo", "check"]
        for crate in SHUTTLE_CRATES:
            cmd.extend(["-p", crate])
        cmd.extend(["--lib", "--profile", "test"])
        out.append(
            (
                "cargo check (shuttle)",
                cmd,
                {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"},
            )
        )
    return out


def steps(
    fast: bool,
    differentials_only: bool = False,
    pre_push: bool = False,
    base_env: Mapping[str, str] | None = None,
    fast_affected: Iterable[str] | None = (),
    *,
    lsm_tiny_only: bool = False,
    storage_column_only: bool = False,
    nightly_smoke: bool = False,
    cargo_profile: str | None = None,
) -> list[Step]:
    """Return `(label, argv, extra_env)` tuples ordered fail-fast for the chosen mode."""
    caller_env: Mapping[str, str] = {} if base_env is None else base_env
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
            ("nextest (ci)", list(CI_NEXTEST_CMD), ci_nextest_env(caller_env)),
        ]

    if nightly_smoke:
        return nightly_smoke_steps(caller_env)
    if lsm_tiny_only:
        return [lsm_tiny_step(cargo_profile=cargo_profile)]
    if storage_column_only:
        return [storage_column_step(cargo_profile=cargo_profile)]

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
        (
            "cargo check (experimental)",
            ["cargo", "check", "--manifest-path", "experimental/Cargo.toml", "--all-targets"],
            {},
        ),
        (
            "doctests",
            ["cargo", "test", "--doc", "--workspace", "--exclude", "rizzdb-bench"]
            if fast
            else ["cargo", "test", "--doc", "--workspace"],
            {},
        ),
    ]

    if fast:
        plan.extend(concurrency_check_steps(fast_affected))
        plan.append(("nextest (ci)", list(CI_NEXTEST_CMD), ci_nextest_env(caller_env)))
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
                    "rizzdb-log",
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
            (
                "shuttle tests",
                [
                    "cargo",
                    "test",
                    "-p",
                    "rizzdb-txn",
                    "--release",
                    "--lib",
                    "shuttle_",
                ],
                {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"},
            ),
            ("check-bench-plain", [sys.executable, "scripts/check-bench-plain.py"], {}),
            (
                "clippy (release)",
                ["cargo", "clippy", "--workspace", "--all-targets", "--release", "--", "-D", "warnings"],
                {},
            ),
            ("nextest (workspace)", ["cargo", "nextest", "run", "--workspace"], {}),
            diff_step,
            lsm_tiny_step(),
            storage_column_step(),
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


@functools.lru_cache(maxsize=4)
def _load_workspace_graph_cached(
    root: Path,
) -> tuple[
    tuple[tuple[str, Path], ...],
    tuple[tuple[str, frozenset[str]], ...],
    tuple[tuple[str, frozenset[str]], ...],
]:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        text=True,
    )
    meta = json.loads(raw)
    ws_names = {pkg["name"] for pkg in meta["packages"]}
    pkg_dirs: dict[str, Path] = {}
    normal_rdeps: dict[str, set[str]] = collections.defaultdict(set)
    dev_rdeps: dict[str, set[str]] = collections.defaultdict(set)

    for pkg in meta["packages"]:
        name = pkg["name"]
        manifest_dir = Path(pkg["manifest_path"]).resolve().parent
        pkg_dirs[name] = manifest_dir.relative_to(root)
        for dep in pkg["dependencies"]:
            dep_name = dep["name"]
            if dep_name not in ws_names or dep_name == name:
                continue
            if dep.get("kind") == "dev":
                dev_rdeps[dep_name].add(name)
            else:
                normal_rdeps[dep_name].add(name)

    return (
        tuple(pkg_dirs.items()),
        tuple((k, frozenset(v)) for k, v in normal_rdeps.items()),
        tuple((k, frozenset(v)) for k, v in dev_rdeps.items()),
    )


def load_workspace_graph(
    root: Path = ROOT,
) -> tuple[dict[str, Path], dict[str, set[str]], dict[str, set[str]]]:
    """Return `(pkg_dirs, normal_rdeps, dev_rdeps)` from `cargo metadata --no-deps`."""
    dirs, normal, dev = _load_workspace_graph_cached(root.resolve())
    return (
        dict(dirs),
        {k: set(v) for k, v in normal},
        {k: set(v) for k, v in dev},
    )


def affected_packages(
    changed_files: Iterable[str],
    pkg_dirs: Mapping[str, Path],
    normal_rdeps: Mapping[str, set[str]],
    dev_rdeps: Mapping[str, set[str]],
) -> tuple[list[str] | None, bool]:
    """Compute `(affected_crates_or_None_for_full_workspace, scripts_changed)` for `changed_files`.

    Normal/build reverse dependencies propagate transitively; direct `dev-dependencies` include
    the dependent crate's tests without propagating further through its library. `rizzdb-bench`
    is excluded unless directly changed (matching `--pre-push`).
    """
    normalized = [f.replace("\\", "/").lstrip("./") for f in changed_files if f.strip()]
    scripts_changed = any(f == "scripts" or f.startswith("scripts/") for f in normalized)
    if any(f in WORKSPACE_WIDE_FILES for f in normalized):
        return None, scripts_changed

    # Match longest package directory prefix first so nested crates bind accurately.
    dir_entries = sorted(
        ((pkg, path.as_posix().rstrip("/")) for pkg, path in pkg_dirs.items()),
        key=lambda item: len(item[1]),
        reverse=True,
    )
    direct: set[str] = set()
    for rel in normalized:
        for pkg, prefix in dir_entries:
            if not prefix or rel == prefix or rel.startswith(f"{prefix}/"):
                direct.add(pkg)
                break

    if not direct:
        return [], scripts_changed

    include_bench = "rizzdb-bench" in direct
    normal_closure: set[str] = set()
    queue = collections.deque(direct)
    while queue:
        cur = queue.popleft()
        if cur in normal_closure:
            continue
        if cur == "rizzdb-bench" and not include_bench:
            continue
        normal_closure.add(cur)
        for nxt in normal_rdeps.get(cur, ()):
            if nxt not in normal_closure:
                queue.append(nxt)

    affected = set(normal_closure)
    for pkg in normal_closure:
        for dev_user in dev_rdeps.get(pkg, ()):
            if dev_user == "rizzdb-bench" and not include_bench:
                continue
            affected.add(dev_user)

    return sorted(affected), scripts_changed


def git_changed_files(base_ref: str | None = None, root: Path = ROOT) -> tuple[str, list[str]]:
    """Return `(resolved_base_ref, changed_and_untracked_files)` relative to `root`."""
    resolved = base_ref
    if resolved is None:
        probe = subprocess.run(
            ["git", "rev-parse", "--verify", "--quiet", "origin/main"],
            cwd=root,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        resolved = "origin/main" if probe.returncode == 0 else "HEAD~1"

    diff_out = subprocess.check_output(
        ["git", "diff", "--name-only", resolved],
        cwd=root,
        text=True,
    )
    untracked_out = subprocess.check_output(
        ["git", "ls-files", "--others", "--exclude-standard"],
        cwd=root,
        text=True,
    )
    files = sorted({line.strip() for line in (diff_out + "\n" + untracked_out).splitlines() if line.strip()})
    return resolved, files


def changed_steps(
    affected: list[str] | None,
    scripts_changed: bool,
    base_env: Mapping[str, str] | None = None,
) -> list[Step]:
    """Build the fail-fast step plan for `--changed` given affected crates and `scripts_changed`."""
    caller_env: Mapping[str, str] = {} if base_env is None else base_env
    if affected is None:
        plan = steps(fast=False, pre_push=True, base_env=caller_env)
        if scripts_changed:
            plan.append(("scripts check", [sys.executable, "scripts/check-scripts.py"], {}))
        return plan

    if not affected:
        plan: list[Step] = [("records check", [sys.executable, "scripts/records.py", "check"], {})]
        if scripts_changed:
            plan.append(("scripts check", [sys.executable, "scripts/check-scripts.py"], {}))
        return plan

    # Keep the Cargo package selection aligned with `--pre-push` (`--workspace --exclude
    # rizzdb-bench`, or `--workspace` when `rizzdb-bench` itself changed) so Cargo resolves the
    # exact same unified feature graph and never recompiles untouched upstream crates when
    # alternating between `--changed` and `--pre-push` / `--fast`.
    include_bench = "rizzdb-bench" in affected
    clippy_cmd = ["cargo", "clippy", "--workspace"]
    if not include_bench:
        clippy_cmd.extend(["--exclude", "rizzdb-bench"])
    clippy_cmd.extend(["--all-targets", "--", "-D", "warnings"])

    plan = [
        ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], {}),
        ("clippy (affected)", clippy_cmd, {}),
    ]

    # `[profile.ci]` filters out `package(rizzdb-bench)`; keep clippy on bench if changed, and run
    # nextest only on affected packages while preserving workspace feature unification.
    test_pkgs = [pkg for pkg in affected if pkg != "rizzdb-bench"]
    if test_pkgs:
        pkg_filter = " | ".join(f"package({pkg})" for pkg in test_pkgs)
        nextest_cmd = [
            "cargo",
            "nextest",
            "run",
            "--workspace",
            "--exclude",
            "rizzdb-bench",
            "--profile",
            "ci",
            "-E",
            pkg_filter,
        ]
        plan.append(("nextest (affected ci)", nextest_cmd, ci_nextest_env(caller_env)))

    if scripts_changed:
        plan.append(("scripts check", [sys.executable, "scripts/check-scripts.py"], {}))
    return plan


SLOW_TEST_WARN_SECONDS = 1.0


def ci_junit_path(base_env: Mapping[str, str], root: Path = ROOT) -> Path:
    """Return the path where `[profile.ci.junit]` writes `junit.xml`."""
    target = base_env.get("CARGO_TARGET_DIR")
    if target:
        base = Path(target)
        if not base.is_absolute():
            base = root / base
    else:
        base = root / "target"
    return base / "nextest" / "ci" / "junit.xml"


def parse_junit_timings(junit_path: Path) -> tuple[int, float, list[tuple[float, str, str]]]:
    """Parse nextest JUnit XML and return `(test_count, total_cpu_s, sorted_desc_timings)`."""
    tree = ET.parse(junit_path)
    root = tree.getroot()
    timings: list[tuple[float, str, str]] = []
    for case in root.iter("testcase"):
        sec = float(case.attrib.get("time", "0") or 0.0)
        classname = case.attrib.get("classname", "")
        name = case.attrib.get("name", "")
        timings.append((sec, classname, name))
    timings.sort(key=lambda item: item[0], reverse=True)
    return len(timings), sum(sec for sec, _, _ in timings), timings


def format_slow_tests_report(
    junit_path: Path,
    *,
    warn_s: float = SLOW_TEST_WARN_SECONDS,
    limit: int = 10,
) -> tuple[str | None, int, float, list[tuple[float, str, str]]]:
    """Return `(actionable_report_or_None, count, total_cpu_s, all_timings)` for `junit_path`."""
    if not junit_path.is_file():
        return None, 0, 0.0, []
    count, total_cpu_s, timings = parse_junit_timings(junit_path)
    slow = [item for item in timings if item[0] >= warn_s]
    if not slow:
        return None, count, total_cpu_s, timings
    lines = [
        (
            f"note: {len(slow)} test(s) in [profile.ci] took >= {warn_s:.1f}s "
            f"(target < {warn_s:.1f}s, fail at 5s; total CPU-slot {total_cpu_s:.1f}s across {count} tests) "
            "— optimize fixtures, split, or move heavy oracle/stress checks to tests/diff or tests/slow (docs/testing.md):"
        )
    ]
    for sec, classname, name in slow[:limit]:
        label = f"{classname} {name}".strip()
        lines.append(f"  - {sec:5.2f}s  {label}")
    if len(slow) > limit:
        lines.append(f"  ... and {len(slow) - limit} more >= {warn_s:.1f}s")
    return "\n".join(lines), count, total_cpu_s, timings


def check_junit(
    junit_path: Path,
    *,
    warn_s: float = SLOW_TEST_WARN_SECONDS,
    soft_cpu_s: float | None = None,
    hard_cpu_s: float | None = None,
    env: Mapping[str, str] = os.environ,
) -> int:
    """Print CI timing summary, optional GitHub Step Summary table, and enforce hard CPU budget."""
    if not junit_path.is_file():
        print(f"error: JUnit file not found: {junit_path}", file=sys.stderr)
        return 2
    report, count, total_cpu_s, timings = format_slow_tests_report(junit_path, warn_s=warn_s)
    slow_count = sum(1 for sec, _, _ in timings if sec >= warn_s)
    print(
        f"ci-timings: {count} tests, total CPU-slot {total_cpu_s:.1f}s, "
        f"{slow_count} test(s) >= {warn_s:.1f}s",
        flush=True,
    )
    if report is not None:
        print(report, flush=True)

    is_gha = env.get("GITHUB_ACTIONS") == "true"
    if soft_cpu_s is not None and total_cpu_s > soft_cpu_s:
        msg = (
            f"[profile.ci] CPU-slot sum {total_cpu_s:.1f}s exceeded soft target {soft_cpu_s:.0f}s "
            "(see docs/testing.md and consider filing a suggestion)"
        )
        print(f"::warning::{msg}" if is_gha else f"note: {msg}", flush=True)
    elif is_gha and slow_count > 0:
        top_sec, top_cls, top_name = timings[0]
        print(
            f"::warning::{slow_count} [profile.ci] test(s) took >= {warn_s:.1f}s "
            f"(slowest: {top_sec:.2f}s {top_cls} {top_name}) — optimize or move to tests/diff or tests/slow",
            flush=True,
        )

    summary_path = env.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        md = [
            "### CI Fast-Tier Test Timings (`[profile.ci]`)",
            "",
            f"- **Tests run:** {count}",
            f"- **Total CPU-slot time:** `{total_cpu_s:.1f}s`"
            + (f" (soft `<= {soft_cpu_s:.0f}s`, hard `<= {hard_cpu_s:.0f}s`)" if soft_cpu_s and hard_cpu_s else ""),
            f"- **Tests `>= {warn_s:.1f}s`:** {slow_count}",
            "",
            "| Duration | Test |",
            "| ---: | --- |",
        ]
        for sec, classname, name in timings[:10]:
            md.append(f"| `{sec:.2f}s` | `{classname} {name}` |")
        md.append("")
        with Path(summary_path).open("a", encoding="utf-8") as handle:
            handle.write("\n".join(md) + "\n")

    if hard_cpu_s is not None and total_cpu_s > hard_cpu_s:
        msg = (
            f"[profile.ci] CPU-slot sum {total_cpu_s:.1f}s exceeded hard budget {hard_cpu_s:.0f}s — "
            "optimize slow tests or move heavy checks to tests/diff or tests/slow (docs/testing.md)"
        )
        print(f"::error::{msg}" if is_gha else f"error: {msg}", file=sys.stderr)
        return 1
    return 0


def split_parallel_static_prefix(plan: list[Step]) -> tuple[list[list[Step]], list[Step]]:
    """Split a leading `(fmt, records check, xtask check-disallowed)` prefix into 2 parallel lanes.

    `fmt` (`rustfmt --check`) and `records check` never acquire Cargo's build lock, so running
    `fmt` concurrently with `records check` + `xtask check-disallowed` overlaps single-core static
    checks safely on multi-core hosts without lock contention.
    """
    if (
        len(plan) >= 3
        and plan[0][0] == "fmt"
        and plan[1][0] == "records check"
        and plan[2][0] == "xtask check-disallowed"
    ):
        return ([[plan[0]], [plan[1], plan[2]]], plan[3:])
    return ([], plan)


def run_parallel_static_lanes(
    lanes: list[list[Step]],
    step_times: dict[str, float],
    *,
    root: Path = ROOT,
    base_env: Mapping[str, str] | None = None,
) -> int:
    """Execute independent static check lanes concurrently and emit deterministic output."""
    caller_env = os.environ if base_env is None else base_env
    for lane in lanes:
        for label, cmd, extra_env in lane:
            linker_env, _ = detect_fast_linker_env(caller_env, extra_env)
            effective_extra = {**linker_env, **extra_env}
            prefix = " ".join(f"{k}={v!r}" for k, v in effective_extra.items())
            shown = f"{prefix} {' '.join(cmd)}".strip()
            print(f"==> {label}: {shown}", flush=True)

    def _run_lane(lane: list[Step]) -> list[tuple[str, int, float, str, str]]:
        results: list[tuple[str, int, float, str, str]] = []
        for label, cmd, extra_env in lane:
            linker_env, _ = detect_fast_linker_env(caller_env, extra_env)
            env = dict(caller_env)
            env.update(linker_env)
            env.update(extra_env)
            t0 = time.monotonic()
            res = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, check=False)
            elapsed = time.monotonic() - t0
            results.append((label, res.returncode, elapsed, res.stdout, res.stderr))
            if res.returncode != 0:
                break
        return results

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(lanes)) as pool:
        lane_results = list(pool.map(_run_lane, lanes))

    failed_rc = 0
    for results in lane_results:
        for label, rc, elapsed, out, err in results:
            if out:
                sys.stdout.write(out)
                sys.stdout.flush()
            if err:
                sys.stderr.write(err)
                sys.stderr.flush()
            if rc != 0:
                print(f"FAILED: {label} (exit {rc}, {elapsed:.1f}s)", file=sys.stderr)
                if failed_rc == 0:
                    failed_rc = rc
                continue
            step_times[label] = elapsed
            print(f"OK: {label} ({elapsed:.1f}s)", flush=True)
    return failed_rc


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--changed",
        action="store_true",
        help="run affected-crate fmt/records/xtask/clippy/ci-nextest against --base (default origin/main)",
    )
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
    mode.add_argument(
        "--lsm-tiny",
        action="store_true",
        help="run RIZZDB_LSM_TINY=1 scoped to storage/LSM-dependent crates",
    )
    mode.add_argument(
        "--storage-column",
        action="store_true",
        help="run RIZZDB_STORAGE=column scoped to storage-dependent crates",
    )
    mode.add_argument(
        "--nightly-smoke",
        action="store_true",
        help="run fast release-checked column, lsm-tiny, and single-seed crash_loop smoke checks",
    )
    mode.add_argument(
        "--check-junit",
        action="store_true",
        help="inspect target/nextest/ci/junit.xml, report tests >= --warn-seconds, and enforce --hard-cpu-seconds",
    )
    parser.add_argument(
        "--cargo-profile",
        metavar="PROFILE",
        help="Cargo build profile passed to nextest in --lsm-tiny or --storage-column mode (e.g. release-checked)",
    )
    parser.add_argument(
        "--base",
        metavar="REF",
        help="git ref to diff against in --changed mode (defaults to origin/main, else HEAD~1)",
    )
    parser.add_argument(
        "--junit",
        type=Path,
        help="path to nextest JUnit XML for --check-junit (defaults to target/nextest/ci/junit.xml)",
    )
    parser.add_argument(
        "--warn-seconds",
        type=float,
        default=SLOW_TEST_WARN_SECONDS,
        help=f"per-test slow warning threshold in seconds (default {SLOW_TEST_WARN_SECONDS:.1f})",
    )
    parser.add_argument(
        "--soft-cpu-seconds",
        type=float,
        help="soft CPU-slot sum warning ceiling in seconds for --check-junit",
    )
    parser.add_argument(
        "--hard-cpu-seconds",
        type=float,
        help="hard CPU-slot sum failure ceiling in seconds for --check-junit",
    )
    parser.add_argument(
        "--from",
        dest="from_step",
        metavar="STEP",
        help="resume from the first step whose label contains STEP (case-insensitive)",
    )
    parser.add_argument("--dry-run", action="store_true", help="print commands without executing them")
    args = parser.parse_args(argv)
    if args.base and not args.changed:
        parser.error("--base requires --changed")
    if args.cargo_profile and not (args.lsm_tiny or args.storage_column):
        parser.error("--cargo-profile requires --lsm-tiny or --storage-column")

    if args.check_junit:
        jpath = args.junit if args.junit is not None else ci_junit_path(os.environ)
        return check_junit(
            jpath,
            warn_s=args.warn_seconds,
            soft_cpu_s=args.soft_cpu_seconds,
            hard_cpu_s=args.hard_cpu_seconds,
            env=os.environ,
        )

    if args.changed:
        base_ref, changed_files = git_changed_files(args.base)
        pkg_dirs, normal_rdeps, dev_rdeps = load_workspace_graph()
        affected, scripts_changed = affected_packages(changed_files, pkg_dirs, normal_rdeps, dev_rdeps)
        if affected is None:
            print(
                f"note: --changed vs {base_ref} ({len(changed_files)} file(s)): workspace-wide trigger -> full pre-push",
                flush=True,
            )
        elif not affected:
            print(
                f"note: --changed vs {base_ref} ({len(changed_files)} file(s)): no Rust crates affected",
                flush=True,
            )
        else:
            print(
                f"note: --changed vs {base_ref} ({len(changed_files)} file(s)): {len(affected)} crate(s) ({', '.join(affected)})",
                flush=True,
            )
        plan = changed_steps(affected, scripts_changed, base_env=os.environ)
    else:
        fast_affected: list[str] | None = []
        if args.fast:
            try:
                _, changed_files = git_changed_files()
                pkg_dirs, normal_rdeps, dev_rdeps = load_workspace_graph()
                fast_affected, _ = affected_packages(changed_files, pkg_dirs, normal_rdeps, dev_rdeps)
            except (subprocess.SubprocessError, OSError):
                fast_affected = None
        plan = steps(
            args.fast,
            differentials_only=args.differentials,
            pre_push=args.pre_push,
            base_env=os.environ,
            fast_affected=fast_affected,
            lsm_tiny_only=args.lsm_tiny,
            storage_column_only=args.storage_column,
            nightly_smoke=args.nightly_smoke,
            cargo_profile=args.cargo_profile,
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
    step_times: dict[str, float] = {}
    ran_ci_nextest = False
    parallel_lanes, remaining_plan = (
        ([], plan) if args.dry_run else split_parallel_static_prefix(plan)
    )
    if parallel_lanes:
        rc = run_parallel_static_lanes(parallel_lanes, step_times)
        if rc != 0:
            return rc
    for label, cmd, extra_env in remaining_plan:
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
        step_times[label] = elapsed
        print(f"OK: {label} ({elapsed:.1f}s)", flush=True)
        if label in {"nextest (ci)", "nextest (affected ci)"}:
            ran_ci_nextest = True

    total_elapsed = time.monotonic() - total_start
    print(f"All closeout checks passed in {total_elapsed:.1f}s.")
    junit_cpu_s: float | None = None
    if not args.dry_run and ran_ci_nextest:
        slow_report, junit_count, total_cpu_s, _ = format_slow_tests_report(
            ci_junit_path(os.environ),
            warn_s=args.warn_seconds,
        )
        if junit_count > 0:
            junit_cpu_s = total_cpu_s
        if slow_report is not None:
            print(slow_report, flush=True)
    if not args.dry_run and not args.from_step and not args.changed:
        mode_name = "pre-push" if args.pre_push else "fast" if args.fast else "full"
        warning = budget_warning(mode_name, total_elapsed, step_times, junit_cpu_s=junit_cpu_s)
        if warning is not None:
            print(warning, flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
