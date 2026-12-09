#!/usr/bin/env python3
"""Wait for GitHub Actions runs triggered by a push to `main` (including downstream
`workflow_run` jobs such as `Deploy demo`) and exit with an actionable failure report.

Designed to run in the background right after `git push` so the pushing agent session
is woken up automatically when CI/deploy finishes or fails — spending zero model tokens
while waiting.

Exit codes:
  0  All triggered workflows passed (or no push workflows triggered within --appear-timeout).
  1  At least one workflow failed (summary + failed jobs/steps + tail of failed logs printed).
  2  Timeout reached or `gh` CLI unavailable / failed repeatedly.
  3  No workflow failed, but at least one was cancelled/stale (typically superseded by a newer push).
  4  (`--once` only) Workflows are still in progress or awaiting a downstream `workflow_run`.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

PUSH_EVENTS = frozenset({"push", "workflow_run"})
# Workflows triggered via `on: workflow_run` after a successful `push` run of their upstream.
FOLLOW_UPS: dict[str, tuple[str, ...]] = {
    "CI": ("Deploy demo",),
}

PASS_CONCLUSIONS = frozenset({"success", "skipped", "neutral"})
CANCEL_CONCLUSIONS = frozenset({"cancelled", "stale"})
FAIL_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure", "action_required"})

RUN_FIELDS = "databaseId,workflowName,event,status,conclusion,url,createdAt"
HEX40_RE = re.compile(r"^[0-9a-fA-F]{40}$")


@dataclass(frozen=True)
class WorkflowRun:
    database_id: int
    workflow_name: str
    event: str
    status: str
    conclusion: str
    url: str
    created_at: str

    @property
    def completed(self) -> bool:
        return self.status == "completed"

    @property
    def failed(self) -> bool:
        if not self.completed:
            return False
        return self.conclusion not in PASS_CONCLUSIONS and self.conclusion not in CANCEL_CONCLUSIONS

    @property
    def cancelled(self) -> bool:
        return self.completed and self.conclusion in CANCEL_CONCLUSIONS

    @property
    def passed(self) -> bool:
        return self.completed and self.conclusion in PASS_CONCLUSIONS


def parse_runs(raw: list[dict[str, Any]]) -> list[WorkflowRun]:
    runs: list[WorkflowRun] = []
    for item in raw:
        runs.append(
            WorkflowRun(
                database_id=int(item["databaseId"]),
                workflow_name=str(item.get("workflowName") or ""),
                event=str(item.get("event") or ""),
                status=str(item.get("status") or ""),
                conclusion=str(item.get("conclusion") or ""),
                url=str(item.get("url") or ""),
                created_at=str(item.get("createdAt") or ""),
            )
        )
    return runs


def select_push_runs(runs: list[WorkflowRun], *, all_events: bool = False) -> list[WorkflowRun]:
    """Filter to push-driven runs (including downstream `workflow_run`) and keep the latest
    run per workflow name."""
    latest: dict[str, WorkflowRun] = {}
    for run in runs:
        if not all_events and run.event not in PUSH_EVENTS:
            continue
        prev = latest.get(run.workflow_name)
        if prev is None or (run.database_id, run.created_at) > (prev.database_id, prev.created_at):
            latest[run.workflow_name] = run
    return sorted(latest.values(), key=lambda r: (r.workflow_name, r.database_id))


def missing_follow_ups(
    runs: list[WorkflowRun],
    follow_ups: dict[str, tuple[str, ...]] = FOLLOW_UPS,
) -> list[str]:
    """Return downstream workflow names expected after a successful `push` upstream run
    that have not appeared yet."""
    by_name = {r.workflow_name: r for r in runs}
    missing: list[str] = []
    for upstream, downstreams in follow_ups.items():
        up = by_name.get(upstream)
        if up is None or up.event != "push" or not up.passed:
            continue
        for down in downstreams:
            if down not in by_name:
                missing.append(down)
    return missing


def resolve_commit(ref: str) -> str:
    proc = subprocess.run(
        ["git", "rev-parse", ref],
        check=False,
        capture_output=True,
        text=True,
    )
    if proc.returncode == 0:
        sha = proc.stdout.strip()
        if sha:
            return sha
    if HEX40_RE.match(ref):
        return ref.lower()
    err = proc.stderr.strip() or f"could not resolve ref '{ref}'"
    raise RuntimeError(f"git rev-parse {ref}: {err}")


class GhCli:
    def __init__(self, repo: str | None = None) -> None:
        self._repo = repo

    def _base(self, *args: str) -> list[str]:
        cmd = ["gh", *args]
        if self._repo:
            cmd.extend(["-R", self._repo])
        return cmd

    def list_runs(self, sha: str) -> list[WorkflowRun]:
        cmd = self._base("run", "list", "--commit", sha, "--limit", "30", "--json", RUN_FIELDS)
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            raise RuntimeError(f"gh run list failed: {detail}")
        data = json.loads(proc.stdout or "[]")
        return parse_runs(data)

    def failed_jobs_summary(self, run_id: int) -> list[str]:
        cmd = self._base("run", "view", str(run_id), "--json", "jobs")
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            return []
        try:
            payload = json.loads(proc.stdout or "{}")
        except json.JSONDecodeError:
            return []
        lines: list[str] = []
        for job in payload.get("jobs", []):
            conclusion = str(job.get("conclusion") or "")
            if conclusion in PASS_CONCLUSIONS or conclusion == "":
                continue
            job_name = str(job.get("name") or "unknown")
            failed_steps = [
                str(step.get("name") or "")
                for step in job.get("steps", [])
                if str(step.get("conclusion") or "") not in PASS_CONCLUSIONS
                and str(step.get("conclusion") or "") != ""
            ]
            if failed_steps:
                lines.append(f"  job '{job_name}' ({conclusion}): failed steps: {', '.join(failed_steps)}")
            else:
                lines.append(f"  job '{job_name}' ({conclusion})")
        return lines

    def failed_log_tail(self, run_id: int, max_lines: int) -> list[str]:
        if max_lines <= 0:
            return []
        cmd = self._base("run", "view", str(run_id), "--log-failed")
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            return []
        lines = proc.stdout.splitlines()
        if len(lines) > max_lines:
            omitted = len(lines) - max_lines
            return [f"  ... ({omitted} earlier lines omitted; run `gh run view {run_id} --log-failed`) ..."] + lines[
                -max_lines:
            ]
        return lines


def format_summary(sha: str, runs: list[WorkflowRun]) -> list[str]:
    short = sha[:7]
    lines = [f"watch-ci: commit {short} ({len(runs)} workflow run(s)):"]
    for r in runs:
        outcome = r.conclusion if r.completed else r.status
        lines.append(f"  - {r.workflow_name} [{r.event}]: {outcome} (id={r.database_id}) {r.url}")
    return lines


def format_failure_report(
    sha: str,
    runs: list[WorkflowRun],
    *,
    jobs_fn: Callable[[int], list[str]],
    log_fn: Callable[[int, int], list[str]],
    max_log_lines: int,
) -> list[str]:
    lines = format_summary(sha, runs)
    for r in runs:
        if not r.failed:
            continue
        lines.append("")
        lines.append(f"FAILED: {r.workflow_name} (id={r.database_id}, conclusion={r.conclusion})")
        lines.append(f"  inspect: gh run view {r.database_id} --log-failed")
        lines.extend(jobs_fn(r.database_id))
        tail = log_fn(r.database_id, max_log_lines)
        if tail:
            lines.append("  --- failed log tail ---")
            lines.extend(tail)
    return lines


def watch(
    sha: str,
    *,
    list_runs: Callable[[str], list[WorkflowRun]],
    jobs_fn: Callable[[int], list[str]],
    log_fn: Callable[[int, int], list[str]],
    interval: float = 20.0,
    appear_timeout: float = 60.0,
    follow_up_grace: float = 90.0,
    timeout: float = 2700.0,
    wait_all: bool = False,
    once: bool = False,
    all_events: bool = False,
    max_log_lines: int = 120,
    max_gh_errors: int = 3,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> tuple[int, list[str]]:
    start = clock()
    follow_up_since: float | None = None
    consecutive_errors = 0

    while True:
        now = clock()
        try:
            raw_runs = list_runs(sha)
            consecutive_errors = 0
        except RuntimeError as exc:
            consecutive_errors += 1
            if once or consecutive_errors >= max_gh_errors:
                return 2, [f"watch-ci: {exc}"]
            if now - start >= timeout:
                return 2, [f"watch-ci: timed out after {int(now - start)}s (last error: {exc})"]
            sleep(min(interval, max(0.0, timeout - (now - start))))
            continue

        runs = select_push_runs(raw_runs, all_events=all_events)
        failed = [r for r in runs if r.failed]
        in_progress = [r for r in runs if not r.completed]
        cancelled = [r for r in runs if r.cancelled]
        missing_down = missing_follow_ups(runs)

        # Fail fast unless --wait-all is set.
        if failed and (not wait_all or not in_progress):
            return 1, format_failure_report(
                sha,
                runs,
                jobs_fn=jobs_fn,
                log_fn=log_fn,
                max_log_lines=max_log_lines,
            )

        if not runs:
            if once or (now - start) >= appear_timeout:
                return 0, [f"watch-ci: no push workflows triggered for {sha[:7]}"]
        elif not in_progress:
            if missing_down:
                if once:
                    lines = format_summary(sha, runs)
                    lines.append(f"watch-ci: waiting for downstream workflow(s): {', '.join(missing_down)}")
                    return 4, lines
                if follow_up_since is None:
                    follow_up_since = now
                elif (now - follow_up_since) >= follow_up_grace:
                    # Downstream never appeared (e.g. skipped or workflow changed); finalize now.
                    if cancelled:
                        lines = format_summary(sha, runs)
                        lines.append(f"watch-ci: cancelled (superseded?) for {sha[:7]}")
                        return 3, lines
                    lines = format_summary(sha, runs)
                    lines.append(f"watch-ci: all {len(runs)} workflow(s) passed for {sha[:7]}")
                    return 0, lines
            else:
                if cancelled:
                    lines = format_summary(sha, runs)
                    lines.append(f"watch-ci: cancelled (superseded?) for {sha[:7]}")
                    return 3, lines
                lines = format_summary(sha, runs)
                lines.append(f"watch-ci: all {len(runs)} workflow(s) passed for {sha[:7]}")
                return 0, lines
        else:
            # Reset follow-up timer whenever a new run is active (including a downstream that appeared).
            if not missing_down:
                follow_up_since = None
            if once:
                lines = format_summary(sha, runs)
                lines.append(f"watch-ci: {len(in_progress)} workflow(s) still running for {sha[:7]}")
                return 4, lines

        elapsed = clock() - start
        if elapsed >= timeout:
            lines = format_summary(sha, runs)
            lines.append(f"watch-ci: timed out after {int(elapsed)}s for {sha[:7]}")
            return 2, lines

        remaining = timeout - elapsed
        step = min(interval, remaining)
        if not runs:
            step = min(step, max(1.0, appear_timeout - elapsed))
        elif not in_progress and missing_down and follow_up_since is not None:
            step = min(step, max(1.0, follow_up_grace - (clock() - follow_up_since)))
        sleep(max(0.0, step))


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Wait for push-triggered GitHub Actions workflows (including Deploy demo) for a commit."
    )
    p.add_argument("commit", nargs="?", default="HEAD", help="Git ref or 40-char SHA to watch (default: HEAD).")
    p.add_argument("--interval", type=float, default=20.0, help="Poll interval in seconds (default: 20).")
    p.add_argument(
        "--appear-timeout",
        type=float,
        default=60.0,
        help="Seconds to wait for initial push workflows to appear (default: 60).",
    )
    p.add_argument(
        "--follow-up-grace",
        type=float,
        default=90.0,
        help="Seconds to wait for downstream workflow_run jobs (Deploy demo) after CI succeeds (default: 90).",
    )
    p.add_argument(
        "--timeout",
        type=float,
        default=2700.0,
        help="Maximum total wait time in seconds (default: 2700).",
    )
    p.add_argument(
        "--wait-all",
        action="store_true",
        help="Wait for remaining workflows even after one fails (default: fail fast).",
    )
    p.add_argument(
        "--once",
        action="store_true",
        help="Inspect current status once and exit without polling.",
    )
    p.add_argument(
        "--all-events",
        action="store_true",
        help="Include non-push events (workflow_dispatch, schedule) matching this commit.",
    )
    p.add_argument(
        "--max-log-lines",
        type=int,
        default=120,
        help="Max failed log lines to print per failed run (default: 120; 0 disables).",
    )
    p.add_argument("--repo", default=None, help="Optional OWNER/REPO passed to `gh -R`.")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if shutil.which("gh") is None:
        print("watch-ci: 'gh' CLI is not installed or not on PATH", file=sys.stderr)
        return 2
    try:
        sha = resolve_commit(args.commit)
    except RuntimeError as exc:
        print(f"watch-ci: {exc}", file=sys.stderr)
        return 2

    gh = GhCli(repo=args.repo)
    code, lines = watch(
        sha,
        list_runs=gh.list_runs,
        jobs_fn=gh.failed_jobs_summary,
        log_fn=gh.failed_log_tail,
        interval=args.interval,
        appear_timeout=args.appear_timeout,
        follow_up_grace=args.follow_up_grace,
        timeout=args.timeout,
        wait_all=args.wait_all,
        once=args.once,
        all_events=args.all_events,
        max_log_lines=args.max_log_lines,
    )
    stream = sys.stdout if code == 0 else sys.stderr
    for line in lines:
        print(line, file=stream)
    return code


if __name__ == "__main__":
    sys.exit(main())
