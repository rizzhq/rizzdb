#!/usr/bin/env python3
"""Run RizzDB verification gates (1:1 pre-push with `ci.yml`, scoped matrices, or full closeout).

Usage:
    scripts/check-closeout.py [--pre-push [--changed [--since REF]] | --pre-nightly | --differentials | --lsm-tiny | --storage-column] [--cargo-profile PROFILE] [--serial] [--dry-run]

Modes:
- `--pre-push`: fast local gate matching push `.github/workflows/ci.yml` 1:1 (`fast`, `cfg-checks`,
  `compat-smoke`; supports `--build-only`/`--no-build` and `--changed`/`--since REF` diff scoping).
- `--pre-nightly`: fast local closeout sweep before `nightly.yml` (`--no-fail-fast` slow tier,
  `rizzdb-query::fast` under `RIZZDB_STORAGE=column`, and `lsm-tiny` smoke under `RIZZDB_LSM_TINY=1`).
- `--differentials`: release-mode `[profile.differentials]` suite (`tests/diff/`, `column_scan`,
  and unit `mod diff`).
- `--lsm-tiny` / `--storage-column`: storage-scoped matrices (`RIZZDB_LSM_TINY=1` / `RIZZDB_STORAGE=column`).
- default: full local closeout matrix (all checks, doctests, `loom`, `shuttle`, release clippy, full nextest).

On Linux `x86_64`, automatically enables `-C link-arg=-fuse-ld=mold` (or `lld`) when unset.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Mapping
from pathlib import Path

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import closeout_scope

ROOT = Path(__file__).resolve().parents[1]
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
XTASK_BIN = "target/debug/xtask.exe" if os.name == "nt" else "target/debug/xtask"

Step = tuple[str, list[str], dict[str, str]]


def _cmd(text: str) -> list[str]:
    return text.split()


# Crates depending (directly or transitively, dev-dependencies included) on `rizzdb-store`, the
# sole reader of `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY`; nextest derives the set from the graph.
STORAGE_FILTER = "rdeps(rizzdb-store)"
STORAGE_PROFILE = "release-checked"
PRE_NIGHTLY_SLOW_FILTER = (
    "binary_id(/::slow$/) | test(/(^|::)slow_/) | test(/::slow::/)"
    " | (binary_id(rizzdb-store) & test(/colscan_tests::/))"
)
PRE_NIGHTLY_LSM_TINY_FILTER = (
    "binary_id(rizzdb-query::fast)"
    " | binary_id(rizzdb-bench::drift_oracle)"
    " | binary_id(rizzdb-server::alloc_telemetry)"
    " | binary_id(rizzdb-server::oom_drift_oracle)"
    " | binary_id(rizzdb-server::adversarial_oom_oracle)"
)
PRE_NIGHTLY_SPILL_ORACLE_FILTER = (
    "binary_id(rizzdb-query::diff)"
    " & test(=spill_oracle::spill_equivalence_matches_in_memory_and_leaks_zero_resources)"
)
PRE_NIGHTLY_TARGETS = tuple(
    _cmd(
        "slow fast suite block_charge column_scan drift_oracle alloc_telemetry oom_drift_oracle "
        "adversarial_oom_oracle diff"
    )
)
DIFFERENTIAL_CRATES = ("rizzdb-bench", "rizzdb-lsm", "rizzdb-query", "rizzdb-store", "rizzdb-txn")
DIFFERENTIALS_ARCHIVE = "target/differentials-tests.tar.zst"
PRE_NIGHTLY_ARCHIVE = "target/pre-nightly-tests.tar.zst"


LOOM_CRATES = tuple(_cmd("rizzdb-core rizzdb-log rizzdb-store rizzdb-txn rizzdb-lsm rizzdb-index"))
NO_STD_CRATES = tuple(_cmd("rizzdb-wire rizzdb-core rizzdb-sql"))
PER_CRATE_CHECKS = tuple(
    _cmd(
        "rizzdb-sync rizzdb-index rizzdb-log rizzdb-lsm rizzdb-store rizzdb-seg rizzdb-txn "
        "rizzdb-funcs rizzdb-exec rizzdb-query rizzdb-model rizzdb-demo-shop"
    )
)
# Explicit integration targets executed by `[profile.ci]` outside `rizzdb-bench`; omitting `diff`,
# `slow`, and `column_scan` avoids compiling and linking skipped binaries on every push.
CI_NEXTEST_TARGETS = tuple(
    _cmd(
        "fast suite sim_pages block_charge chunked_memory_bound pgwire_decoupled "
        "roaring_calibration tls_calibration alloc_telemetry bloom_zero_alloc copy_drift_oracle "
        "slab_cache_bench oom_drift_oracle adversarial_oom_oracle"
    )
)
BENCH_CI_EXTRA_TARGETS = ("resource",)
CI_NEXTEST_DEFAULTS: dict[str, str] = {"PROPTEST_CASES": "32", "RIZZDB_SEED_CAP": "1"}

# Consecutive steps safe to run concurrently without Cargo lock contention or `[profile.ci]`
# 1s/5s nextest timeout interference: `(step_labels, max_workers_override)`.
PARALLEL_GROUPS: tuple[tuple[frozenset[str], int | None], ...] = (
    (frozenset({"fmt", "records check", "check-closeout tests", "build xtask"}), None),
    (frozenset({"xtask check-disallowed", "xtask count-lines", "xtask health --check"}), None),
    (
        frozenset(
            {
                "cargo check (no_std)",
                "cargo check (loom)",
                "cargo test (shuttle --no-run)",
            }
        ),
        2,
    ),
    (frozenset({"cargo test (shuttle)", "bench-smoke (quick)", "compat smoke"}), None),
)


def ci_nextest_cmd(*, no_run: bool = False) -> list[str]:
    """Return the unified `--workspace` `[profile.ci]` nextest command (includes `rizzdb-bench`
    executed targets so later `rizzdb-bench` / `sql::spill` steps reuse the exact feature graph)."""
    cmd = _cmd("cargo nextest run --workspace --lib --bins")
    for target in (*CI_NEXTEST_TARGETS, *BENCH_CI_EXTRA_TARGETS):
        cmd.extend(["--test", target])
    cmd.extend(["--profile", "ci"])
    if no_run:
        cmd.append("--no-run")
    return cmd


def differentials_cmd(
    *, build_only: bool = False, no_build: bool = False, archive_file: str | None = None
) -> list[str]:
    """Return the release `[profile.differentials]` build, archive, or run command."""
    if build_only and no_build:
        raise ValueError("build_only and no_build are mutually exclusive")
    archive = archive_file or DIFFERENTIALS_ARCHIVE
    if no_build or (archive_file and not build_only):
        return [
            *_cmd("cargo nextest run --archive-file"),
            archive,
            *_cmd("--workspace-remap . --profile differentials"),
        ]
    pkgs = [a for p in DIFFERENTIAL_CRATES for a in ("-p", p)]
    tail = ["--archive-file", archive] if build_only else ["--profile", "differentials"]
    return [
        "cargo",
        "nextest",
        "archive" if build_only else "run",
        *pkgs,
        *_cmd("--lib --test diff --test column_scan --release"),
        *tail,
    ]


def storage_scoped_cmd(
    cargo_profile: str | None = None, archive_file: str | None = None
) -> list[str]:
    """Return a nextest command scoped to `STORAGE_FILTER` (from source or a prebuilt archive)."""
    if archive_file:
        return [
            *_cmd("cargo-nextest nextest run --archive-file"),
            archive_file,
            *_cmd("--workspace-remap . --no-fail-fast -E"),
            STORAGE_FILTER,
        ]
    return [
        *_cmd("cargo nextest run --workspace --no-fail-fast -E"),
        STORAGE_FILTER,
        "--cargo-profile",
        cargo_profile or STORAGE_PROFILE,
    ]


def cfg_check_steps(*, no_run: bool = False) -> list[Step]:
    """Return the `--cfg loom` / `--cfg shuttle` checks of the crates `nightly.yml` tests."""
    loom = [
        "cargo",
        "check",
        *(a for p in LOOM_CRATES for a in ("-p", p)),
        *_cmd("--lib --profile test"),
    ]
    shuttle = _cmd("cargo test -p rizzdb-txn --lib shuttle_") + (["--no-run"] if no_run else [])
    loom_env = {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"}
    shuttle_env = {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"}
    shuttle_label = "cargo test (shuttle --no-run)" if no_run else "cargo test (shuttle)"
    return [("cargo check (loom)", loom, loom_env), (shuttle_label, shuttle, shuttle_env)]


def _bench_ci_cmd(*extra: str) -> list[str]:
    """Run `rizzdb-bench` CI smoke targets under `--workspace` to share `ci_nextest_cmd`'s build."""
    return [
        *_cmd("cargo nextest run --workspace"),
        *extra,
        *_cmd("--profile ci --ignore-default-filter"),
    ]


def bench_fast_cmd() -> list[str]:
    """Return the `rizzdb-bench` fast-tier tests (bin unit tests + `tests/fast.rs`)."""
    return _bench_ci_cmd("--bins", "--test", "fast", "-E", "package(rizzdb-bench)")


def bench_resource_smoke_cmd() -> list[str]:
    """Return the fast pinned `WideRows` resource-oracle smoke check (Lsm + Column)."""
    return _bench_ci_cmd(
        "--test", "resource", "-E", "package(rizzdb-bench) & test(=pinned_wide_rows_smoke)"
    )


def runtime_bins_build_step() -> Step:
    """Build `bench-smoke` and `compat-smoke` binaries in one no-dev Cargo pass (avoids
    recompiling workspace crates twice under mismatched `rustix` features)."""
    cmd = _cmd(
        "cargo build -p rizzdb-bench --bin rizzdb-experiment --bin rizzdb-sqlbench "
        "-p rizzdb-server --bin rizzdb-server"
    )
    return ("build runtime bins", cmd, {})


def bench_smoke_quick_steps() -> list[Step]:
    """Return the push-CI quick-scale `bench-smoke.py` self-test steps (`--ignore-timing`)."""
    args = _cmd(
        "scripts/bench-smoke.py --scale quick --rounds 1 --ignore-timing "
        "--bin-dir target/debug --baseline-bin-dir target/debug --work target/bench-smoke-ci"
    )
    return [runtime_bins_build_step(), ("bench-smoke (quick)", [sys.executable, *args], {})]


def pre_nightly_steps(
    cargo_profile: str | None = None,
    *,
    build_only: bool = False,
    no_build: bool = False,
    archive_file: str | None = None,
) -> list[Step]:
    """Return the fast local closeout sweep run ahead of hosted `nightly.yml`."""
    if build_only and no_build:
        raise ValueError("build_only and no_build are mutually exclusive")
    profile = cargo_profile or STORAGE_PROFILE
    archive = archive_file or PRE_NIGHTLY_ARCHIVE
    if build_only:
        targets = [a for t in PRE_NIGHTLY_TARGETS for a in ("--test", t)]
        cmd = [*_cmd("cargo nextest archive --workspace --lib"), *targets]
        cmd += ["--cargo-profile", profile, "--archive-file", archive]
        return [("nextest (build pre-nightly archive)", cmd, {})]
    if no_build or archive_file:
        base = [*_cmd("cargo nextest run --archive-file"), archive]
        base += _cmd("--workspace-remap . --no-fail-fast")
        suffix = ", no-build"
        slow_cmd, col_cmd = (
            [*base, "-E", PRE_NIGHTLY_SLOW_FILTER],
            [*base, "-E", "binary_id(rizzdb-query::fast)"],
        )
        tiny_cmd, spill_cmd = (
            [*base, "-E", PRE_NIGHTLY_LSM_TINY_FILTER],
            [*base, "-E", PRE_NIGHTLY_SPILL_ORACLE_FILTER],
        )
    else:
        # All passes select `--workspace` so Cargo keeps one unified `release-checked` graph.
        base = [
            *_cmd("cargo nextest run --cargo-profile"),
            profile,
            "--no-fail-fast",
            "--workspace",
        ]
        suffix = ""
        slow_cmd = [*base, "-E", PRE_NIGHTLY_SLOW_FILTER]
        col_cmd = [*base, "--test", "fast", "-E", "binary_id(rizzdb-query::fast)"]
        tiny_flags = _cmd(
            "--test fast --test drift_oracle --test alloc_telemetry --test oom_drift_oracle "
            "--test adversarial_oom_oracle -E"
        )
        tiny_cmd = [*base, *tiny_flags, PRE_NIGHTLY_LSM_TINY_FILTER]
        spill_cmd = [*base, "--test", "diff", "-E", PRE_NIGHTLY_SPILL_ORACLE_FILTER]
    return [
        (f"nextest (slow tier{suffix})", slow_cmd, {}),
        (f"nextest (rizzdb-query::fast column{suffix})", col_cmd, {"RIZZDB_STORAGE": "column"}),
        (f"nextest (lsm-tiny smoke{suffix})", tiny_cmd, {"RIZZDB_LSM_TINY": "1"}),
        (f"nextest (spill_oracle smoke{suffix})", spill_cmd, {"RIZZDB_SEED_CAP": "1"}),
    ]


def ci_nextest_env(base_env: Mapping[str, str]) -> dict[str, str]:
    """Return fast-tier sampling defaults that are not already set by the caller."""
    return {k: v for k, v in CI_NEXTEST_DEFAULTS.items() if k not in base_env}


def detect_fast_linker_env(
    base_env: Mapping[str, str],
    extra_env: Mapping[str, str],
    *,
    sys_platform: str | None = None,
    machine: str | None = None,
    which: Callable[[str], str | None] = shutil.which,
) -> tuple[dict[str, str], str | None]:
    """Return `(env_additions, linker_name)` to enable `mold` or `lld` on Linux `x86_64`."""
    plat = sys.platform if sys_platform is None else sys_platform
    arch = platform.machine() if machine is None else machine
    if plat != "linux" or arch != "x86_64":
        return {}, None
    blocked = (LINUX_X86_RUSTFLAGS_VAR, "RUSTFLAGS")
    if any(k in base_env or k in extra_env for k in blocked):
        return {}, None
    for linker in ("mold", "lld"):
        if which(linker) is not None:
            return {LINUX_X86_RUSTFLAGS_VAR: f"-C link-arg=-fuse-ld={linker}"}, linker
    return {}, None


SHM_MIN_FREE_BYTES = 512 * 1024 * 1024


def detect_shm_tmpdir(
    base_env: Mapping[str, str],
    *,
    sys_platform: str | None = None,
    shm_root: Path = Path("/dev/shm"),
    free_bytes: Callable[[Path], int] | None = None,
) -> Path | None:
    """Return `shm_root` when Linux `/dev/shm` can back `TMPDIR` without virtualized `fsync` stalls."""
    plat = sys.platform if sys_platform is None else sys_platform
    if (
        plat != "linux"
        or "TMPDIR" in base_env
        or base_env.get("CHECK_CLOSEOUT_NO_SHM_TMPDIR") in ("1", "true", "yes")
    ):
        return None
    if not shm_root.is_dir() or not os.access(shm_root, os.W_OK | os.X_OK):
        return None
    try:
        st = None if free_bytes is not None else os.statvfs(shm_root)
        avail = free_bytes(shm_root) if free_bytes is not None else st.f_bavail * st.f_frsize  # type: ignore[union-attr]
    except OSError:
        return None
    return shm_root if avail >= SHM_MIN_FREE_BYTES else None


def pre_push_steps(
    base_env: Mapping[str, str],
    *,
    uncached_xtask: bool = False,
    build_only: bool = False,
    no_build: bool = False,
) -> list[Step]:
    """Return the push gate steps matching `.github/workflows/ci.yml` 1:1."""
    if build_only and no_build:
        raise ValueError("build_only and no_build are mutually exclusive")
    xtask_env = {"XTASK_NO_CACHE": "1"} if uncached_xtask else {}
    sampling = ci_nextest_env(base_env)
    runtime_build, bench_run = bench_smoke_quick_steps()
    loom_check, shuttle_build = cfg_check_steps(no_run=True)
    shuttle_run = cfg_check_steps(no_run=False)[1]
    checks: list[Step] = [
        ("fmt", _cmd("cargo fmt --all --check"), {}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("check-closeout tests", [sys.executable, "scripts/tests/check_closeout_test.py"], {}),
        ("build xtask", _cmd("cargo build --quiet --package xtask"), {}),
        ("xtask check-disallowed", [XTASK_BIN, "check-disallowed"], xtask_env),
        ("xtask count-lines", [XTASK_BIN, "count-lines"], {}),
        ("xtask health --check", [XTASK_BIN, "health", "--check"], {}),
        ("clippy (all targets)", _cmd("cargo clippy --workspace --all-targets -- -D warnings"), {}),
        ("clippy (lib/bins)", _cmd("cargo clippy --workspace --lib --bins -- -D warnings"), {}),
        (
            "rustdoc (all features)",
            _cmd("cargo doc --workspace --no-deps --all-features"),
            {"RUSTDOCFLAGS": "-D warnings"},
        ),
        (
            "cargo check (release demo-shop)",
            _cmd("cargo check --release -p rizzdb-demo-shop --bin rizzdb-demo-shop"),
            {"RUSTFLAGS": "-D warnings"},
        ),
        (
            "cargo check (no_std)",
            _cmd("cargo check --no-default-features -p rizzdb-wire -p rizzdb-core -p rizzdb-sql"),
            {"RUSTFLAGS": "-D warnings", "CARGO_TARGET_DIR": "target/no_std"},
        ),
        loom_check,
        shuttle_build,
    ]
    spill_col_cmd = [
        *_cmd("cargo nextest run --workspace --test fast -E"),
        "package(rizzdb-query) & test(sql::spill)",
        "--profile",
        "ci",
    ]
    compat_cmd = [
        sys.executable,
        *_cmd("scripts/compat-smoke.py --server-bin target/debug/rizzdb-server"),
    ]
    nextest_runs: list[Step] = [
        ("nextest (ci)", ci_nextest_cmd(), sampling),
        ("nextest (sql::spill column)", spill_col_cmd, {**sampling, "RIZZDB_STORAGE": "column"}),
        ("nextest (rizzdb-bench fast)", bench_fast_cmd(), sampling),
        (
            "nextest (rizzdb-bench sim column smoke)",
            _bench_ci_cmd(
                "--test", "fast", "-E", "package(rizzdb-bench) & test(=whole_engine_sim_smoke)"
            ),
            {**sampling, "RIZZDB_STORAGE": "column"},
        ),
        ("nextest (rizzdb-bench WideRows smoke)", bench_resource_smoke_cmd(), {}),
    ]
    runtime_smokes: list[Step] = [shuttle_run, bench_run, ("compat smoke", compat_cmd, {})]
    if build_only:
        return [*checks, ("nextest (ci --no-run)", ci_nextest_cmd(no_run=True), {}), runtime_build]
    if no_build:
        return [*nextest_runs, *runtime_smokes]
    return [*checks, *nextest_runs, runtime_build, *runtime_smokes]


def steps(
    *,
    pre_push: bool = False,
    pre_nightly: bool = False,
    differentials_only: bool = False,
    lsm_tiny_only: bool = False,
    storage_column_only: bool = False,
    build_only: bool = False,
    no_build: bool = False,
    cargo_profile: str | None = None,
    archive_file: str | None = None,
    base_env: Mapping[str, str] | None = None,
) -> list[Step]:
    """Return `(label, argv, extra_env)` tuples ordered fail-fast for the chosen mode."""
    caller_env: Mapping[str, str] = {} if base_env is None else base_env
    if pre_push:
        return pre_push_steps(caller_env, build_only=build_only, no_build=no_build)
    if pre_nightly:
        return pre_nightly_steps(
            cargo_profile, build_only=build_only, no_build=no_build, archive_file=archive_file
        )
    if differentials_only:
        label = (
            "nextest (build release differentials archive)"
            if build_only
            else "nextest (release differentials, no-build)"
            if (no_build or archive_file)
            else "nextest (release differentials)"
        )
        cmd = differentials_cmd(build_only=build_only, no_build=no_build, archive_file=archive_file)
        return [(label, cmd, {})]

    def storage_step(var: str, val: str, archive: str | None = None) -> Step:
        return (f"nextest ({var}={val})", storage_scoped_cmd(cargo_profile, archive), {var: val})

    if lsm_tiny_only:
        return [storage_step("RIZZDB_LSM_TINY", "1", archive_file)]
    if storage_column_only:
        return [storage_step("RIZZDB_STORAGE", "column", archive_file)]

    # The full matrix runs release loom/shuttle tests and the whole workspace in `release-checked`.
    superseded = {
        "cargo check (release demo-shop)",
        "cargo check (loom)",
        "cargo test (shuttle --no-run)",
        "cargo test (shuttle)",
        "nextest (ci)",
        "nextest (sql::spill column)",
        "nextest (rizzdb-bench fast)",
        "nextest (rizzdb-bench sim column smoke)",
        "nextest (rizzdb-bench WideRows smoke)",
    }
    plan = [s for s in pre_push_steps(caller_env, uncached_xtask=True) if s[0] not in superseded]
    full_profile = cargo_profile or STORAGE_PROFILE
    loom_cmd = [
        "cargo",
        "test",
        *(a for p in LOOM_CRATES for a in ("-p", p)),
        *_cmd("--release --lib loom_"),
    ]
    loom_env = {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"}
    shuttle_env = {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"}
    ws_cmd = [*_cmd("cargo nextest run --workspace --no-fail-fast --cargo-profile"), full_profile]
    plan.extend(
        [
            (
                "cargo check -p rizzdb --no-default-features",
                _cmd("cargo check -p rizzdb --no-default-features --all-targets"),
                {},
            ),
            ("doctests", _cmd("cargo test --doc --workspace"), {}),
            *(
                (f"cargo check -p {c}", ["cargo", "check", "-p", c, "--all-targets"], {})
                for c in PER_CRATE_CHECKS
            ),
            (
                "rustdoc (default)",
                _cmd("cargo doc --workspace --no-deps"),
                {"RUSTDOCFLAGS": "-D warnings"},
            ),
            ("loom tests", loom_cmd, loom_env),
            (
                "shuttle tests",
                _cmd("cargo test -p rizzdb-txn --release --lib shuttle_"),
                shuttle_env,
            ),
            ("check-bench-plain", [sys.executable, "scripts/check-bench-plain.py"], {}),
            (
                "clippy (release)",
                _cmd("cargo clippy --workspace --all-targets --release -- -D warnings"),
                {},
            ),
            ("nextest (workspace)", ws_cmd, {}),
            ("nextest (release differentials)", differentials_cmd(), {}),
            storage_step("RIZZDB_LSM_TINY", "1"),
            storage_step("RIZZDB_STORAGE", "column"),
        ]
    )
    return plan


def execution_waves(
    plan: list[Step], *, serial: bool = False
) -> list[tuple[list[tuple[int, Step]], int | None]]:
    """Group consecutive steps belonging to the same `PARALLEL_GROUPS` entry into waves."""
    indexed = list(enumerate(plan, 1))
    if serial:
        return [([item], 1) for item in indexed]
    group_of: dict[str, tuple[int, int | None]] = {
        label: (gid, cap) for gid, (members, cap) in enumerate(PARALLEL_GROUPS) for label in members
    }
    waves: list[tuple[list[tuple[int, Step]], int | None]] = []
    cur_gid: int | None = None
    for idx, step in indexed:
        info = group_of.get(step[0])
        if info is not None and info[0] == cur_gid and waves:
            waves[-1][0].append((idx, step))
        else:
            cur_gid = info[0] if info is not None else None
            waves.append(([(idx, step)], info[1] if info is not None else 1))
    return waves


STATUS_FILE = ROOT / "target" / "check-closeout.status"


def write_status(text: str, path: Path = STATUS_FILE) -> None:
    """The run's state for a later run: one killed outright cannot print a last line."""
    with contextlib.suppress(OSError):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text + "\n", encoding="utf-8")


def previous_run_note(path: Path = STATUS_FILE) -> str | None:
    """A note on a previous run that stopped mid-step: its status says `running` and its pid
    is gone (on Linux, also a zombie or a pid reused by another program)."""
    with contextlib.suppress(OSError, ValueError):
        f = dict(x.split("=", 1) for x in path.read_text(encoding="utf-8").split() if "=" in x)
        if f.get("state") != "running":
            return None
        proc = Path(f"/proc/{f['pid']}")
        if Path("/proc/self").exists():
            with contextlib.suppress(OSError, IndexError):
                state = (proc / "stat").read_text(encoding="utf-8").rsplit(")", 1)[1].split()[0]
                if state != "Z" and b"check-closeout" in (proc / "cmdline").read_bytes():
                    return None
        else:
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(f["pid"]), 0)
                return None
        return (
            f"note: the previous run (pid {f['pid']}) stopped during step {f.get('step')} "
            f"{f.get('label')} without finishing (killed?)"
        )
    return None


def _step_env(extra_env: Mapping[str, str], shared_env: Mapping[str, str]) -> dict[str, str]:
    env = os.environ.copy()
    for k, v in shared_env.items():
        if k == LINUX_X86_RUSTFLAGS_VAR and "RUSTFLAGS" in extra_env:
            continue
        env[k] = v
    env.update(extra_env)
    return env


def run_step(
    i: int,
    total: int,
    label: str,
    cmd: list[str],
    extra_env: Mapping[str, str],
    shared_env: Mapping[str, str],
) -> int:
    print(f"\n=== [{i}/{total}] {label} ===", flush=True)
    t0 = time.monotonic()
    res = subprocess.run(cmd, cwd=ROOT, env=_step_env(extra_env, shared_env), check=False)
    dt = time.monotonic() - t0
    if res.returncode != 0:
        print(f"FAILED [{i}/{total}] {label} (exit {res.returncode}, {dt:.1f}s)", file=sys.stderr)
        return res.returncode
    print(f"OK [{i}/{total}] {label} ({dt:.1f}s)", flush=True)
    return 0


def run_wave(
    wave: list[tuple[int, Step]],
    total: int,
    shared_env: Mapping[str, str],
    max_workers_cap: int | None,
) -> tuple[int, tuple[int, str]]:
    """Run a parallel wave of steps with buffered per-step output; return `(code, last_step)`."""
    if len(wave) == 1:
        i, (label, cmd, extra_env) = wave[0]
        return run_step(i, total, label, cmd, extra_env, shared_env), (i, label)
    labels = ", ".join(f"[{i}/{total}] {s[0]}" for i, s in wave)
    print(f"\n=== [parallel] {labels} ===", flush=True)
    workers = min(len(wave), os.cpu_count() or 2)
    if max_workers_cap is not None:
        workers = min(workers, max_workers_cap)
    lock = threading.Lock()
    active: list[subprocess.Popen[str]] = []

    def run_one(item: tuple[int, Step]) -> tuple[int, int, str, float, str]:
        i, (label, cmd, extra_env) = item
        t0 = time.monotonic()
        proc = subprocess.Popen(
            cmd,
            cwd=ROOT,
            env=_step_env(extra_env, shared_env),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        with lock:
            active.append(proc)
        try:
            out, _ = proc.communicate()
            return proc.returncode, i, label, time.monotonic() - t0, out
        finally:
            with lock:
                if proc in active:
                    active.remove(proc)

    first_fail: tuple[int, int, str] | None = None
    last_step = (wave[0][0], wave[0][1][0])
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(run_one, item) for item in wave]
            for fut in concurrent.futures.as_completed(futs):
                code, i, label, dt, out = fut.result()
                last_step = (i, label)
                with lock:
                    if out:
                        sys.stdout.write(f"\n--- [{i}/{total}] {label} ---\n{out}")
                        if not out.endswith("\n"):
                            sys.stdout.write("\n")
                        sys.stdout.flush()
                    if code != 0:
                        print(
                            f"FAILED [{i}/{total}] {label} (exit {code}, {dt:.1f}s)",
                            file=sys.stderr,
                            flush=True,
                        )
                        if first_fail is None:
                            first_fail = (code, i, label)
                    else:
                        print(f"OK [{i}/{total}] {label} ({dt:.1f}s)", flush=True)
    except KeyboardInterrupt:
        with lock:
            for proc in active:
                with contextlib.suppress(OSError):
                    proc.terminate()
        raise
    if first_fail is not None:
        return first_fail[0], (first_fail[1], first_fail[2])
    return 0, last_step


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run RizzDB verification gates fail-fast.")
    mode = parser.add_mutually_exclusive_group()
    for flag, help_text in (
        ("--pre-push", "fast local gate matching push ci.yml 1:1"),
        ("--pre-nightly", "slow tier, column fast, and lsm-tiny smoke"),
        ("--differentials", "release [profile.differentials] suite"),
        ("--lsm-tiny", "RIZZDB_LSM_TINY=1 on storage-dependent crates"),
        ("--storage-column", "RIZZDB_STORAGE=column on storage-dependent crates"),
    ):
        mode.add_argument(flag, action="store_true", help=help_text)
    build_split = parser.add_mutually_exclusive_group()
    for flag, help_text in (
        ("--build-only", "build/lint only (with --pre-push/--differentials/--pre-nightly)"),
        ("--no-build", "run prebuilt tests (with --pre-push/--differentials/--pre-nightly)"),
    ):
        build_split.add_argument(flag, action="store_true", help=help_text)
    for flag, help_text in (
        ("--changed", "scope --pre-push to crates and smokes affected since --since / origin/main"),
        ("--serial", "disable parallel step waves"),
        ("--dry-run", "print planned steps without running"),
    ):
        parser.add_argument(flag, action="store_true", help=help_text)
    for flag, mv, help_text in (
        ("--since", "REF", "git base ref for --pre-push --changed (implies --changed)"),
        ("--cargo-profile", "PROFILE", "Cargo build profile for storage / pre-nightly modes"),
        ("--archive-file", "PATH", "nextest archive path for differentials/pre-nightly/storage"),
    ):
        parser.add_argument(flag, metavar=mv, help=help_text)
    args = parser.parse_args(argv)
    if (args.build_only or args.no_build) and not (
        args.pre_push or args.differentials or args.pre_nightly
    ):
        parser.error(
            "--build-only and --no-build require --pre-push, --differentials, or --pre-nightly"
        )
    if (args.changed or args.since is not None) and not args.pre_push:
        parser.error("--changed and --since require --pre-push")

    plan = steps(
        pre_push=args.pre_push,
        pre_nightly=args.pre_nightly,
        differentials_only=args.differentials,
        lsm_tiny_only=args.lsm_tiny,
        storage_column_only=args.storage_column,
        build_only=args.build_only,
        no_build=args.no_build,
        cargo_profile=args.cargo_profile,
        archive_file=args.archive_file,
        base_env=os.environ,
    )
    scope_summary: str | None = None
    if args.changed or args.since is not None:
        full_count = len(plan)
        plan, scope, ref_err = closeout_scope.scope_pre_push_plan(
            plan, root=ROOT, loom_crates=LOOM_CRATES, no_std_crates=NO_STD_CRATES, since=args.since
        )
        if ref_err is not None:
            parser.error(ref_err)
        scope_summary = scope.summary(len(plan), full_count)

    linker_env, _ = detect_fast_linker_env(os.environ, {})
    shm_root = detect_shm_tmpdir(os.environ)
    if scope_summary is not None:
        print(scope_summary, flush=True)
    if args.dry_run:
        for i, (label, cmd, extra_env) in enumerate(plan, 1):
            step_env = {**({} if "RUSTFLAGS" in extra_env else linker_env), **extra_env}
            prefix = " ".join(f"{k}={v}" for k, v in step_env.items())
            print(f"[{i}/{len(plan)}] {label}: {f'{prefix} ' if prefix else ''}{' '.join(cmd)}")
        return 0

    if note := previous_run_note():
        print(note, flush=True)
    t_start = time.monotonic()
    step = (0, "")
    shm_dir: str | None = None
    shared_env = dict(linker_env)
    if shm_root is not None:
        shm_dir = tempfile.mkdtemp(prefix="rizz-closeout-", dir=str(shm_root))
        shared_env["TMPDIR"] = shm_dir

    def interrupted(signum: int, _frame: object) -> None:
        raise KeyboardInterrupt(signal.Signals(signum).name)

    signal.signal(signal.SIGTERM, interrupted)
    serial = args.serial or os.environ.get("CHECK_CLOSEOUT_SERIAL") in ("1", "true", "yes")
    try:
        for wave, cap in execution_waves(plan, serial=serial):
            first_i = wave[0][0]
            wave_label = "+".join(s[0].replace(" ", "_") for _, s in wave)
            step = (first_i, wave_label)
            write_status(
                f"state=running pid={os.getpid()} step={first_i}/{len(plan)} label={wave_label}"
            )
            code, step = run_wave(wave, len(plan), shared_env, cap)
            if code:
                write_status(
                    f"state=failed step={step[0]}/{len(plan)} label={step[1].replace(' ', '_')}"
                )
                return code
    except KeyboardInterrupt as e:
        why = str(e) or "SIGINT"
        print(
            f"\nINTERRUPTED [{step[0]}/{len(plan)}] {step[1]} ({why}, "
            f"{time.monotonic() - t_start:.1f}s into the run)",
            file=sys.stderr,
            flush=True,
        )
        write_status(f"state=interrupted step={step[0]}/{len(plan)}")
        return 130
    finally:
        if shm_dir is not None:
            shutil.rmtree(shm_dir, ignore_errors=True)
    write_status("state=passed")
    print(f"\nAll {len(plan)} steps passed in {time.monotonic() - t_start:.1f}s.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
