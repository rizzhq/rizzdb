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
  5  The push workflows passed, but the latest completed `nightly.yml` run on `main` has a
     failed job (report printed). A job GitHub cancelled before any step ran (no runner) is
     only a warning.

A commit that triggers no `CI` run (docs, records or scripts only) also waits for the nearest
ancestor commit that did, so a docs-only follow-up cannot report success while its parent's code
checks are still running.
"""

from __future__ import annotations

import argparse
import datetime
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
FOLLOW_UP_UPSTREAM: dict[str, str] = {
    down: up for up, downs in FOLLOW_UPS.items() for down in downs
}

CODE_WORKFLOW = "CI"
NIGHTLY_WORKFLOW = "nightly.yml"
# Ancestors searched for the nearest commit with a `CI` run.
CODE_ANCESTOR_DEPTH = 20

PASS_CONCLUSIONS = frozenset({"success", "skipped", "neutral"})
CANCEL_CONCLUSIONS = frozenset({"cancelled", "stale"})
FAIL_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure", "action_required"})

RUN_FIELDS = (
    "databaseId,workflowName,event,status,conclusion,url,createdAt,updatedAt,displayTitle,headSha"
)
HEX40_RE = re.compile(r"^[0-9a-fA-F]{40}$")
EMBEDDED_SHA_RE = re.compile(r"\b[0-9a-fA-F]{40}\b")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


@dataclass(frozen=True)
class WorkflowRun:
    database_id: int
    workflow_name: str
    event: str
    status: str
    conclusion: str
    url: str
    created_at: str
    updated_at: str = ""
    display_title: str = ""
    head_sha: str = ""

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


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def embedded_shas(text: str) -> list[str]:
    return [m.lower() for m in EMBEDDED_SHA_RE.findall(text)]


def parse_iso_timestamp(ts: str) -> float | None:
    if not ts:
        return None
    try:
        return datetime.datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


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
                updated_at=str(item.get("updatedAt") or ""),
                display_title=str(item.get("displayTitle") or ""),
                head_sha=str(item.get("headSha") or ""),
            )
        )
    return runs


def select_push_runs(
    runs: list[WorkflowRun],
    *,
    all_events: bool = False,
    sha: str = "",
) -> list[WorkflowRun]:
    """Filter to push-driven runs (including matching downstream `workflow_run`s) and keep the
    latest run per workflow name.

    GitHub sets `headSha` on `workflow_run` runs to the current default-branch tip when the
    upstream workflow finishes, which may be a newer commit that did not trigger the upstream
    workflow itself. Ignoring a known downstream `workflow_run` unless its upstream `push` run
    also exists on this commit (and any SHA embedded in `display_title` matches `sha`) prevents
    attaching a foreign deploy to an unrelated commit.
    """
    push_workflows = {r.workflow_name for r in runs if r.event == "push"}
    want_sha = sha.lower()
    latest: dict[str, WorkflowRun] = {}
    for run in runs:
        if not all_events:
            if run.event not in PUSH_EVENTS:
                continue
            if run.event == "workflow_run":
                upstream = FOLLOW_UP_UPSTREAM.get(run.workflow_name)
                if upstream is not None and upstream not in push_workflows:
                    continue
                if want_sha:
                    title_shas = embedded_shas(run.display_title)
                    if title_shas and want_sha not in title_shas:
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


def match_follow_up_run(
    sha: str,
    downstream_name: str,
    upstream: WorkflowRun,
    candidates: list[WorkflowRun],
    *,
    grace: float = 90.0,
) -> WorkflowRun | None:
    """Match the downstream `workflow_run` triggered by `upstream` for `sha`.

    1. Exact match: a candidate whose `display_title` embeds `sha` (via `run-name` in
       `deploy-demo.yml`), picking the newest run if multiple exist.
    2. Fallback (for runs without a SHA in `display_title`): prefer exact `head_sha == sha`,
       otherwise the earliest candidate created within `[-5s, grace]` of `upstream.updated_at`.
    """
    want_sha = sha.lower()
    eligible = [
        r for r in candidates if r.event == "workflow_run" and r.workflow_name == downstream_name
    ]
    if not eligible:
        return None

    exact = [r for r in eligible if want_sha in embedded_shas(r.display_title)]
    if exact:
        return max(exact, key=lambda r: (r.database_id, r.created_at))

    untagged = [r for r in eligible if not embedded_shas(r.display_title)]
    if not untagged:
        return None

    same_head = [r for r in untagged if r.head_sha.lower() == want_sha]
    if same_head:
        return max(same_head, key=lambda r: (r.database_id, r.created_at))

    up_ts = parse_iso_timestamp(upstream.updated_at or upstream.created_at)
    if up_ts is None:
        return None
    window = []
    for r in untagged:
        cand_ts = parse_iso_timestamp(r.created_at)
        if cand_ts is not None and -5.0 <= (cand_ts - up_ts) <= grace:
            window.append((cand_ts, r.database_id, r))
    if not window:
        return None
    window.sort(key=lambda item: (item[0], item[1]))
    return window[0][2]


def nightly_verdict(jobs: list[dict[str, Any]]) -> tuple[list[str], list[str]]:
    """Split a scheduled/dispatch workflow run's jobs (e.g. `nightly.yml` or `macos-smoke.yml`)
    into failures and warnings.

    A job GitHub cancelled before any step ran had no runner (e.g. no free macOS runner): that is a
    warning, not a failure of the code. A job cancelled after it started (e.g. `timeout-minutes`)
    is a failure.
    """
    failed: list[str] = []
    warnings: list[str] = []
    for job in jobs:
        conclusion = str(job.get("conclusion") or "")
        name = str(job.get("name") or "unknown")
        if conclusion in FAIL_CONCLUSIONS:
            failed.append(f"  job '{name}' ({conclusion})")
        elif conclusion in CANCEL_CONCLUSIONS:
            ran = [
                st
                for st in job.get("steps", [])
                if str(st.get("conclusion") or "") not in ("", "skipped")
            ]
            if ran:
                failed.append(f"  job '{name}' ({conclusion} after it started)")
            else:
                warnings.append(f"  job '{name}' was cancelled before any step ran (no runner?)")
    return failed, warnings


def nearest_code_ancestor(
    sha: str, has_code_run: Callable[[str], bool], ancestors: list[str]
) -> str | None:
    """Return the nearest ancestor with a `CI` run when `sha` itself has none."""
    if has_code_run(sha):
        return None
    return next((a for a in ancestors if has_code_run(a)), None)


def ancestors_of(sha: str, depth: int = CODE_ANCESTOR_DEPTH) -> list[str]:
    proc = subprocess.run(
        ["git", "rev-list", f"--max-count={depth}", f"{sha}^"],
        check=False,
        capture_output=True,
        text=True,
    )
    return proc.stdout.split() if proc.returncode == 0 else []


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


def tail_lines(lines: list[str], max_lines: int, run_id: int) -> list[str]:
    if max_lines <= 0:
        return []
    if len(lines) > max_lines:
        omitted = len(lines) - max_lines
        return [
            f"  ... ({omitted} earlier lines omitted; run `gh run view {run_id} --log-failed`) ..."
        ] + lines[-max_lines:]
    return lines


class GhCli:
    def __init__(
        self, repo: str | None = None, *, sleep: Callable[[float], None] = time.sleep
    ) -> None:
        self._repo = repo
        self._sleep = sleep

    def _base(self, *args: str) -> list[str]:
        cmd = ["gh", *args]
        if self._repo:
            cmd.extend(["-R", self._repo])
        return cmd

    def _repo_api_prefix(self) -> str:
        return f"repos/{self._repo}" if self._repo else "repos/{owner}/{repo}"

    def list_runs(self, sha: str) -> list[WorkflowRun]:
        cmd = self._base("run", "list", "--commit", sha, "--limit", "30", "--json", RUN_FIELDS)
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            raise RuntimeError(f"gh run list failed: {detail}")
        data = json.loads(proc.stdout or "[]")
        return parse_runs(data)

    def list_follow_up_runs(self, workflow_name: str) -> list[WorkflowRun]:
        cmd = self._base(
            "run",
            "list",
            "--workflow",
            workflow_name,
            "--branch",
            "main",
            "--event",
            "workflow_run",
            "--limit",
            "10",
            "--json",
            RUN_FIELDS,
        )
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            return []
        try:
            data = json.loads(proc.stdout or "[]")
        except json.JSONDecodeError:
            return []
        return parse_runs(data)

    def list_workflow_runs(
        self, workflow: str, *, branch: str = "main", limit: int = 10
    ) -> list[WorkflowRun]:
        cmd = self._base(
            "run",
            "list",
            "--workflow",
            workflow,
            "--branch",
            branch,
            "--limit",
            str(limit),
            "--json",
            RUN_FIELDS,
        )
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            raise RuntimeError(f"gh run list --workflow {workflow} failed: {detail}")
        data = json.loads(proc.stdout or "[]")
        return parse_runs(data)

    def view_run(self, run_id: int) -> WorkflowRun:
        cmd = self._base("run", "view", str(run_id), "--json", RUN_FIELDS)
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            raise RuntimeError(f"gh run view {run_id} failed: {detail}")
        payload = json.loads(proc.stdout or "{}")
        return parse_runs([payload])[0]

    def latest_nightly(self) -> WorkflowRun | None:
        cmd = self._base(
            "run",
            "list",
            "--workflow",
            NIGHTLY_WORKFLOW,
            "--branch",
            "main",
            "--status",
            "completed",
        )
        proc = subprocess.run(
            [*cmd, "--limit", "1", "--json", RUN_FIELDS],
            check=False,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            return None
        try:
            runs = parse_runs(json.loads(proc.stdout or "[]"))
        except json.JSONDecodeError:
            return None
        return runs[0] if runs else None

    def active_nightly_for_sha(self, sha: str) -> WorkflowRun | None:
        """Return an in-progress/queued `nightly.yml` run for `sha`, if one exists."""
        cmd = self._base(
            "run",
            "list",
            "--workflow",
            NIGHTLY_WORKFLOW,
            "--commit",
            sha,
        )
        proc = subprocess.run(
            [*cmd, "--limit", "5", "--json", RUN_FIELDS],
            check=False,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            return None
        try:
            runs = parse_runs(json.loads(proc.stdout or "[]"))
        except json.JSONDecodeError:
            return None
        for run in runs:
            if not run.completed:
                return run
        return None

    def has_code_run(self, sha: str) -> bool:
        try:
            return any(
                r.workflow_name == CODE_WORKFLOW and r.event == "push" for r in self.list_runs(sha)
            )
        except RuntimeError:
            return False

    def run_jobs(self, run_id: int) -> list[dict[str, Any]]:
        cmd = self._base("run", "view", str(run_id), "--json", "jobs")
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            return []
        try:
            payload = json.loads(proc.stdout or "{}")
        except json.JSONDecodeError:
            return []
        jobs = payload.get("jobs", [])
        return jobs if isinstance(jobs, list) else []

    def failed_jobs_summary(self, run_id: int) -> list[str]:
        lines: list[str] = []
        for job in self.run_jobs(run_id):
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
                lines.append(
                    f"  job '{job_name}' ({conclusion}): failed steps: {', '.join(failed_steps)}"
                )
            else:
                lines.append(f"  job '{job_name}' ({conclusion})")
        return lines

    def _fetch_job_logs_api(self, run_id: int) -> list[str]:
        """Fetch logs directly per completed failed job via the REST API.

        Works even while sibling jobs in a multi-job workflow are still running (when
        `gh run view --log-failed` refuses to download the run-level log archive).
        """
        prefix = self._repo_api_prefix()
        collected: list[str] = []
        for job in self.run_jobs(run_id):
            if str(job.get("status") or "") != "completed":
                continue
            conclusion = str(job.get("conclusion") or "")
            if (
                conclusion in PASS_CONCLUSIONS
                or conclusion in CANCEL_CONCLUSIONS
                or conclusion == ""
            ):
                continue
            job_id = job.get("databaseId")
            if job_id is None:
                continue
            job_name = str(job.get("name") or job_id)
            cmd = ["gh", "api", "--allow-escape-sequences", f"{prefix}/actions/jobs/{job_id}/logs"]
            proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
            if proc.returncode == 0 and proc.stdout.strip():
                collected.append(f"  [job '{job_name}' (id={job_id})]")
                collected.extend(strip_ansi(proc.stdout).splitlines())
        return collected

    def failed_log_tail(self, run_id: int, max_lines: int) -> list[str]:
        if max_lines <= 0:
            return []
        for attempt in range(2):
            cmd = self._base("run", "view", str(run_id), "--log-failed")
            proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
            if proc.returncode == 0 and proc.stdout.strip():
                return tail_lines(strip_ansi(proc.stdout).splitlines(), max_lines, run_id)
            job_logs = self._fetch_job_logs_api(run_id)
            if job_logs:
                return tail_lines(job_logs, max_lines, run_id)
            if attempt == 0:
                self._sleep(2.0)
        return []


def format_duration(started_at: str, completed_at: str) -> str:
    t0 = parse_iso_timestamp(started_at)
    t1 = parse_iso_timestamp(completed_at)
    if t0 is None or t1 is None or t1 < t0:
        return ""
    secs = round(t1 - t0)
    if secs < 60:
        return f"{secs}s"
    return f"{secs // 60}m{secs % 60:02d}s"


def format_jobs_table(jobs: list[dict[str, Any]]) -> list[str]:
    """Format a compact per-job status summary for a workflow run."""
    lines: list[str] = []
    for job in jobs:
        name = str(job.get("name") or "unknown")
        status = str(job.get("status") or "")
        conclusion = str(job.get("conclusion") or "")
        dur = format_duration(str(job.get("startedAt") or ""), str(job.get("completedAt") or ""))
        dur_suffix = f" ({dur})" if dur else ""
        if status != "completed":
            lines.append(f"  [WAIT] {name}: {status or 'pending'}")
            continue
        if conclusion == "skipped":
            lines.append(f"  [SKIP] {name}: skipped")
            continue
        if conclusion in PASS_CONCLUSIONS:
            lines.append(f"  [PASS] {name}: {conclusion}{dur_suffix}")
            continue
        if conclusion in CANCEL_CONCLUSIONS:
            ran = [
                st
                for st in job.get("steps", [])
                if str(st.get("conclusion") or "") not in ("", "skipped")
            ]
            if not ran:
                lines.append(f"  [WARN] {name}: cancelled before any step ran (no runner?)")
                continue
            lines.append(f"  [FAIL] {name}: {conclusion} after starting{dur_suffix}")
            continue
        failed_steps = [
            str(step.get("name") or "")
            for step in job.get("steps", [])
            if str(step.get("conclusion") or "") not in PASS_CONCLUSIONS
            and str(step.get("conclusion") or "") != ""
        ]
        step_note = f" — failed steps: {', '.join(failed_steps)}" if failed_steps else ""
        lines.append(f"  [FAIL] {name}: {conclusion}{dur_suffix}{step_note}")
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


def _resolve_follow_ups(
    sha: str,
    runs: list[WorkflowRun],
    matched_ids: dict[str, int],
    list_follow_ups: Callable[[str], list[WorkflowRun]] | None,
    *,
    grace: float,
) -> list[WorkflowRun]:
    if list_follow_ups is None:
        return runs
    by_name = {r.workflow_name: r for r in runs}
    to_check = set(missing_follow_ups(runs))
    for down in matched_ids:
        if down not in by_name:
            to_check.add(down)
    if not to_check:
        return runs

    merged = list(runs)
    for down in sorted(to_check):
        upstream_name = FOLLOW_UP_UPSTREAM.get(down)
        upstream = by_name.get(upstream_name) if upstream_name else None
        if upstream is None:
            continue
        candidates = list_follow_ups(down)
        found: WorkflowRun | None = None
        if down in matched_ids:
            target_id = matched_ids[down]
            found = next((r for r in candidates if r.database_id == target_id), None)
        if found is None:
            found = match_follow_up_run(sha, down, upstream, candidates, grace=grace)
        if found is not None:
            matched_ids[down] = found.database_id
            merged.append(found)
    return sorted(merged, key=lambda r: (r.workflow_name, r.database_id))


def watch(
    sha: str,
    *,
    list_runs: Callable[[str], list[WorkflowRun]],
    jobs_fn: Callable[[int], list[str]],
    log_fn: Callable[[int, int], list[str]],
    list_follow_ups: Callable[[str], list[WorkflowRun]] | None = None,
    interval: float = 20.0,
    appear_timeout: float = 60.0,
    follow_up_grace: float = 90.0,
    timeout: float = 1800.0,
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
    matched_follow_ups: dict[str, int] = {}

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

        runs = select_push_runs(raw_runs, all_events=all_events, sha=sha)
        runs = _resolve_follow_ups(
            sha,
            runs,
            matched_follow_ups,
            list_follow_ups,
            grace=follow_up_grace,
        )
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
                    lines.append(
                        f"watch-ci: waiting for downstream workflow(s): {', '.join(missing_down)}"
                    )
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
                lines.append(
                    f"watch-ci: {len(in_progress)} workflow(s) still running for {sha[:7]}"
                )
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


def watch_single_run(
    *,
    fetch_run: Callable[[], WorkflowRun | None],
    run_jobs_fn: Callable[[int], list[dict[str, Any]]],
    log_fn: Callable[[int, int], list[str]],
    target_label: str,
    interval: float = 20.0,
    appear_timeout: float = 60.0,
    timeout: float = 1800.0,
    wait_all: bool = False,
    once: bool = False,
    max_log_lines: int = 120,
    max_gh_errors: int = 3,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> tuple[int, list[str]]:
    """Watch one workflow run (by `--workflow` or `--run-id`) and print per-job status."""
    start = clock()
    consecutive_errors = 0

    def header(run: WorkflowRun) -> list[str]:
        outcome = run.conclusion if run.completed else run.status
        sha_part = f", {run.head_sha[:7]}" if run.head_sha else ""
        return [
            (
                f"watch-ci: {run.workflow_name or target_label} [{run.event}] "
                f"(id={run.database_id}{sha_part}): {outcome} {run.url}"
            )
        ]

    while True:
        now = clock()
        try:
            run = fetch_run()
            consecutive_errors = 0
        except RuntimeError as exc:
            consecutive_errors += 1
            if once or consecutive_errors >= max_gh_errors:
                return 2, [f"watch-ci: {exc}"]
            if now - start >= timeout:
                return 2, [f"watch-ci: timed out after {int(now - start)}s (last error: {exc})"]
            sleep(min(interval, max(0.0, timeout - (now - start))))
            continue

        if run is None:
            if once or (now - start) >= appear_timeout:
                return 2, [f"watch-ci: no workflow run found for {target_label}"]
        else:
            jobs = run_jobs_fn(run.database_id)
            failed_jobs, warnings = nightly_verdict(jobs)
            if failed_jobs and (run.completed or not wait_all) and not once:
                lines = header(run) + format_jobs_table(jobs)
                lines.append("")
                lines.append(
                    f"FAILED: {run.workflow_name or target_label} "
                    f"(id={run.database_id}, conclusion={run.conclusion or 'in_progress'})"
                )
                lines.append(f"  inspect: gh run view {run.database_id} --log-failed")
                tail = log_fn(run.database_id, max_log_lines)
                if tail:
                    lines.append("  --- failed log tail ---")
                    lines.extend(tail)
                return 1, lines

            if run.completed:
                lines = header(run) + format_jobs_table(jobs)
                if failed_jobs or (run.failed and not warnings):
                    lines.append("")
                    lines.append(
                        f"FAILED: {run.workflow_name or target_label} "
                        f"(id={run.database_id}, conclusion={run.conclusion})"
                    )
                    lines.append(f"  inspect: gh run view {run.database_id} --log-failed")
                    tail = log_fn(run.database_id, max_log_lines)
                    if tail:
                        lines.append("  --- failed log tail ---")
                        lines.extend(tail)
                    return 1, lines
                if run.cancelled and not warnings:
                    lines.append(f"watch-ci: run {run.database_id} was cancelled")
                    return 3, lines
                passed = sum(1 for j in jobs if str(j.get("conclusion") or "") in PASS_CONCLUSIONS)
                warn_note = f" ({len(warnings)} no-runner warning(s))" if warnings else ""
                lines.append(
                    f"watch-ci: {run.workflow_name or target_label} passed "
                    f"({passed}/{len(jobs)} jobs){warn_note}"
                    if jobs
                    else f"watch-ci: {run.workflow_name or target_label} passed"
                )
                return 0, lines

            if once:
                lines = header(run) + format_jobs_table(jobs)
                running = sum(1 for j in jobs if str(j.get("status") or "") != "completed")
                lines.append(
                    f"watch-ci: run {run.database_id} still running ({running} job(s) active)"
                )
                lines.append(f"  resume: scripts/watch-ci.py --run-id {run.database_id}")
                return 4, lines

        elapsed = clock() - start
        if elapsed >= timeout:
            lines = (header(run) + format_jobs_table(run_jobs_fn(run.database_id))) if run else []
            lines.append(f"watch-ci: timed out after {int(elapsed)}s watching {target_label}")
            if run is not None:
                lines.append(f"  resume: scripts/watch-ci.py --run-id {run.database_id}")
            return 2, lines

        remaining = timeout - elapsed
        step = min(interval, remaining)
        if run is None:
            step = min(step, max(1.0, appear_timeout - elapsed))
        sleep(max(0.0, step))


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=(
            "Wait for push-triggered GitHub Actions workflows (including Deploy demo) for a commit, "
            "or watch a specific workflow (`--workflow`) or run (`--run-id` / `--nightly-run`)."
        )
    )
    p.add_argument(
        "commit",
        nargs="?",
        default=None,
        help="Git ref or 40-char SHA to watch (default: HEAD in commit mode; optional filter with --workflow).",
    )
    target = p.add_mutually_exclusive_group()
    target.add_argument(
        "--workflow",
        default=None,
        help="Watch the latest run of this workflow (e.g. nightly.yml) with per-job status.",
    )
    target.add_argument(
        "--run-id",
        "--nightly-run",
        dest="run_id",
        type=int,
        default=None,
        help="Watch a specific GitHub Actions run ID (e.g. a nightly.yml run) with per-job status.",
    )
    p.add_argument(
        "--branch",
        default="main",
        help="Branch filter for --workflow (default: main).",
    )
    p.add_argument(
        "--interval", type=float, default=20.0, help="Poll interval in seconds (default: 20)."
    )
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
        default=1800.0,
        help="Maximum total wait time in seconds (default: 1800).",
    )
    p.add_argument(
        "--wait-all",
        action="store_true",
        help="Wait for remaining workflows/jobs even after one fails (default: fail fast).",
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
    p.add_argument(
        "--no-nightly",
        action="store_true",
        help=f"Do not check the latest completed {NIGHTLY_WORKFLOW} run on main.",
    )
    p.add_argument("--repo", default=None, help="Optional OWNER/REPO passed to `gh -R`.")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if shutil.which("gh") is None:
        print("watch-ci: 'gh' CLI is not installed or not on PATH", file=sys.stderr)
        return 2

    gh = GhCli(repo=args.repo)
    if args.run_id is not None:
        run_id = args.run_id
        code, lines = watch_single_run(
            fetch_run=lambda: gh.view_run(run_id),
            run_jobs_fn=gh.run_jobs,
            log_fn=gh.failed_log_tail,
            target_label=f"run {run_id}",
            interval=args.interval,
            appear_timeout=args.appear_timeout,
            timeout=args.timeout,
            wait_all=args.wait_all,
            once=args.once,
            max_log_lines=args.max_log_lines,
        )
    elif args.workflow is not None:
        filter_sha: str | None = None
        if args.commit is not None:
            try:
                filter_sha = resolve_commit(args.commit)
            except RuntimeError as exc:
                print(f"watch-ci: {exc}", file=sys.stderr)
                return 2
        workflow = args.workflow
        branch = args.branch
        pinned_id: int | None = None

        def fetch_workflow_run() -> WorkflowRun | None:
            nonlocal pinned_id
            if pinned_id is not None:
                return gh.view_run(pinned_id)
            runs = gh.list_workflow_runs(workflow, branch=branch)
            if filter_sha is not None:
                runs = [r for r in runs if r.head_sha.lower() == filter_sha.lower()]
            if not runs:
                return None
            chosen = max(runs, key=lambda r: (r.database_id, r.created_at))
            pinned_id = chosen.database_id
            return chosen

        label = f"{workflow} ({filter_sha[:7]})" if filter_sha else workflow
        code, lines = watch_single_run(
            fetch_run=fetch_workflow_run,
            run_jobs_fn=gh.run_jobs,
            log_fn=gh.failed_log_tail,
            target_label=label,
            interval=args.interval,
            appear_timeout=args.appear_timeout,
            timeout=args.timeout,
            wait_all=args.wait_all,
            once=args.once,
            max_log_lines=args.max_log_lines,
        )
    else:
        try:
            sha = resolve_commit(args.commit or "HEAD")
        except RuntimeError as exc:
            print(f"watch-ci: {exc}", file=sys.stderr)
            return 2

        code, lines = watch_commit(sha, gh, args)
        if code == 0 and not args.once:
            parent = nearest_code_ancestor(sha, gh.has_code_run, ancestors_of(sha))
            if parent is not None:
                lines.append(
                    f"watch-ci: {sha[:7]} ran no {CODE_WORKFLOW}; watching code commit {parent[:7]}"
                )
                code, more = watch_commit(parent, gh, args)
                lines.extend(more)
        if code == 0 and not args.no_nightly:
            code, more = check_nightly(gh, args.max_log_lines, sha)
            lines.extend(more)
    stream = sys.stdout if code == 0 else sys.stderr
    for line in lines:
        print(line, file=stream)
    return code


def check_nightly(gh: GhCli, max_log_lines: int, sha: str | None = None) -> tuple[int, list[str]]:
    run = gh.latest_nightly()
    if run is None:
        return 0, []
    failed, warnings = nightly_verdict(gh.run_jobs(run.database_id))
    where = f"latest {NIGHTLY_WORKFLOW} (id={run.database_id}, {run.head_sha[:7]}) {run.url}"
    lines = [f"watch-ci: WARNING {where}:", *warnings] if warnings else []
    if not failed:
        return 0, lines
    if sha is not None and not run.head_sha.startswith(sha[:7]):
        active = gh.active_nightly_for_sha(sha)
        if active is not None:
            lines.append(
                f"watch-ci: NOTE {where} failed, but newer {NIGHTLY_WORKFLOW} "
                f"(id={active.database_id}, {sha[:7]}) is {active.status}: {active.url}"
            )
            lines.append(f"  watch: scripts/watch-ci.py --run-id {active.database_id}")
            return 0, lines
    lines += ["", f"NIGHTLY FAILED: {where}", *failed]
    tail = gh.failed_log_tail(run.database_id, max_log_lines)
    if tail:
        lines += ["  --- failed log tail ---", *tail]
    return 5, lines


def watch_commit(sha: str, gh: GhCli, args: argparse.Namespace) -> tuple[int, list[str]]:
    return watch(
        sha,
        list_runs=gh.list_runs,
        jobs_fn=gh.failed_jobs_summary,
        log_fn=gh.failed_log_tail,
        list_follow_ups=gh.list_follow_up_runs,
        interval=args.interval,
        appear_timeout=args.appear_timeout,
        follow_up_grace=args.follow_up_grace,
        timeout=args.timeout,
        wait_all=args.wait_all,
        once=args.once,
        all_events=args.all_events,
        max_log_lines=args.max_log_lines,
    )


if __name__ == "__main__":
    sys.exit(main())
