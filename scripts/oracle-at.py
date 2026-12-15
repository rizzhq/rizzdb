#!/usr/bin/env python3
"""Run an oracle's current tests on any given commits, one command, findings per commit.

    scripts/oracle-at.py resource 9afae87^ 9afae87 --seeds 2
    scripts/oracle-at.py type 57f4614 b51d1f8 --filter 'test(coalesce)'

For each commit the script:

1. makes (or resets) a detached git worktree of the commit under `--work-dir`, with its own
   `CARGO_TARGET_DIR` per commit (worktrees at different commits sharing one target directory
   produce bogus compile errors);
2. ports the oracle onto it: when the commit predates the oracle, the oracle's wiring (the diff
   of its introducing commit on the wiring paths, applied with `git apply --3way`), then the
   oracle's own files copied from `--oracle-rev` (default `HEAD`). A port that does not apply
   is reported for that commit, never resolved by guessing;
3. builds the tests (`cargo nextest run --no-run`), then runs them once per seed (`RIZZDB_SEED`);
4. prints the oracle's findings for the commit, deduplicated, with the log path.

The final table reads "found on the parent, gone on the fix" in one line per commit. The exit
code is 0 when every commit was ported, built and run (findings or not), 1 otherwise.
"""

from __future__ import annotations

import argparse
import itertools
import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_WORK_DIR = Path.home() / ".cache" / "rizzdb-oracle-at"


@dataclass(frozen=True)
class Oracle:
    """How to port and run one oracle."""

    # The commit that introduced the oracle: its diff on `wiring` is the port onto older commits.
    intro: str
    # A path that exists exactly when the oracle is present at a commit.
    marker: str
    # Paths whose part of the `intro` diff is the oracle's wiring into code it does not own.
    wiring: tuple[str, ...]
    # Files the oracle owns, copied whole from `--oracle-rev`.
    files: tuple[str, ...]
    # The `cargo nextest run` arguments that run the oracle's tests.
    nextest: tuple[str, ...]
    # One finding per match; group 1 is its text.
    finding: str
    # The finding's continuation lines (indented), kept with it.
    continuation: str = r"^\s+(?:SQL|reproduce): "


ORACLES: dict[str, Oracle] = {
    # ADR-0084: every SQL result is checked against its description (feature `testing`).
    "type": Oracle(
        intro="f51a8fb03e192980dd0bd563e1a7910f2a16c0d3",
        marker="crates/rizzdb-query/src/sql/agreement.rs",
        wiring=(
            "crates/rizzdb-core/Cargo.toml",
            "crates/rizzdb-core/src/batch.rs",
            "crates/rizzdb-core/src/result.rs",
            "crates/rizzdb-query/Cargo.toml",
            "crates/rizzdb-query/src/sql/mod.rs",
        ),
        files=("crates/rizzdb-query/src/sql/agreement.rs",),
        nextest=("-p", "rizzdb-query", "--profile", "ci"),
        finding=r"type/value agreement: (.*)$",
        continuation=r"^SQL: ",
    ),
    # ADR-0085: generated statements under a hard allocator cap and a deadline.
    "resource": Oracle(
        intro="4e26293",
        marker="crates/rizzdb-bench/tests/resource/main.rs",
        wiring=(".config/nextest.toml",),
        files=(
            "crates/rizzdb-bench/src/peak.rs",
            "crates/rizzdb-bench/tests/resource/main.rs",
        ),
        nextest=(
            "--cargo-profile",
            "release-checked",
            "-p",
            "rizzdb-bench",
            "--test",
            "resource",
        ),
        finding=r"^\s*(\w+ case \d+: .*)$",
    ),
}


class PortError(Exception):
    """The oracle cannot be ported onto a commit."""


def git(repo: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(repo), *args], capture_output=True, text=True, check=check
    )


def resolve(repo: Path, rev: str) -> str:
    out = git(
        repo, "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}", check=False
    )
    if out.returncode != 0:
        raise SystemExit(f"oracle-at: unknown commit {rev!r}")
    return out.stdout.strip()


def worktree(repo: Path, work_dir: Path, sha: str) -> Path:
    """A clean detached worktree of `sha` under `work_dir`, reused across runs."""
    wt = work_dir / f"wt-{sha[:12]}"
    if (wt / ".git").exists():
        git(wt, "reset", "--hard", "--quiet", sha)
        git(wt, "clean", "-fdxq")
    else:
        git(repo, "worktree", "prune")
        work_dir.mkdir(parents=True, exist_ok=True)
        git(repo, "worktree", "add", "--detach", "--quiet", str(wt), sha)
    return wt


def port(repo: Path, wt: Path, oracle: Oracle, oracle_rev: str) -> list[str]:
    """Ports `oracle` onto the worktree `wt`; returns what was done, raises `PortError`."""
    done = []
    if not (wt / oracle.marker).exists():
        intro = resolve(repo, oracle.intro)
        diff = git(repo, "diff", f"{intro}^", intro, "--", *oracle.wiring).stdout
        if diff:
            out = subprocess.run(
                ["git", "-C", str(wt), "apply", "--3way", "--whitespace=nowarn"],
                input=diff,
                capture_output=True,
                text=True,
                check=False,
            )
            if out.returncode != 0:
                lines = [
                    ln
                    for ln in out.stderr.splitlines()
                    if ln.strip() and "cleanly" not in ln
                ]
                raise PortError(
                    f"the wiring of {intro[:9]} does not apply: " + "; ".join(lines[:4])
                )
            done.append(f"wiring of {intro[:9]} applied")
    for path in oracle.files:
        out = subprocess.run(
            ["git", "-C", str(repo), "show", f"{oracle_rev}:{path}"],
            capture_output=True,
            check=False,
        )
        if out.returncode != 0:
            raise PortError(f"{path} is not in {oracle_rev}")
        dst = wt / path
        dst.parent.mkdir(parents=True, exist_ok=True)
        if not dst.exists() or dst.read_bytes() != out.stdout:
            dst.write_bytes(out.stdout)
            done.append(f"{path} copied")
    return done


def findings(oracle: Oracle, text: str) -> list[str]:
    """The oracle's findings in a test log, deduplicated, each with its continuation lines."""
    pat, cont = re.compile(oracle.finding), re.compile(oracle.continuation)
    out: list[str] = []
    cur: list[str] | None = None
    for line in text.splitlines():
        m = pat.search(line)
        if m:
            cur = [m.group(1).strip()]
            out.append("")
        elif cur is not None and cont.search(line):
            cur.append("  " + line.strip())
        else:
            cur = None
        if cur is not None:
            out[-1] = "\n".join(cur)
    seen: dict[str, None] = {}
    for f in out:
        seen.setdefault(f, None)
    return list(seen)


@dataclass
class Outcome:
    sha: str
    status: str  # "ran", "port failed", "build failed"
    detail: str = ""
    found: list[str] = field(default_factory=list)
    logs: list[Path] = field(default_factory=list)


def run_commit(
    repo: Path, work_dir: Path, oracle_name: str, sha: str, args: argparse.Namespace
) -> Outcome:
    oracle = ORACLES[oracle_name]
    wt = worktree(repo, work_dir, sha)
    try:
        steps = port(repo, wt, oracle, args.oracle_rev)
    except PortError as e:
        return Outcome(sha, "port failed", str(e))
    print(
        f"[{sha[:9]}] port: {', '.join(steps) or 'oracle already present'}", flush=True
    )
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(work_dir / f"target-{sha[:12]}")
    env.pop("RIZZDB_SEED", None)
    nextest = ["cargo", "nextest", "run", *oracle.nextest]
    if args.filter:
        nextest += ["-E", args.filter]
    logs_dir = work_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)
    build_log = logs_dir / f"{oracle_name}-{sha[:12]}-build.log"
    print(f"[{sha[:9]}] build (log {build_log})", flush=True)
    with build_log.open("w") as log:
        built = subprocess.run(
            [*nextest, "--no-run"],
            cwd=wt,
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            check=False,
        )
    if built.returncode != 0:
        errors = [
            ln
            for ln in build_log.read_text(errors="replace").splitlines()
            if ln.startswith("error")
        ]
        return Outcome(sha, "build failed", "; ".join(errors[:3]), logs=[build_log])
    outcome = Outcome(sha, "ran")
    for seed in args.seeds or [None]:
        run_env = dict(env)
        tag = "default-seed"
        if seed is not None:
            run_env["RIZZDB_SEED"] = str(seed)
            tag = f"seed-{seed}"
        log_path = logs_dir / f"{oracle_name}-{sha[:12]}-{tag}.log"
        print(f"[{sha[:9]}] run {tag} (log {log_path})", flush=True)
        with log_path.open("w") as log:
            subprocess.run(
                [*nextest, "--no-fail-fast"],
                cwd=wt,
                env=run_env,
                stdout=log,
                stderr=subprocess.STDOUT,
                check=False,
            )
        outcome.logs.append(log_path)
        text = log_path.read_text(errors="replace")
        if "no tests to run" in text:
            outcome.detail = "no test matched: the run checked nothing"
        for f in findings(oracle, text):
            if f not in outcome.found:
                outcome.found.append(f)
    return outcome


def report(oracle_name: str, outcomes: list[Outcome], show: int) -> str:
    lines = [f"== {oracle_name} oracle =="]
    for o in outcomes:
        if o.status == "ran":
            head = f"{o.sha[:9]}  {len(o.found)} finding(s)"
            if o.detail:
                head += f" ({o.detail})"
        else:
            head = f"{o.sha[:9]}  {o.status}: {o.detail}"
        lines.append(head)
        for f in o.found[:show]:
            lines.append("    " + f.replace("\n", "\n    "))
        if len(o.found) > show:
            lines.append(f"    ... {len(o.found) - show} more")
        for p in o.logs:
            lines.append(f"    log: {p}")
    ran = [o for o in outcomes if o.status == "ran"]
    if len(ran) > 1:
        lines.append("== between commits ==")
        for prev, cur in itertools.pairwise(ran):
            a, b = set(map(heading, prev.found)), set(map(heading, cur.found))
            lines.append(
                f"{prev.sha[:9]} -> {cur.sha[:9]}: {len(a - b)} gone, {len(b - a)} new, "
                f"{len(a & b)} on both"
            )
    return "\n".join(lines)


def heading(finding: str) -> str:
    """A finding's identity across commits: its first line."""
    return finding.split("\n", 1)[0]


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__.split("\n\n")[0],
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("oracle", choices=sorted(ORACLES))
    p.add_argument("commits", nargs="+", help="commits to run the oracle on, in order")
    p.add_argument(
        "--seeds", type=int, nargs="*", default=[], help="RIZZDB_SEED values"
    )
    p.add_argument(
        "--filter", help="a nextest filterset (`-E`) narrowing the oracle's tests"
    )
    p.add_argument(
        "--oracle-rev", default="HEAD", help="revision to take the oracle from"
    )
    p.add_argument("--work-dir", type=Path, default=DEFAULT_WORK_DIR)
    p.add_argument("--show", type=int, default=10, help="findings printed per commit")
    args = p.parse_args(argv)
    args.oracle_rev = resolve(ROOT, args.oracle_rev)
    shas = [resolve(ROOT, c) for c in args.commits]
    outcomes = [run_commit(ROOT, args.work_dir, args.oracle, sha, args) for sha in shas]
    print(report(args.oracle, outcomes, args.show))
    return 0 if all(o.status == "ran" for o in outcomes) else 1


if __name__ == "__main__":
    sys.exit(main())
