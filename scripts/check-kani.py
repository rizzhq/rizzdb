#!/usr/bin/env python3
"""Run Kani formal verification harnesses with process-group cleanup and resource limits.

Spawns each crate's `cargo kani` invocation in its own POSIX process group (`start_new_session`)
and kills the entire process group on timeout, SIGINT/SIGTERM, or exit so `kani-driver`/`cbmc`
solver subprocesses can never be orphaned and leak RAM on developer or CI hosts.
"""

from __future__ import annotations

import argparse
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Ordered list matching `.github/workflows/nightly.yml` (`kani` job).
SUITES: list[tuple[str, list[str]]] = [
    ("rizzdb-wire", ["-p", "rizzdb-wire", "--target-dir", "target/kani"]),
    (
        "rizzdb-core",
        ["-p", "rizzdb-core", "--no-default-features", "--target-dir", "target/kani-core"],
    ),
    ("rizzdb-log", ["-p", "rizzdb-log", "--target-dir", "target/kani"]),
    ("rizzdb-lsm", ["-p", "rizzdb-lsm", "--target-dir", "target/kani"]),
    ("rizzdb-exec", ["-p", "rizzdb-exec", "--target-dir", "target/kani"]),
    ("rizzdb-index", ["-p", "rizzdb-index", "--target-dir", "target/kani"]),
    ("rizzdb-query", ["-p", "rizzdb-query", "--target-dir", "target/kani"]),
    (
        "rizzdb-server",
        ["-p", "rizzdb-server", "--no-default-features", "--target-dir", "target/kani-server"],
    ),
]


def kill_group(proc: subprocess.Popen[bytes] | subprocess.Popen[str]) -> None:
    """Terminate the child process group immediately so no CBMC solver survives."""
    try:
        pgid = os.getpgid(proc.pid)
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        pass


def build_command(
    extra_args: list[str],
    mem_limit_gib: float | None,
    harnesses: list[str] | None = None,
    exact: bool = False,
) -> list[str]:
    cmd = ["cargo", "kani", *extra_args, "--output-format", "terse"]
    for harness in harnesses or []:
        cmd.extend(["--harness", harness])
    if exact:
        cmd.append("--exact")
    if mem_limit_gib is not None and mem_limit_gib > 0:
        prlimit = shutil.which("prlimit")
        if prlimit:
            limit_bytes = int(mem_limit_gib * (1024**3))
            cmd = [prlimit, f"--as={limit_bytes}", "--", *cmd]
    return cmd


def run_suite(
    name: str,
    extra_args: list[str],
    timeout_s: int,
    mem_limit_gib: float | None,
    harnesses: list[str] | None = None,
    exact: bool = False,
) -> int:
    cmd = build_command(extra_args, mem_limit_gib, harnesses=harnesses, exact=exact)
    env = os.environ.copy()
    # Kani's instrumented rustc rejects custom linker RUSTFLAGS (e.g. `-fuse-ld=mold`).
    env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = ""
    print(f"=== kani: {name} ({' '.join(cmd)}) ===", flush=True)
    start = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=ROOT,
        env=env,
        start_new_session=True,
    )

    def _handle_signal(signum: int, _frame: object) -> None:
        kill_group(proc)
        sys.exit(128 + signum)

    prev_int = signal.signal(signal.SIGINT, _handle_signal)
    prev_term = signal.signal(signal.SIGTERM, _handle_signal)
    try:
        rc = proc.wait(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        print(
            f"kani: {name} TIMED OUT after {timeout_s}s; killing process group {proc.pid}",
            file=sys.stderr,
            flush=True,
        )
        kill_group(proc)
        return 124
    except BaseException:
        kill_group(proc)
        raise
    finally:
        signal.signal(signal.SIGINT, prev_int)
        signal.signal(signal.SIGTERM, prev_term)

    elapsed = time.monotonic() - start
    if rc != 0:
        print(f"kani: {name} FAILED (exit {rc}, {elapsed:.1f}s)", file=sys.stderr, flush=True)
    else:
        print(f"kani: {name} OK ({elapsed:.1f}s)", flush=True)
    return rc


def main(argv: list[str]) -> int:
    known = [name for name, _ in SUITES]
    parser = argparse.ArgumentParser(
        description="Run Kani harnesses with process-group cleanup and per-crate timeouts."
    )
    parser.add_argument(
        "--crates",
        help=f"comma-separated subset of crates to verify (default: {','.join(known)})",
    )
    parser.add_argument(
        "--harness",
        action="append",
        dest="harnesses",
        help="run only matching Kani harness name(s) (repeatable; requires a single crate via --crates)",
    )
    parser.add_argument(
        "--exact",
        action="store_true",
        help="pass --exact to cargo kani (requires --harness)",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=300,
        help="per-crate wall-clock timeout in seconds before SIGKILLing the process group (default: 300)",
    )
    parser.add_argument(
        "--mem-limit-gib",
        type=float,
        default=0.0,
        help="optional RLIMIT_AS memory cap in GiB per crate (0 = disabled; recommended 8 on devboxes)",
    )
    args = parser.parse_args(argv)

    selected = SUITES
    if args.crates:
        wanted = [c.strip() for c in args.crates.split(",") if c.strip()]
        unknown = [c for c in wanted if c not in known]
        if unknown:
            parser.error(f"unknown Kani crate(s): {', '.join(unknown)} (known: {', '.join(known)})")
        selected = [(n, a) for n, a in SUITES if n in wanted]

    if args.exact and not args.harnesses:
        parser.error("--exact requires --harness")
    if args.harnesses and len(selected) != 1:
        parser.error("--harness requires selecting a single crate via --crates")

    mem_cap = args.mem_limit_gib if args.mem_limit_gib > 0 else None
    for name, extra in selected:
        rc = run_suite(
            name,
            extra,
            args.timeout,
            mem_cap,
            harnesses=args.harnesses,
            exact=args.exact,
        )
        if rc != 0:
            return rc
    print(f"kani: all {len(selected)} crate(s) verified cleanly", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
