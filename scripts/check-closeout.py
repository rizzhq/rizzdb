#!/usr/bin/env python3
"""Run RizzDB verification gates (1:1 pre-push with `ci.yml`, scoped matrices, or full closeout).

Usage:
    scripts/check-closeout.py [--pre-push | --pre-nightly | --differentials | --lsm-tiny | --storage-column] [--cargo-profile PROFILE] [--dry-run]

Modes:
- `--pre-push`: fast local gate matching push `.github/workflows/ci.yml` 1:1 (`fast`, `cfg-checks`
  and `compat-smoke`; supports `--build-only`/`--no-build` to split cold builds).
- `--pre-nightly`: fast local closeout sweep before `nightly.yml` (`--no-fail-fast` slow tier,
  `rizzdb-query::fast` under `RIZZDB_STORAGE=column`, and `lsm-tiny` smoke under `RIZZDB_LSM_TINY=1`).
- `--differentials`: release-mode `[profile.differentials]` suite (`tests/diff/`, `column_scan`,
  and unit `mod diff`).
- `--lsm-tiny`: `RIZZDB_LSM_TINY=1` scoped to storage-dependent crates.
- `--storage-column`: `RIZZDB_STORAGE=column` scoped to storage-dependent crates.
- default (no mode flag): full local closeout matrix (pre-push checks + `--no-default-features`,
  doctests, per-crate checks, `rustdoc (default)`, `loom`, `shuttle`, `check-bench-plain`,
  `clippy --release`, full workspace nextest, release differentials, `lsm-tiny`, `storage-column`).

On Linux `x86_64`, when neither `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS` nor `RUSTFLAGS`
is set, automatically enables `-C link-arg=-fuse-ld=mold` (or `lld`) if installed.
"""

from __future__ import annotations

import argparse
import contextlib
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Mapping
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LINUX_X86_RUSTFLAGS_VAR = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

Step = tuple[str, list[str], dict[str, str]]

# Crates depending (directly or transitively, dev-dependencies included) on `rizzdb-store`, the
# sole reader of `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY`; nextest derives the set from the graph.
STORAGE_FILTER = "rdeps(rizzdb-store)"
# The storage modes default to nightly's profile: debug builds time out the resource oracle.
STORAGE_PROFILE = "release-checked"
PRE_NIGHTLY_SLOW_FILTER = "binary_id(/::slow$/) | test(/(^|::)slow_/) | test(/::slow::/)"
PRE_NIGHTLY_LSM_TINY_FILTER = (
    "binary_id(rizzdb-query::fast)"
    " | binary_id(rizzdb-bench::drift_oracle)"
    " | binary_id(rizzdb-server::alloc_telemetry)"
)

# Crates containing `[profile.differentials]` targets (`tests/diff/`, `column_scan`, or `mod diff`).
DIFFERENTIAL_CRATES = (
    "rizzdb-bench",
    "rizzdb-lsm",
    "rizzdb-query",
    "rizzdb-store",
    "rizzdb-txn",
)
DIFFERENTIALS_ARCHIVE = "target/differentials-tests.tar.zst"
PRE_NIGHTLY_ARCHIVE = "target/pre-nightly-tests.tar.zst"

# Crates whose `loom_` tests `nightly.yml` runs under `--cfg loom`.
LOOM_CRATES = (
    "rizzdb-core",
    "rizzdb-log",
    "rizzdb-store",
    "rizzdb-txn",
    "rizzdb-lsm",
    "rizzdb-index",
)

PER_CRATE_CHECKS = (
    "rizzdb-sync",
    "rizzdb-index",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-txn",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-model",
    "rizzdb-demo-shop",
)

# Explicit integration targets executed by `[profile.ci]`; omitting `diff`, `slow`, and
# `column_scan` avoids compiling and linking skipped binaries on every push.
CI_NEXTEST_TARGETS = (
    "fast",
    "suite",
    "sim_pages",
    "block_charge",
    "chunked_memory_bound",
    "pgwire_decoupled",
    "roaring_calibration",
    "tls_calibration",
    "alloc_telemetry",
)

CI_NEXTEST_DEFAULTS: dict[str, str] = {
    "PROPTEST_CASES": "32",
    "RIZZDB_SEED_CAP": "1",
}


def ci_nextest_cmd(*, no_run: bool = False) -> list[str]:
    """Return the `[profile.ci]` nextest command scoped to executed targets."""
    cmd = ["cargo", "nextest", "run", "--workspace", "--exclude", "rizzdb-bench", "--lib", "--bins"]
    for target in CI_NEXTEST_TARGETS:
        cmd.extend(["--test", target])
    cmd.extend(["--profile", "ci"])
    if no_run:
        cmd.append("--no-run")
    return cmd


def differentials_cmd(
    *,
    build_only: bool = False,
    no_build: bool = False,
    archive_file: str | None = None,
) -> list[str]:
    """Return the release `[profile.differentials]` build, archive, or run command."""
    if build_only and no_build:
        raise ValueError("build_only and no_build are mutually exclusive")
    if no_build or (archive_file and not build_only):
        archive = archive_file or DIFFERENTIALS_ARCHIVE
        return [
            "cargo",
            "nextest",
            "run",
            "--archive-file",
            archive,
            "--workspace-remap",
            ".",
            "--profile",
            "differentials",
        ]
    cmd = ["cargo", "nextest", "archive" if build_only else "run"]
    for pkg in DIFFERENTIAL_CRATES:
        cmd.extend(["-p", pkg])
    cmd.extend(["--lib", "--test", "diff", "--test", "column_scan", "--release"])
    if build_only:
        cmd.extend(["--archive-file", archive_file or DIFFERENTIALS_ARCHIVE])
    else:
        cmd.extend(["--profile", "differentials"])
    return cmd


def storage_scoped_cmd(
    cargo_profile: str | None = None, archive_file: str | None = None
) -> list[str]:
    """Return a nextest command scoped to `STORAGE_FILTER` (from source or a prebuilt archive)."""
    if archive_file:
        return [
            *["cargo-nextest", "nextest", "run", "--archive-file"],
            archive_file,
            *["--workspace-remap", ".", "--no-fail-fast", "-E"],
            STORAGE_FILTER,
        ]
    return [
        *["cargo", "nextest", "run", "--workspace", "--no-fail-fast", "-E"],
        STORAGE_FILTER,
        "--cargo-profile",
        cargo_profile or STORAGE_PROFILE,
    ]


def cfg_check_steps(*, no_run: bool = False) -> list[Step]:
    """Return the `--cfg loom` / `--cfg shuttle` type checks of the crates `nightly.yml` tests under them."""
    loom = [
        "cargo",
        "check",
        *(a for p in LOOM_CRATES for a in ("-p", p)),
        *["--lib", "--profile", "test"],
    ]
    shuttle = ["cargo", "test", "-p", "rizzdb-txn", "--lib", "shuttle_"] + (
        ["--no-run"] if no_run else []
    )
    return [
        (
            "cargo check (loom)",
            loom,
            {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"},
        ),
        (
            "cargo test (shuttle --no-run)" if no_run else "cargo test (shuttle)",
            shuttle,
            {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"},
        ),
    ]


def _bench_ci_cmd(*extra: str) -> list[str]:
    return [
        *["cargo", "nextest", "run", "-p", "rizzdb-bench"],
        *extra,
        *["--profile", "ci", "--ignore-default-filter"],
    ]


def bench_fast_cmd() -> list[str]:
    """Return the `rizzdb-bench` fast-tier tests (bin unit tests + `tests/fast.rs`)."""
    return _bench_ci_cmd("--bins", "--test", "fast")


def bench_resource_smoke_cmd() -> list[str]:
    """Return the fast pinned `WideRows` resource-oracle smoke check (Lsm + Column)."""
    return _bench_ci_cmd("--test", "resource", "-E", "test(=pinned_wide_rows_smoke)")


def bench_smoke_quick_steps() -> list[Step]:
    """Return the push-CI quick-scale `bench-smoke.py` self-test steps (`--ignore-timing`)."""
    return [
        (
            "build bench-smoke bins",
            [
                "cargo",
                "build",
                "-p",
                "rizzdb-bench",
                "--bin",
                "rizzdb-experiment",
                "--bin",
                "rizzdb-sqlbench",
            ],
            {},
        ),
        (
            "bench-smoke (quick)",
            [
                sys.executable,
                *[
                    "scripts/bench-smoke.py",
                    "--scale",
                    "quick",
                    "--rounds",
                    "1",
                    "--ignore-timing",
                    "--bin-dir",
                    "target/debug",
                    "--baseline-bin-dir",
                    "target/debug",
                    "--work",
                    "target/bench-smoke-ci",
                ],
            ],
            {},
        ),
    ]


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
        cmd = [
            "cargo",
            "nextest",
            "archive",
            "--workspace",
            "--cargo-profile",
            profile,
            "--archive-file",
            archive,
        ]
        return [("nextest (build pre-nightly archive)", cmd, {})]
    if no_build or archive_file:
        base = [
            "cargo",
            "nextest",
            "run",
            "--archive-file",
            archive,
            "--workspace-remap",
            ".",
            "--no-fail-fast",
        ]
        suffix = ", no-build"
        slow_cmd = [*base, "-E", PRE_NIGHTLY_SLOW_FILTER]
        col_cmd = [*base, "-E", "binary_id(rizzdb-query::fast)"]
        tiny_cmd = [*base, "-E", PRE_NIGHTLY_LSM_TINY_FILTER]
    else:
        base = ["cargo", "nextest", "run", "--cargo-profile", profile, "--no-fail-fast"]
        suffix = ""
        slow_cmd = [*base, "--workspace", "-E", PRE_NIGHTLY_SLOW_FILTER]
        col_cmd = [*base, "-p", "rizzdb-query", "--test", "fast"]
        tiny_cmd = [
            *base,
            "-p",
            "rizzdb-query",
            "-p",
            "rizzdb-bench",
            "-p",
            "rizzdb-server",
            "-E",
            PRE_NIGHTLY_LSM_TINY_FILTER,
        ]
    return [
        (f"nextest (slow tier{suffix})", slow_cmd, {}),
        (f"nextest (rizzdb-query::fast column{suffix})", col_cmd, {"RIZZDB_STORAGE": "column"}),
        (f"nextest (lsm-tiny smoke{suffix})", tiny_cmd, {"RIZZDB_LSM_TINY": "1"}),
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
        if free_bytes is not None:
            avail = free_bytes(shm_root)
        else:
            st = os.statvfs(shm_root)
            avail = st.f_bavail * st.f_frsize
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
    bench_build, bench_run = bench_smoke_quick_steps()
    checks: list[Step] = [
        ("fmt", ["cargo", "fmt", "--all", "--check"], {}),
        ("records check", [sys.executable, "scripts/records.py", "check"], {}),
        ("check-closeout tests", [sys.executable, "scripts/tests/check_closeout_test.py"], {}),
        ("xtask check-disallowed", ["cargo", "xtask", "check-disallowed"], xtask_env),
        ("xtask count-lines", ["cargo", "xtask", "count-lines"], {}),
        ("xtask health --check", ["cargo", "xtask", "health", "--check"], {}),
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
            "rustdoc (all features)",
            ["cargo", "doc", "--workspace", "--no-deps", "--all-features"],
            {"RUSTDOCFLAGS": "-D warnings"},
        ),
        (
            "cargo check (experimental)",
            ["cargo", "check", "--manifest-path", "experimental/Cargo.toml", "--all-targets"],
            {},
        ),
        (
            "cargo check (release demo-shop)",
            ["cargo", "check", "--release", "-p", "rizzdb-demo-shop", "--bin", "rizzdb-demo-shop"],
            {},
        ),
    ]
    bench_no_run: Step = (
        "cargo test (rizzdb-bench --no-run)",
        ["cargo", "test", "-p", "rizzdb-bench", "--no-run"],
        {},
    )
    server_build: Step = (
        "build rizzdb-server",
        ["cargo", "build", "-p", "rizzdb-server", "--bin", "rizzdb-server"],
        {},
    )
    spill_col_cmd = [
        "cargo",
        "nextest",
        "run",
        "-p",
        "rizzdb-query",
        "--test",
        "fast",
        "-E",
        "test(sql::spill)",
        "--profile",
        "ci",
    ]
    compat_cmd = [sys.executable, "scripts/compat-smoke.py"]
    if no_build:
        compat_cmd.extend(["--server-bin", "target/debug/rizzdb-server"])
    run_tests: list[Step] = [
        ("nextest (ci)", ci_nextest_cmd(), sampling),
        ("nextest (sql::spill column)", spill_col_cmd, {**sampling, "RIZZDB_STORAGE": "column"}),
        ("nextest (rizzdb-bench fast)", bench_fast_cmd(), sampling),
        (
            "nextest (rizzdb-bench sim column smoke)",
            _bench_ci_cmd("--test", "fast", "-E", "test(=whole_engine_sim_smoke)"),
            {**sampling, "RIZZDB_STORAGE": "column"},
        ),
        ("nextest (rizzdb-bench WideRows smoke)", bench_resource_smoke_cmd(), {}),
        bench_run,
        ("compat smoke", compat_cmd, {}),
    ]
    if build_only:
        return [
            *checks,
            *cfg_check_steps(no_run=True),
            ("nextest (ci --no-run)", ci_nextest_cmd(no_run=True), {}),
            bench_no_run,
            bench_build,
            server_build,
        ]
    if no_build:
        return [cfg_check_steps()[1], *run_tests]
    return [
        *checks,
        *cfg_check_steps(),
        run_tests[0],
        run_tests[1],
        bench_no_run,
        *run_tests[2:5],
        bench_build,
        *run_tests[5:],
    ]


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
        return [
            (
                label,
                differentials_cmd(
                    build_only=build_only, no_build=no_build, archive_file=archive_file
                ),
                {},
            )
        ]

    def storage_step(var: str, val: str, archive: str | None = None) -> Step:
        return (f"nextest ({var}={val})", storage_scoped_cmd(cargo_profile, archive), {var: val})

    if lsm_tiny_only:
        return [storage_step("RIZZDB_LSM_TINY", "1", archive_file)]
    if storage_column_only:
        return [storage_step("RIZZDB_STORAGE", "column", archive_file)]

    # The full matrix runs loom and shuttle tests and the whole workspace instead.
    superseded = {
        "cargo check (release demo-shop)",
        "cargo check (loom)",
        "cargo test (shuttle)",
        "nextest (ci)",
        "nextest (sql::spill column)",
        "cargo test (rizzdb-bench --no-run)",
        "nextest (rizzdb-bench fast)",
        "nextest (rizzdb-bench sim column smoke)",
        "nextest (rizzdb-bench WideRows smoke)",
    }
    plan = [
        step
        for step in pre_push_steps(caller_env, uncached_xtask=True)
        if step[0] not in superseded
    ]
    plan.extend(
        [
            (
                "cargo check -p rizzdb --no-default-features",
                ["cargo", "check", "-p", "rizzdb", "--no-default-features", "--all-targets"],
                {},
            ),
            ("doctests", ["cargo", "test", "--doc", "--workspace"], {}),
            *(
                (f"cargo check -p {c}", ["cargo", "check", "-p", c, "--all-targets"], {})
                for c in PER_CRATE_CHECKS
            ),
            (
                "rustdoc (default)",
                ["cargo", "doc", "--workspace", "--no-deps"],
                {"RUSTDOCFLAGS": "-D warnings"},
            ),
            (
                "loom tests",
                [
                    "cargo",
                    "test",
                    *(a for p in LOOM_CRATES for a in ("-p", p)),
                    "--release",
                    "--lib",
                    "loom_",
                ],
                {"RUSTFLAGS": "--cfg loom -D warnings", "CARGO_TARGET_DIR": "target/loom"},
            ),
            (
                "shuttle tests",
                ["cargo", "test", "-p", "rizzdb-txn", "--release", "--lib", "shuttle_"],
                {"RUSTFLAGS": "--cfg shuttle -D warnings", "CARGO_TARGET_DIR": "target/shuttle"},
            ),
            ("check-bench-plain", [sys.executable, "scripts/check-bench-plain.py"], {}),
            (
                "clippy (release)",
                [
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--release",
                    "--",
                    "-D",
                    "warnings",
                ],
                {},
            ),
            (
                "nextest (workspace)",
                ["cargo", "nextest", "run", "--workspace", "--no-fail-fast"],
                {},
            ),
            ("nextest (release differentials)", differentials_cmd(), {}),
            storage_step("RIZZDB_LSM_TINY", "1"),
            storage_step("RIZZDB_STORAGE", "column"),
        ]
    )
    return plan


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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run RizzDB verification gates fail-fast.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--pre-push", action="store_true", help="run fast local gate matching push ci.yml 1:1"
    )
    mode.add_argument(
        "--pre-nightly",
        action="store_true",
        help="run slow tier, column fast, and lsm-tiny smoke before nightly.yml",
    )
    mode.add_argument(
        "--differentials", action="store_true", help="run release [profile.differentials] suite"
    )
    mode.add_argument(
        "--lsm-tiny", action="store_true", help="run RIZZDB_LSM_TINY=1 on storage-dependent crates"
    )
    mode.add_argument(
        "--storage-column",
        action="store_true",
        help="run RIZZDB_STORAGE=column on storage-dependent crates",
    )
    build_split = parser.add_mutually_exclusive_group()
    build_split.add_argument(
        "--build-only",
        action="store_true",
        help="with --pre-push, --differentials, or --pre-nightly: build/lint without running tests",
    )
    build_split.add_argument(
        "--no-build",
        action="store_true",
        help="with --pre-push, --differentials, or --pre-nightly: run tests reusing prebuilt outputs",
    )
    parser.add_argument(
        "--cargo-profile",
        metavar="PROFILE",
        help="Cargo build profile for --pre-nightly / --lsm-tiny / --storage-column (default release-checked)",
    )
    parser.add_argument(
        "--archive-file",
        metavar="PATH",
        help="nextest archive path for --differentials, --pre-nightly, or storage modes",
    )
    parser.add_argument(
        "--dry-run", action="store_true", help="print planned steps without executing them"
    )
    args = parser.parse_args(argv)
    if (args.build_only or args.no_build) and not (
        args.pre_push or args.differentials or args.pre_nightly
    ):
        parser.error(
            "--build-only and --no-build require --pre-push, --differentials, or --pre-nightly"
        )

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

    linker_env, _ = detect_fast_linker_env(os.environ, {})
    shm_root = detect_shm_tmpdir(os.environ)
    if args.dry_run:
        for i, (label, cmd, extra_env) in enumerate(plan, 1):
            step_env = {**({} if "RUSTFLAGS" in extra_env else linker_env), **extra_env}
            prefix = " ".join(f"{k}={v}" for k, v in step_env.items())
            line = f"{prefix} {' '.join(cmd)}" if prefix else " ".join(cmd)
            print(f"[{i}/{len(plan)}] {label}: {line}")
        return 0

    note = previous_run_note()
    if note:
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
    try:
        for i, (label, cmd, extra_env) in enumerate(plan, 1):
            step = (i, label)
            write_status(
                f"state=running pid={os.getpid()} step={i}/{len(plan)} "
                f"label={label.replace(' ', '_')}"
            )
            code = run_step(i, len(plan), label, cmd, extra_env, shared_env)
            if code:
                write_status(f"state=failed step={i}/{len(plan)} label={label.replace(' ', '_')}")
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


def run_step(
    i: int,
    total: int,
    label: str,
    cmd: list[str],
    extra_env: Mapping[str, str],
    shared_env: Mapping[str, str],
) -> int:
    print(f"\n=== [{i}/{total}] {label} ===", flush=True)
    env = os.environ.copy()
    for k, v in shared_env.items():
        if k == LINUX_X86_RUSTFLAGS_VAR and "RUSTFLAGS" in extra_env:
            continue
        env[k] = v
    env.update(extra_env)
    t0 = time.monotonic()
    res = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    dt = time.monotonic() - t0
    if res.returncode != 0:
        print(f"FAILED [{i}/{total}] {label} (exit {res.returncode}, {dt:.1f}s)", file=sys.stderr)
        return res.returncode
    print(f"OK [{i}/{total}] {label} ({dt:.1f}s)", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
