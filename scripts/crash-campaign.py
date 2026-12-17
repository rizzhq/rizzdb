#!/usr/bin/env python3
"""Run a 300-case randomized crash-recovery campaign (`rizzdb-experiment crash`).

Executes 50 seeds from FIRST_SEED x storage {reference, lsm, column} x {0 %, 50 %} `Async`
commits, each running `rizzdb-experiment crash --rows 300 --iterations 2` with the backup stream
on, built with `--profile release-checked` (debug assertions on) and `--features verify` (for
fault-injection hooks). Runs are sequential, each under a timeout (a run still going after the
limit is terminated, and killed 10 s later if it ignores that; it counts as failed, "timed out").
Writes one output file per run and `summary.txt` (passed and failed counts, each failing run's
command line) into OUT_DIR, and exits non-zero if any run failed. `summary.txt` is rewritten after
every seed (its status line says "in progress" until the end), so a campaign cut off from outside
leaves the counts so far; a build failure writes it too. The build and the runs use the same target
directory (`CARGO_TARGET_DIR`, else `target/`, passed to cargo as `--target-dir`), so a stale
binary is never run.

Usage: scripts/crash-campaign.py [FIRST_SEED] [OUT_DIR]
  defaults: FIRST_SEED 1, OUT_DIR target/crash-campaign (git ignores target/)
  CRASH_CAMPAIGN_TIMEOUT: the per-run limit in seconds (default 600; a run takes ~2 s)
  CRASH_CAMPAIGN_SEEDS: the number of seeds (default 50; fewer only to test this script)
"""

from __future__ import annotations

import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STORAGES = ["reference", "lsm", "column"]
ASYNCS = [0, 50]
ARGS = ["--rows", "300", "--iterations", "2"]
KILL_GRACE = 10
DIRTY_PATHS = [
    "crates",
    "tests/model",
    "tests/seed",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
]


def run_one(cmd: list[str], out: Path, limit: float, kill_grace: float = KILL_GRACE):
    """Runs `cmd` with its output in `out`. Returns (status, timed_out): the shell-style exit
    status (128 + signal for a signal), and whether the limit was hit (SIGTERM, then SIGKILL
    after `kill_grace` seconds if it is still alive)."""
    with open(out, "wb") as f:
        try:
            proc = subprocess.Popen(cmd, stdout=f, stderr=subprocess.STDOUT, start_new_session=True)
        except OSError as e:
            f.write(f"{e}\n".encode())
            return 127, False
        timed_out = False
        try:
            proc.wait(timeout=limit)
        except subprocess.TimeoutExpired:
            timed_out = True
            _signal_group(proc, signal.SIGTERM)
            try:
                proc.wait(timeout=kill_grace)
            except subprocess.TimeoutExpired:
                _signal_group(proc, signal.SIGKILL)
                proc.wait()
    rc = proc.returncode
    return (128 - rc if rc < 0 else rc), timed_out


def _signal_group(proc: subprocess.Popen, sig: int) -> None:
    try:
        os.killpg(proc.pid, sig)
    except OSError:
        try:
            proc.send_signal(sig)
        except OSError:
            pass


def build(target: Path) -> tuple[int, str]:
    cmd = [
        "cargo",
        "build",
        "--quiet",
        "--profile",
        "release-checked",
        "--target-dir",
        str(target),
        "-p",
        "rizzdb-bench",
        "--bin",
        "rizzdb-experiment",
        "--features",
        "verify",
    ]
    try:
        status = subprocess.run(cmd, cwd=ROOT, check=False).returncode
    except OSError:
        status = 127
    return status, " ".join(cmd)


def git_out(*args: str) -> str | None:
    try:
        p = subprocess.run(
            ["git", "-C", str(ROOT), *args], capture_output=True, text=True, check=False
        )
    except OSError:
        return None
    return p.stdout.strip() if p.returncode == 0 else None


def parse_int(name: str, value: str, pattern: str) -> int:
    if not re.fullmatch(pattern, value):
        raise ValueError(name)
    return int(value, 10)


def main(argv: list[str], env=None) -> int:
    env = os.environ if env is None else env
    first_s = argv[0] if argv else "1"
    out = Path(argv[1]) if len(argv) > 1 and argv[1] else ROOT / "target" / "crash-campaign"
    seeds_s = env.get("CRASH_CAMPAIGN_SEEDS", "50")
    limit_s = env.get("CRASH_CAMPAIGN_TIMEOUT", "600")

    if not re.fullmatch(r"[0-9]{1,18}", first_s):
        print(
            f"crash-campaign: FIRST_SEED must be a non-negative integer, got '{first_s}'",
            file=sys.stderr,
        )
        return 2
    first = int(first_s, 10)  # a leading zero is decimal
    for var, val in (("CRASH_CAMPAIGN_SEEDS", seeds_s), ("CRASH_CAMPAIGN_TIMEOUT", limit_s)):
        if not re.fullmatch(r"[1-9][0-9]{0,5}", val):
            print(f"crash-campaign: {var} must be a positive integer, got '{val}'", file=sys.stderr)
            return 2
    seeds, limit = int(seeds_s), int(limit_s)
    last = first + seeds - 1

    target = Path(env.get("CARGO_TARGET_DIR") or ROOT / "target")
    if not target.is_absolute():
        target = ROOT / target
    binary = target / "release-checked" / "rizzdb-experiment"

    try:
        out.mkdir(parents=True, exist_ok=True)
    except OSError as e:
        print(f"crash-campaign: {e}", file=sys.stderr)
        return 2
    # Only what an earlier campaign wrote is removed.
    for old in [*out.glob("run-*.txt"), out / "summary.txt"]:
        old.unlink(missing_ok=True)

    commit = git_out("rev-parse", "HEAD") or "unknown"
    dirty = ""
    if git_out("status", "--porcelain", "--untracked-files=no", "--", *DIRTY_PATHS):
        dirty = (
            " (with uncommitted changes under crates/, tests/model, tests/seed, "
            "Cargo.toml, Cargo.lock or rust-toolchain.toml)"
        )
    start = time.time()
    passed = failed = 0
    failures: list[str] = []

    def summary(status: str) -> None:
        lines = [
            (
                f"crash campaign: seeds {first}-{last} x storage {{{' '.join(STORAGES)}}} x async "
                f"{{{' '.join(map(str, ASYNCS))}}} %, {' '.join(ARGS)}, backups on, per-run limit "
                f"{limit} s"
            ),
            f"binary: rizzdb-experiment, profile release-checked, commit {commit}{dirty}",
            f"status: {status}",
            (
                f"runs: {passed + failed}, passed: {passed}, failed: {failed}, elapsed: "
                f"{int(time.time() - start)} s"
            ),
            *failures,
        ]
        (out / "summary.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")

    try:
        shown = target.relative_to(ROOT)
    except ValueError:
        shown = target
    print(f"crash-campaign: building rizzdb-experiment (release-checked) into {shown}")
    status, cmdline = build(target)
    if status != 0 or not (binary.is_file() and os.access(binary, os.X_OK)):
        why = f"exit {status}" if status != 0 else f"exit 0, but no binary at {binary}"
        failures.append(f"BUILD FAILED: {cmdline} ({why})")
        summary("build failed, no run started")
        print("crash-campaign: build failed", file=sys.stderr)
        print((out / "summary.txt").read_text(encoding="utf-8"), end="")
        return 2

    for seed in range(first, last + 1):
        for storage in STORAGES:
            for pct in ASYNCS:
                name = f"run-{storage}-async{pct}-seed{seed}.txt"
                cmd = [
                    "crash",
                    "--storage",
                    storage,
                    "--seed",
                    str(seed),
                    "--async-percent",
                    str(pct),
                    *ARGS,
                ]
                code, timed_out = run_one([str(binary), *cmd], out / name, limit)
                if code == 0 and not timed_out:
                    passed += 1
                    continue
                failed += 1
                why = f"timed out after {limit} s" if timed_out else f"exit {code}"
                failures.append(
                    f"FAILED seed {seed}: rizzdb-experiment {' '.join(cmd)} ({why}; output {name})"
                )
                print(
                    f"crash-campaign: FAILED seed {seed}, {storage}, async {pct} % ({why})",
                    file=sys.stderr,
                )
        summary(f"in progress (seed {seed} of {first}-{last} done)")
        print(f"crash-campaign: seed {seed} done ({passed} passed, {failed} failed)")

    summary("complete")
    print((out / "summary.txt").read_text(encoding="utf-8"), end="")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
