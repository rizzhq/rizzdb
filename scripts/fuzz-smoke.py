#!/usr/bin/env python3
"""Time-bounded decoder and wire-protocol fuzz smoke runner for RizzDB.

Verifies that:
1. Every declared `cargo-fuzz` target in `fuzz/Cargo.toml` has a non-empty committed seed corpus
   under `fuzz/corpus/<target>/` and type-checks cleanly (`cargo check --manifest-path fuzz/Cargo.toml --bins`).
2. All 9 fuzz targets (`sql_frontend`, `pgwire_protocol`, `http_request`, `lsm_run`, `fts_decoder`,
   `jbm_decoder`, `idx_decoder`, `wal_decoder`, `manifest_decoder`) execute a time-bounded
   `--profile release-checked` mutation campaign with zero panics, assertion failures, or OOMs.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

EXPECTED_TARGETS: tuple[str, ...] = (
    "sql_frontend",
    "sql_structured",
    "pgwire_protocol",
    "http_request",
    "lsm_run",
    "fts_decoder",
    "jbm_decoder",
    "idx_decoder",
    "wal_decoder",
    "manifest_decoder",
    "blob_decoder",
    "spill_decoder",
)

# `(package, test_binary, test_filter)` driving all 12 targets under `--profile release-checked`.
TARGET_SUITES: tuple[tuple[str, str, str], ...] = (
    ("rizzdb-query", "fast", "sql_frontend_fuzz_corpus_replay_and_mutations"),
    ("rizzdb", "suite", "fuzz_corpus_sql_structured_replay_and_mutations"),
    ("rizzdb-http", "fast", "fuzz_corpus_http_request_replay_and_mutations"),
    ("rizzdb-server", "suite", "fuzz_corpus_pgwire_protocol_replay_and_mutations"),
    ("rizzdb-txn", "fast", "fuzz_corpus_"),
)


def parse_fuzz_manifest_bins(manifest_text: str) -> list[str]:
    """Extracts `[[bin]]` target names from `fuzz/Cargo.toml`."""
    bins: list[str] = []
    in_bin = False
    for raw_line in manifest_text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line == "[[bin]]":
            in_bin = True
            continue
        if line.startswith("["):
            in_bin = False
            continue
        if in_bin and line.startswith("name"):
            _, _, rhs = line.partition("=")
            name = rhs.strip().strip('"').strip("'")
            if name:
                bins.append(name)
    return bins


def validate_layout(root: Path) -> None:
    """Checks `fuzz/Cargo.toml`, `fuzz/fuzz_targets/*.rs`, and `fuzz/corpus/<target>/`."""
    manifest = root / "fuzz" / "Cargo.toml"
    if not manifest.is_file():
        raise RuntimeError(f"missing fuzz manifest: {manifest}")
    bins = parse_fuzz_manifest_bins(manifest.read_text(encoding="utf-8"))
    missing_bins = [t for t in EXPECTED_TARGETS if t not in bins]
    if missing_bins:
        raise RuntimeError(f"fuzz/Cargo.toml missing target(s): {', '.join(missing_bins)}")

    for target in EXPECTED_TARGETS:
        target_src = root / "fuzz" / "fuzz_targets" / f"{target}.rs"
        if not target_src.is_file():
            raise RuntimeError(f"missing fuzz target source: {target_src}")
        corpus_dir = root / "fuzz" / "corpus" / target
        if not corpus_dir.is_dir():
            raise RuntimeError(f"missing committed seed corpus directory: {corpus_dir}")
        seeds = [p for p in corpus_dir.iterdir() if p.is_file()]
        if not seeds:
            raise RuntimeError(f"seed corpus directory is empty: {corpus_dir}")


def build_env(
    base_env: dict[str, str], seconds_per_target: int, seed: str | None
) -> dict[str, str]:
    env = dict(base_env)
    env["RIZZDB_FUZZ_SMOKE_SECS"] = str(seconds_per_target)
    if seed is not None:
        env["RIZZDB_SEED"] = seed
    if (
        sys.platform.startswith("linux")
        and "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS" not in env
    ):
        for linker in ("mold", "lld"):
            if shutil.which(linker):
                env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = (
                    f"-C link-arg=-fuse-ld={linker}"
                )
                break
    return env


def build_commands(skip_cargo_fuzz_check: bool) -> list[list[str]]:
    cmds: list[list[str]] = []
    if not skip_cargo_fuzz_check:
        cmds.append(
            [
                "cargo",
                "check",
                "--manifest-path",
                "fuzz/Cargo.toml",
                "--bins",
            ]
        )
    for pkg, test_bin, test_filter in TARGET_SUITES:
        cmd = ["cargo", "test"]
        if pkg == "rizzdb-http":
            cmd.extend(["--manifest-path", "experimental/Cargo.toml"])
        cmd.extend(
            [
                "--profile",
                "release-checked",
                "-p",
                pkg,
                "--test",
                test_bin,
                test_filter,
                "--",
                "--nocapture",
                "--test-threads=1",
            ]
        )
        cmds.append(cmd)
    return cmds


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--seconds-per-target",
        type=int,
        default=5,
        help="Wall-clock fuzz duration per target in seconds (default: 5).",
    )
    parser.add_argument(
        "--seed",
        type=str,
        default=None,
        help="Optional RIZZDB_SEED override (decimal or 0x hex) for deterministic reproduction.",
    )
    parser.add_argument(
        "--skip-cargo-fuzz-check",
        action="store_true",
        help="Skip `cargo check --manifest-path fuzz/Cargo.toml --bins`.",
    )
    args = parser.parse_args(argv)
    if args.seconds_per_target < 1:
        parser.error("--seconds-per-target must be >= 1")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    validate_layout(REPO_ROOT)
    env = build_env(os.environ.copy(), args.seconds_per_target, args.seed)
    cmds = build_commands(args.skip_cargo_fuzz_check)
    for cmd in cmds:
        print(f"[fuzz-smoke] running: {' '.join(cmd)}", flush=True)
        subprocess.run(cmd, cwd=REPO_ROOT, env=env, check=True)
    print(
        f"[fuzz-smoke] ok: all {len(EXPECTED_TARGETS)} targets passed "
        f"({args.seconds_per_target}s/target, profile=release-checked)",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
