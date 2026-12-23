#!/usr/bin/env python3
"""Unit tests for `scripts/watch-ci.py`."""

from __future__ import annotations

import importlib.util
import pathlib
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("watch_ci", ROOT / "scripts/watch-ci.py")
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = mod
SPEC.loader.exec_module(mod)


def make_run(
    run_id: int,
    name: str,
    *,
    event: str = "push",
    status: str = "completed",
    conclusion: str = "success",
    created_at: str = "2026-12-09T12:00:00Z",
    updated_at: str = "",
    display_title: str = "",
    head_sha: str = "",
) -> object:
    return mod.WorkflowRun(
        database_id=run_id,
        workflow_name=name,
        event=event,
        status=status,
        conclusion=conclusion,
        url=f"https://github.com/rizzhq/rizzdb/actions/runs/{run_id}",
        created_at=created_at,
        updated_at=updated_at,
        display_title=display_title,
        head_sha=head_sha,
    )


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps: list[float] = []

    def clock(self) -> float:
        return self.now

    def sleep(self, dt: float) -> None:
        self.sleeps.append(dt)
        self.now += dt


class WatchCiTest(unittest.TestCase):
    def test_select_push_runs_filters_events_and_deduplicates_latest(self) -> None:
        runs = [
            make_run(10, "CI", event="push", conclusion="failure"),
            make_run(20, "CI", event="push", conclusion="success"),
            make_run(30, "Deploy demo", event="workflow_run", conclusion="success"),
            make_run(40, "Nightly", event="schedule", conclusion="failure"),
            make_run(50, "Bench", event="workflow_dispatch", conclusion="failure"),
        ]
        selected = mod.select_push_runs(runs)
        self.assertEqual(
            [(r.workflow_name, r.database_id) for r in selected], [("CI", 20), ("Deploy demo", 30)]
        )

        all_selected = mod.select_push_runs(runs, all_events=True)
        self.assertEqual(len(all_selected), 4)

    def test_missing_follow_ups_only_after_push_ci_success(self) -> None:
        self.assertEqual(
            mod.missing_follow_ups([make_run(1, "CI", event="push", conclusion="success")]),
            ["Deploy demo"],
        )
        self.assertEqual(
            mod.missing_follow_ups(
                [
                    make_run(1, "CI", event="push", conclusion="success"),
                    make_run(
                        2, "Deploy demo", event="workflow_run", status="queued", conclusion=""
                    ),
                ]
            ),
            [],
        )
        self.assertEqual(
            mod.missing_follow_ups([make_run(1, "CI", event="push", conclusion="failure")]), []
        )
        self.assertEqual(
            mod.missing_follow_ups(
                [make_run(1, "CI", event="push", status="in_progress", conclusion="")]
            ),
            [],
        )
        self.assertEqual(
            mod.missing_follow_ups(
                [make_run(1, "CI", event="workflow_dispatch", conclusion="success")]
            ),
            [],
        )
        self.assertEqual(
            mod.missing_follow_ups([make_run(1, "Records", event="push", conclusion="success")]), []
        )

    def test_watch_waits_for_ci_then_downstream_deploy_handoff(self) -> None:
        fc = FakeClock()
        polls = [
            [],
            [
                make_run(1, "CI", status="in_progress", conclusion=""),
                make_run(2, "Records", status="completed", conclusion="success"),
            ],
            [
                make_run(1, "CI", status="completed", conclusion="success"),
                make_run(2, "Records", status="completed", conclusion="success"),
            ],
            [
                make_run(1, "CI", status="completed", conclusion="success"),
                make_run(2, "Records", status="completed", conclusion="success"),
                make_run(
                    3, "Deploy demo", event="workflow_run", status="in_progress", conclusion=""
                ),
            ],
            [
                make_run(1, "CI", status="completed", conclusion="success"),
                make_run(2, "Records", status="completed", conclusion="success"),
                make_run(
                    3, "Deploy demo", event="workflow_run", status="completed", conclusion="success"
                ),
            ],
        ]
        idx = 0

        def list_runs(_sha: str) -> list[object]:
            nonlocal idx
            out = polls[min(idx, len(polls) - 1)]
            idx += 1
            return out

        code, lines = mod.watch(
            "a" * 40,
            list_runs=list_runs,
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            interval=10.0,
            appear_timeout=30.0,
            follow_up_grace=60.0,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 0)
        self.assertTrue(any("all 3 workflow(s) passed" in line for line in lines))
        self.assertEqual(idx, 5)

    def test_watch_fails_fast_on_deploy_failure_and_formats_report(self) -> None:
        fc = FakeClock()
        runs = [
            make_run(1, "CI", status="completed", conclusion="success"),
            make_run(2, "PG Drivers E2E", status="in_progress", conclusion=""),
            make_run(
                3, "Deploy demo", event="workflow_run", status="completed", conclusion="failure"
            ),
        ]
        code, lines = mod.watch(
            "b" * 40,
            list_runs=lambda _sha: runs,
            jobs_fn=lambda rid: [f"  job 'deploy' (failure) for {rid}"],
            log_fn=lambda _rid, _n: ["ERROR: build failed"],
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 1)
        joined = "\n".join(lines)
        self.assertIn("FAILED: Deploy demo (id=3, conclusion=failure)", joined)
        self.assertIn("job 'deploy' (failure) for 3", joined)
        self.assertIn("ERROR: build failed", joined)
        self.assertEqual(fc.sleeps, [])

    def test_watch_wait_all_waits_for_other_running_jobs_after_failure(self) -> None:
        fc = FakeClock()
        polls = [
            [
                make_run(1, "CI", status="completed", conclusion="failure"),
                make_run(2, "Scripts", status="in_progress", conclusion=""),
            ],
            [
                make_run(1, "CI", status="completed", conclusion="failure"),
                make_run(2, "Scripts", status="completed", conclusion="success"),
            ],
        ]
        idx = 0

        def list_runs(_sha: str) -> list[object]:
            nonlocal idx
            out = polls[min(idx, len(polls) - 1)]
            idx += 1
            return out

        code, _ = mod.watch(
            "c" * 40,
            list_runs=list_runs,
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            interval=15.0,
            wait_all=True,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 1)
        self.assertEqual(idx, 2)

    def test_watch_returns_3_when_cancelled_superseded(self) -> None:
        fc = FakeClock()
        runs = [
            make_run(1, "CI", status="completed", conclusion="cancelled"),
            make_run(2, "Records", status="completed", conclusion="success"),
        ]
        code, lines = mod.watch(
            "d" * 40,
            list_runs=lambda _sha: runs,
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 3)
        self.assertTrue(any("cancelled" in line for line in lines))

    def test_watch_returns_0_when_no_workflows_appear(self) -> None:
        fc = FakeClock()
        code, lines = mod.watch(
            "e" * 40,
            list_runs=lambda _sha: [],
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            interval=20.0,
            appear_timeout=30.0,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 0)
        self.assertTrue(any("no push workflows triggered" in line for line in lines))
        self.assertGreaterEqual(fc.now, 30.0)

    def test_watch_retries_transient_gh_errors(self) -> None:
        fc = FakeClock()
        calls = 0

        def list_runs(_sha: str) -> list[object]:
            nonlocal calls
            calls += 1
            if calls < 3:
                raise RuntimeError("transient network error")
            return [make_run(1, "Records", status="completed", conclusion="success")]

        code, _ = mod.watch(
            "f" * 40,
            list_runs=list_runs,
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            interval=5.0,
            max_gh_errors=3,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 0)
        self.assertEqual(calls, 3)

    def test_watch_aborts_after_repeated_gh_errors(self) -> None:
        fc = FakeClock()

        def list_runs(_sha: str) -> list[object]:
            raise RuntimeError("auth expired")

        code, lines = mod.watch(
            "1" * 40,
            list_runs=list_runs,
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            interval=5.0,
            max_gh_errors=3,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 2)
        self.assertTrue(any("auth expired" in line for line in lines))

    def test_watch_once_reports_in_progress_and_missing_follow_up_as_4(self) -> None:
        code_running, _ = mod.watch(
            "2" * 40,
            list_runs=lambda _sha: [make_run(1, "CI", status="in_progress", conclusion="")],
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            once=True,
        )
        self.assertEqual(code_running, 4)

        code_follow_up, lines = mod.watch(
            "2" * 40,
            list_runs=lambda _sha: [make_run(1, "CI", status="completed", conclusion="success")],
            jobs_fn=lambda _id: [],
            log_fn=lambda _id, _n: [],
            once=True,
        )
        self.assertEqual(code_follow_up, 4)
        self.assertTrue(any("Deploy demo" in line for line in lines))

    def test_select_push_runs_ignores_foreign_workflow_run(self) -> None:
        sha_a = "a" * 40
        sha_b = "b" * 40
        # Docs/scripts-only commit B never triggered CI, so a Deploy demo attached to B's headSha
        # by GitHub's workflow_run event must be ignored.
        runs_b = [
            make_run(10, "Records", event="push", conclusion="success"),
            make_run(11, "Scripts", event="push", conclusion="success"),
            make_run(
                12,
                "Deploy demo",
                event="workflow_run",
                status="in_progress",
                conclusion="",
                head_sha=sha_b,
            ),
        ]
        selected_b = mod.select_push_runs(runs_b, sha=sha_b)
        self.assertEqual([r.workflow_name for r in selected_b], ["Records", "Scripts"])

        # Even if commit B also ran CI, a Deploy demo whose display_title names sha_a must be ignored.
        runs_tagged = [
            make_run(20, "CI", event="push", conclusion="success"),
            make_run(
                21,
                "Deploy demo",
                event="workflow_run",
                status="completed",
                conclusion="failure",
                display_title=f"Deploy demo ({sha_a})",
                head_sha=sha_b,
            ),
        ]
        selected_tagged = mod.select_push_runs(runs_tagged, sha=sha_b)
        self.assertEqual([r.workflow_name for r in selected_tagged], ["CI"])

    def test_match_follow_up_run_embedded_sha_and_timestamp_fallback(self) -> None:
        sha_a = "a" * 40
        sha_b = "b" * 40
        upstream = make_run(
            1,
            "CI",
            event="push",
            status="completed",
            conclusion="success",
            created_at="2026-12-09T12:27:17Z",
            updated_at="2026-12-09T12:30:19Z",
            head_sha=sha_a,
        )
        # Tagged run-name wins even when head_sha drifted to sha_b.
        tagged_candidates = [
            make_run(
                100,
                "Deploy demo",
                event="workflow_run",
                status="in_progress",
                conclusion="",
                created_at="2026-12-09T12:30:23Z",
                display_title=f"Deploy demo ({sha_a})",
                head_sha=sha_b,
            ),
            make_run(
                101,
                "Deploy demo",
                event="workflow_run",
                status="queued",
                conclusion="",
                created_at="2026-12-09T12:30:30Z",
                display_title=f"Deploy demo ({sha_b})",
                head_sha=sha_b,
            ),
        ]
        matched = mod.match_follow_up_run(sha_a, "Deploy demo", upstream, tagged_candidates)
        self.assertIsNotNone(matched)
        self.assertEqual(matched.database_id, 100)

        # Legacy untagged fallback picks the earliest run created right after upstream.updated_at.
        legacy_candidates = [
            make_run(
                99,
                "Deploy demo",
                event="workflow_run",
                created_at="2026-12-09T12:20:00Z",
                display_title="Deploy demo",
                head_sha=sha_b,
            ),
            make_run(
                200,
                "Deploy demo",
                event="workflow_run",
                created_at="2026-12-09T12:30:23Z",
                display_title="Deploy demo",
                head_sha=sha_b,
            ),
            make_run(
                201,
                "Deploy demo",
                event="workflow_run",
                created_at="2026-12-09T12:31:00Z",
                display_title="Deploy demo",
                head_sha=sha_b,
            ),
        ]
        matched_legacy = mod.match_follow_up_run(sha_a, "Deploy demo", upstream, legacy_candidates)
        self.assertIsNotNone(matched_legacy)
        self.assertEqual(matched_legacy.database_id, 200)

    def test_watch_tracks_drifted_head_sha_follow_up_across_polls(self) -> None:
        fc = FakeClock()
        sha_a = "7" * 40
        sha_b = "8" * 40
        ci_done = make_run(
            1,
            "CI",
            event="push",
            status="completed",
            conclusion="success",
            created_at="2026-12-09T12:27:17Z",
            updated_at="2026-12-09T12:30:19Z",
            head_sha=sha_a,
        )
        follow_up_polls = [
            [],
            [
                make_run(
                    42,
                    "Deploy demo",
                    event="workflow_run",
                    status="in_progress",
                    conclusion="",
                    created_at="2026-12-09T12:30:23Z",
                    display_title=f"Deploy demo ({sha_a})",
                    head_sha=sha_b,
                )
            ],
            [
                make_run(
                    42,
                    "Deploy demo",
                    event="workflow_run",
                    status="completed",
                    conclusion="failure",
                    created_at="2026-12-09T12:30:23Z",
                    display_title=f"Deploy demo ({sha_a})",
                    head_sha=sha_b,
                )
            ],
        ]
        fu_idx = 0

        def list_follow_ups(name: str) -> list[object]:
            nonlocal fu_idx
            self.assertEqual(name, "Deploy demo")
            out = follow_up_polls[min(fu_idx, len(follow_up_polls) - 1)]
            fu_idx += 1
            return out

        code, lines = mod.watch(
            sha_a,
            list_runs=lambda _sha: [ci_done],
            list_follow_ups=list_follow_ups,
            jobs_fn=lambda rid: [f"  job 'deploy' (failure) for {rid}"],
            log_fn=lambda _rid, _n: ["error: unresolved import"],
            interval=10.0,
            follow_up_grace=60.0,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 1)
        self.assertEqual(fu_idx, 3)
        joined = "\n".join(lines)
        self.assertIn("FAILED: Deploy demo (id=42, conclusion=failure)", joined)
        self.assertIn("error: unresolved import", joined)

    def test_failed_log_tail_falls_back_to_job_api_and_strips_ansi(self) -> None:
        from unittest import mock

        class FakeProc:
            def __init__(self, returncode: int, stdout: str = "", stderr: str = "") -> None:
                self.returncode = returncode
                self.stdout = stdout
                self.stderr = stderr

        calls: list[list[str]] = []

        def fake_run(cmd: list[str], **_kwargs: object) -> FakeProc:
            calls.append(cmd)
            if "--log-failed" in cmd:
                return FakeProc(1, stderr="run 99 is still in progress")
            if "--json" in cmd and "jobs" in cmd:
                return FakeProc(
                    0,
                    stdout='{"jobs":[{"databaseId":555,"name":"frontend","status":"completed","conclusion":"failure"},'
                    '{"databaseId":556,"name":"fast","status":"in_progress","conclusion":""}]}',
                )
            if cmd[:2] == ["gh", "api"]:
                return FakeProc(0, stdout="\x1b[31mFAIL\x1b[0m typecheck\nline 2\n")
            raise AssertionError(f"unexpected cmd: {cmd}")

        gh = mod.GhCli(repo="rizzhq/rizzdb", sleep=lambda _dt: None)
        with mock.patch.object(mod.subprocess, "run", side_effect=fake_run):
            tail = gh.failed_log_tail(99, 50)
        self.assertEqual(tail, ["  [job 'frontend' (id=555)]", "FAIL typecheck", "line 2"])
        self.assertTrue(
            any(
                c[:3] == ["gh", "api", "--allow-escape-sequences"]
                and c[3].endswith("/actions/jobs/555/logs")
                for c in calls
            )
        )

    def test_follow_ups_match_repository_workflows(self) -> None:
        ci_text = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        deploy_text = (ROOT / ".github/workflows/deploy-demo.yml").read_text(encoding="utf-8")
        self.assertIn("name: CI", ci_text)
        self.assertIn("name: Deploy demo", deploy_text)
        self.assertIn("workflow_run:", deploy_text)
        self.assertIn("workflows: [CI]", deploy_text)
        self.assertIn("run-name:", deploy_text)
        self.assertIn("github.event.workflow_run.head_sha", deploy_text)
        self.assertEqual(mod.build_parser().parse_args([]).timeout, 1800.0)


class NightlyAndCodeAncestorTests(unittest.TestCase):
    def test_nightly_verdict_separates_runner_cancels_from_failures(self) -> None:
        jobs = [
            {"name": "full", "conclusion": "success", "steps": [{"conclusion": "success"}]},
            {"name": "macos-smoke", "conclusion": "cancelled", "steps": []},
            {
                "name": "lsm-tiny",
                "conclusion": "cancelled",
                "steps": [{"conclusion": "success"}, {"conclusion": "cancelled"}],
            },
            {
                "name": "differentials",
                "conclusion": "failure",
                "steps": [{"conclusion": "failure"}],
            },
        ]
        failed, warnings = mod.nightly_verdict(jobs)
        self.assertEqual(len(failed), 2)
        self.assertIn("lsm-tiny", failed[0])
        self.assertIn("differentials", failed[1])
        self.assertEqual(len(warnings), 1)
        self.assertIn("macos-smoke", warnings[0])

    def test_nearest_code_ancestor(self) -> None:
        with_ci = {"b", "d"}
        self.assertIsNone(mod.nearest_code_ancestor("b", with_ci.__contains__, ["c", "d"]))
        self.assertEqual(mod.nearest_code_ancestor("a", with_ci.__contains__, ["c", "d", "e"]), "d")
        self.assertIsNone(mod.nearest_code_ancestor("a", with_ci.__contains__, ["c", "e"]))


class WorkflowAndRunIdTests(unittest.TestCase):
    def test_format_jobs_table_formats_statuses_durations_and_steps(self) -> None:
        jobs = [
            {
                "name": "build-artifacts",
                "status": "completed",
                "conclusion": "success",
                "startedAt": "2026-12-19T10:00:00Z",
                "completedAt": "2026-12-19T10:03:05Z",
                "steps": [{"name": "build", "conclusion": "success"}],
            },
            {
                "name": "macos-smoke",
                "status": "completed",
                "conclusion": "cancelled",
                "steps": [],
            },
            {
                "name": "macos-smoke-retry",
                "status": "completed",
                "conclusion": "skipped",
                "steps": [],
            },
            {
                "name": "full",
                "status": "in_progress",
                "conclusion": "",
                "steps": [],
            },
            {
                "name": "lsm-tiny",
                "status": "completed",
                "conclusion": "failure",
                "startedAt": "2026-12-19T10:03:10Z",
                "completedAt": "2026-12-19T10:03:55Z",
                "steps": [{"name": "Run lsm-tiny", "conclusion": "failure"}],
            },
        ]
        lines = mod.format_jobs_table(jobs)
        self.assertEqual(
            lines,
            [
                "  [PASS] build-artifacts: success (3m05s)",
                "  [WARN] macos-smoke: cancelled before any step ran (no runner?)",
                "  [SKIP] macos-smoke-retry: skipped",
                "  [WAIT] full: in_progress",
                "  [FAIL] lsm-tiny: failure (45s) — failed steps: Run lsm-tiny",
            ],
        )

    def test_watch_single_run_waits_for_completion_with_no_runner_warning(self) -> None:
        fc = FakeClock()
        polls = [
            None,
            make_run(
                900,
                "Nightly",
                event="workflow_dispatch",
                status="in_progress",
                conclusion="",
                head_sha="a" * 40,
            ),
            make_run(
                900,
                "Nightly",
                event="workflow_dispatch",
                status="completed",
                conclusion="cancelled",
                head_sha="a" * 40,
            ),
        ]
        job_polls = [
            [{"name": "full", "status": "in_progress", "conclusion": "", "steps": []}],
            [
                {"name": "full", "status": "completed", "conclusion": "success", "steps": []},
                {
                    "name": "macos-smoke",
                    "status": "completed",
                    "conclusion": "cancelled",
                    "steps": [],
                },
            ],
        ]
        p_idx = 0
        j_idx = 0

        def fetch_run() -> object:
            nonlocal p_idx
            out = polls[min(p_idx, len(polls) - 1)]
            p_idx += 1
            return out

        def run_jobs(_rid: int) -> list[dict[str, object]]:
            nonlocal j_idx
            out = job_polls[min(j_idx, len(job_polls) - 1)]
            j_idx += 1
            return out

        code, lines = mod.watch_single_run(
            fetch_run=fetch_run,
            run_jobs_fn=run_jobs,
            log_fn=lambda _rid, _n: [],
            target_label="nightly.yml",
            interval=10.0,
            appear_timeout=30.0,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 0)
        joined = "\n".join(lines)
        self.assertIn("[PASS] full: success", joined)
        self.assertIn("[WARN] macos-smoke:", joined)
        self.assertIn("passed (1/2 jobs) (1 no-runner warning(s))", joined)

    def test_watch_single_run_fails_fast_on_failed_job_and_supports_once(self) -> None:
        fc = FakeClock()
        running = make_run(
            901,
            "Nightly",
            event="workflow_dispatch",
            status="in_progress",
            conclusion="",
            head_sha="b" * 40,
        )
        jobs = [
            {
                "name": "build-artifacts",
                "status": "completed",
                "conclusion": "success",
                "steps": [],
            },
            {
                "name": "differentials",
                "status": "completed",
                "conclusion": "failure",
                "steps": [{"name": "Run differentials", "conclusion": "failure"}],
            },
            {"name": "full", "status": "in_progress", "conclusion": "", "steps": []},
        ]
        code_once, lines_once = mod.watch_single_run(
            fetch_run=lambda: running,
            run_jobs_fn=lambda _rid: jobs,
            log_fn=lambda _rid, _n: ["should not fetch"],
            target_label="run 901",
            once=True,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code_once, 4)
        joined_once = "\n".join(lines_once)
        self.assertIn("still running (1 job(s) active)", joined_once)
        self.assertIn("resume: scripts/watch-ci.py --run-id 901", joined_once)

        code, lines = mod.watch_single_run(
            fetch_run=lambda: running,
            run_jobs_fn=lambda _rid: jobs,
            log_fn=lambda _rid, _n: ["assertion failed in diff"],
            target_label="run 901",
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 1)
        joined = "\n".join(lines)
        self.assertIn("[FAIL] differentials: failure", joined)
        self.assertIn("assertion failed in diff", joined)

    def test_watch_single_run_timeout_prints_resume_command(self) -> None:
        fc = FakeClock()
        running = make_run(
            902,
            "Nightly",
            event="workflow_dispatch",
            status="in_progress",
            conclusion="",
            head_sha="c" * 40,
        )
        jobs = [{"name": "full", "status": "in_progress", "conclusion": "", "steps": []}]
        code, lines = mod.watch_single_run(
            fetch_run=lambda: running,
            run_jobs_fn=lambda _rid: jobs,
            log_fn=lambda _rid, _n: [],
            target_label="nightly.yml",
            interval=10.0,
            timeout=25.0,
            clock=fc.clock,
            sleep=fc.sleep,
        )
        self.assertEqual(code, 2)
        joined = "\n".join(lines)
        self.assertIn("timed out after 25s watching nightly.yml", joined)
        self.assertIn("resume: scripts/watch-ci.py --run-id 902", joined)

    def test_parser_accepts_workflow_and_run_id_mutually_exclusively(self) -> None:
        p = mod.build_parser()
        args = p.parse_args(["--workflow", "nightly.yml", "--branch", "main", "--once"])
        self.assertEqual(args.workflow, "nightly.yml")
        self.assertEqual(args.branch, "main")
        self.assertIsNone(args.run_id)
        self.assertTrue(args.once)

        args2 = p.parse_args(["--run-id", "50459217041"])
        self.assertEqual(args2.run_id, 50459217041)
        self.assertIsNone(args2.workflow)

        args3 = p.parse_args(["--nightly-run", "50459217042"])
        self.assertEqual(args3.run_id, 50459217042)
        self.assertIsNone(args3.workflow)

        with self.assertRaises(SystemExit):
            p.parse_args(["--workflow", "nightly.yml", "--run-id", "123"])
        with self.assertRaises(SystemExit):
            p.parse_args(["--workflow", "nightly.yml", "--nightly-run", "123"])

    def test_check_nightly_skips_exit_5_when_head_has_active_nightly(self) -> None:
        failed_old = make_run(
            500, "Nightly", event="workflow_dispatch", conclusion="failure", head_sha="aaaaaaa1111"
        )
        active_new = make_run(
            501,
            "Nightly",
            event="workflow_dispatch",
            status="in_progress",
            conclusion="",
            head_sha="bbbbbbb2222",
        )

        class FakeGh:
            def __init__(self, active: object) -> None:
                self._active = active

            def latest_nightly(self) -> object:
                return failed_old

            def run_jobs(self, _run_id: int) -> list[dict[str, object]]:
                return [
                    {"name": "full", "status": "completed", "conclusion": "failure", "steps": []}
                ]

            def active_nightly_for_sha(self, _sha: str) -> object:
                return self._active

            def failed_log_tail(self, _run_id: int, _n: int) -> list[str]:
                return ["boom"]

        code_active, lines_active = mod.check_nightly(FakeGh(active_new), 20, "bbbbbbb2222")
        self.assertEqual(code_active, 0)
        joined_active = "\n".join(lines_active)
        self.assertIn("NOTE", joined_active)
        self.assertIn("501", joined_active)
        self.assertIn("watch: scripts/watch-ci.py --run-id 501", joined_active)

        code_none, lines_none = mod.check_nightly(FakeGh(None), 20, "bbbbbbb2222")
        self.assertEqual(code_none, 5)
        self.assertIn("NIGHTLY FAILED", "\n".join(lines_none))


if __name__ == "__main__":
    unittest.main()
