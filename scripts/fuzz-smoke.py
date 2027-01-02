#!/usr/bin/env python3
"""Time-bounded decoder and wire-protocol fuzz smoke runner and llvm-cov coverage gate for RizzDB.

Verifies that:
1. Every declared `cargo-fuzz` target in `fuzz/Cargo.toml` has a non-empty committed seed corpus
   under `fuzz/corpus/<target>/` and type-checks cleanly (`cargo check --manifest-path fuzz/Cargo.toml --bins`).
2. Every fuzz target in `EXPECTED_TARGETS` executes a time-bounded `--profile release-checked`
   mutation campaign with zero panics, assertion failures, or OOMs.
3. With `--check-coverage`, replays every fuzz suite under `-C instrument-coverage` and verifies
   via `llvm-profdata` + `llvm-cov` that every decoder family penetrates past header/CRC gates
   into payload decoding.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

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
    "core_parsers",
)

# `(package, test_binary, test_filter)` driving all targets under `--profile release-checked`.
TARGET_SUITES: tuple[tuple[str, str, str], ...] = (
    ("rizzdb-query", "fast", "sql_frontend_fuzz_corpus_replay_and_mutations"),
    ("rizzdb", "suite", "fuzz_corpus_sql_structured_replay_and_mutations"),
    ("rizzdb-demo-shop", "suite", "fuzz_corpus_http_request_replay_and_mutations"),
    ("rizzdb-server", "suite", "fuzz_corpus_pgwire_protocol_replay_and_mutations"),
    ("rizzdb-txn", "fast", "fuzz_corpus_"),
)

# `(decoder_family, path_substrings, min_covered_lines)` floors proving seed corpora + mutations
# penetrate past magic/header/CRC validation into real payload decoding.
COVERAGE_GATES: tuple[tuple[str, tuple[str, ...], int], ...] = (
    ("sql_frontend", ("crates/rizzdb-sql/src/",), 2000),
    ("sql_structured", ("crates/rizzdb-query/src/", "crates/rizzdb-exec/src/"), 1500),
    ("pgwire_protocol", ("crates/rizzdb-server/src/wire/", "crates/rizzdb-wire/src/"), 300),
    ("http_request", ("demo/shop/src/",), 100),
    ("lsm_run", ("crates/rizzdb-lsm/src/run",), 400),
    ("fts_decoder", ("crates/rizzdb-index/src/segment/fulltext/",), 800),
    ("jbm_decoder", ("crates/rizzdb-index/src/segment/json_bitmap/",), 400),
    (
        "idx_decoder",
        (
            "crates/rizzdb-index/src/segment/bitmap.rs",
            "crates/rizzdb-index/src/segment/container.rs",
            "crates/rizzdb-index/src/ordered.rs",
        ),
        500,
    ),
    ("wal_decoder", ("crates/rizzdb-log/src/wal/",), 300),
    ("manifest_decoder", ("crates/rizzdb-log/src/manifest",), 400),
    ("blob_decoder", ("crates/rizzdb-log/src/blob.rs",), 150),
    ("spill_decoder", ("crates/rizzdb-exec/src/spill.rs",), 80),
    ("core_parsers", ("crates/rizzdb-core/src/",), 1500),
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
        cmd = [
            "cargo",
            "test",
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
        cmds.append(cmd)
    return cmds


def locate_llvm_tools() -> tuple[Path, Path]:
    """Finds `llvm-profdata` and `llvm-cov` in the active rustc sysroot (or PATH fallback)."""
    sysroot = subprocess.check_output(
        ["rustc", "--print", "sysroot"], text=True, cwd=REPO_ROOT
    ).strip()
    vv = subprocess.check_output(["rustc", "-vV"], text=True, cwd=REPO_ROOT)
    host = ""
    for line in vv.splitlines():
        if line.startswith("host:"):
            host = line.split(":", 1)[1].strip()
            break
    if host:
        tool_dir = Path(sysroot) / "lib" / "rustlib" / host / "bin"
        profdata = tool_dir / "llvm-profdata"
        cov = tool_dir / "llvm-cov"
        if profdata.is_file() and cov.is_file():
            return (profdata, cov)
    profdata_path = shutil.which("llvm-profdata")
    cov_path = shutil.which("llvm-cov")
    if profdata_path and cov_path:
        return (Path(profdata_path), Path(cov_path))
    raise RuntimeError(
        "llvm-profdata / llvm-cov not found; install via `rustup component add llvm-tools-preview`"
    )


def evaluate_coverage_gates(
    export_json: dict[str, Any],
    gates: tuple[tuple[str, tuple[str, ...], int], ...] = COVERAGE_GATES,
) -> tuple[list[tuple[str, int, int, int]], list[str]]:
    """Evaluates per-decoder covered-line floors against `llvm-cov export --summary-only` JSON.

    Returns `(report_rows, failures)` where each report row is
    `(family, covered_lines, total_lines, min_required)`.
    """
    files = export_json.get("data", [{}])[0].get("files", [])
    report: list[tuple[str, int, int, int]] = []
    failures: list[str] = []
    for family, patterns, min_lines in gates:
        covered = 0
        total = 0
        for entry in files:
            fname = str(entry.get("filename", "")).replace("\\", "/")
            if any(pat in fname for pat in patterns):
                lines = entry.get("summary", {}).get("lines", {})
                covered += int(lines.get("covered", 0))
                total += int(lines.get("count", 0))
        report.append((family, covered, total, min_lines))
        if covered < min_lines:
            failures.append(
                f"{family}: covered {covered}/{total} lines < required floor {min_lines} "
                f"(patterns={patterns})"
            )
    return (report, failures)


def run_coverage_gate(root: Path, base_env: dict[str, str], seed: str | None) -> None:
    """Builds and runs all fuzz suites with `-C instrument-coverage` and enforces `COVERAGE_GATES`."""
    profdata_bin, cov_bin = locate_llvm_tools()
    cov_env = dict(base_env)
    cov_env["RIZZDB_FUZZ_SMOKE_SECS"] = "1"
    if seed is not None:
        cov_env["RIZZDB_SEED"] = seed
    cov_env["CARGO_TARGET_DIR"] = str(root / "target" / "fuzz-cov")
    flags = "-C instrument-coverage"
    if sys.platform.startswith("linux"):
        for linker in ("mold", "lld"):
            if shutil.which(linker):
                flags = f"{flags} -C link-arg=-fuse-ld={linker}"
                break
    cov_env["RUSTFLAGS"] = flags
    cov_env.pop("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", None)

    with tempfile.TemporaryDirectory(prefix="rizzdb-fuzz-cov-") as tmp_dir:
        tmp = Path(tmp_dir)
        cov_env["LLVM_PROFILE_FILE"] = str(tmp / "fuzz-%p-%m.profraw")
        executables: list[str] = []

        for pkg, test_bin, test_filter in TARGET_SUITES:
            build_cmd = [
                "cargo",
                "test",
                "--no-run",
                "--message-format=json",
                "-p",
                pkg,
                "--test",
                test_bin,
            ]
            print(f"[fuzz-cov] building: {' '.join(build_cmd)}", flush=True)
            proc = subprocess.run(
                build_cmd,
                cwd=root,
                env=cov_env,
                check=True,
                capture_output=True,
                text=True,
            )
            exe_path: str | None = None
            for raw_line in proc.stdout.splitlines():
                if not raw_line.startswith("{"):
                    continue
                msg = json.loads(raw_line)
                if (
                    msg.get("reason") == "compiler-artifact"
                    and msg.get("target", {}).get("name") == test_bin
                    and msg.get("executable")
                ):
                    exe_path = str(msg["executable"])
            if not exe_path:
                raise RuntimeError(f"failed to locate compiled test binary for {pkg}::{test_bin}")
            executables.append(exe_path)

            run_cmd = [exe_path, test_filter, "--nocapture", "--test-threads=1"]
            print(f"[fuzz-cov] replaying corpus: {pkg}::{test_bin} ({test_filter})", flush=True)
            subprocess.run(run_cmd, cwd=root, env=cov_env, check=True)

        profraws = sorted(str(p) for p in tmp.glob("*.profraw"))
        if not profraws:
            raise RuntimeError("no .profraw files generated during instrumented fuzz replay")
        profdata_file = tmp / "merged.profdata"
        subprocess.run(
            [str(profdata_bin), "merge", "-sparse", *profraws, "-o", str(profdata_file)],
            cwd=root,
            check=True,
        )

        cov_cmd = [
            str(cov_bin),
            "export",
            "--summary-only",
            f"--instr-profile={profdata_file}",
            executables[0],
        ]
        for extra in executables[1:]:
            cov_cmd.extend(["--object", extra])
        cov_out = subprocess.check_output(cov_cmd, cwd=root, text=True)
        export_json = json.loads(cov_out)
        report, failures = evaluate_coverage_gates(export_json)
        for family, covered, total, floor in report:
            pct = (100.0 * covered / total) if total else 0.0
            print(
                f"[fuzz-cov] {family:18s}: {covered:5d}/{total:5d} lines ({pct:5.1f}%, floor={floor})",
                flush=True,
            )
        if failures:
            raise RuntimeError(
                "fuzz corpus coverage gate failed (corpus did not penetrate payload decoding):\n  "
                + "\n  ".join(failures)
            )
        print(
            f"[fuzz-cov] ok: all {len(report)} decoder families exceeded payload coverage floors",
            flush=True,
        )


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
    parser.add_argument(
        "--check-coverage",
        action="store_true",
        help="Also run `-C instrument-coverage` corpus replay and enforce per-decoder llvm-cov floors.",
    )
    parser.add_argument(
        "--coverage-only",
        action="store_true",
        help="Run only layout validation and the llvm-cov coverage gate (skip release-checked fuzz campaign).",
    )
    args = parser.parse_args(argv)
    if args.seconds_per_target < 1:
        parser.error("--seconds-per-target must be >= 1")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    validate_layout(REPO_ROOT)
    base_env = os.environ.copy()
    if not args.coverage_only:
        env = build_env(base_env, args.seconds_per_target, args.seed)
        cmds = build_commands(args.skip_cargo_fuzz_check)
        for cmd in cmds:
            print(f"[fuzz-smoke] running: {' '.join(cmd)}", flush=True)
            subprocess.run(cmd, cwd=REPO_ROOT, env=env, check=True)
        print(
            f"[fuzz-smoke] ok: all {len(EXPECTED_TARGETS)} targets passed "
            f"({args.seconds_per_target}s/target, profile=release-checked)",
            flush=True,
        )
    if args.check_coverage or args.coverage_only:
        run_coverage_gate(REPO_ROOT, base_env, args.seed)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
