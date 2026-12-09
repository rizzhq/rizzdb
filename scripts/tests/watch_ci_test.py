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
) -> object:
    return mod.WorkflowRun(
        database_id=run_id,
        workflow_name=name,
        event=event,
        status=status,
        conclusion=conclusion,
        url=f"https://github.com/rizzhq/rizzdb/actions/runs/{run_id}",
        created_at=created_at,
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
        self.assertEqual([(r.workflow_name, r.database_id) for r in selected], [("CI", 20), ("Deploy demo", 30)])

        all_selected = mod.select_push_runs(runs, all_events=True)
        self.assertEqual(len(all_selected), 4)

    def test_missing_follow_ups_only_after_push_ci_success(self) -> None:
        self.assertEqual(mod.missing_follow_ups([make_run(1, "CI", event="push", conclusion="success")]), ["Deploy demo"])
        self.assertEqual(
            mod.missing_follow_ups(
                [
                    make_run(1, "CI", event="push", conclusion="success"),
                    make_run(2, "Deploy demo", event="workflow_run", status="queued", conclusion=""),
                ]
            ),
            [],
        )
        self.assertEqual(mod.missing_follow_ups([make_run(1, "CI", event="push", conclusion="failure")]), [])
        self.assertEqual(mod.missing_follow_ups([make_run(1, "CI", event="push", status="in_progress", conclusion="")]), [])
        self.assertEqual(mod.missing_follow_ups([make_run(1, "CI", event="workflow_dispatch", conclusion="success")]), [])
        self.assertEqual(mod.missing_follow_ups([make_run(1, "Records", event="push", conclusion="success")]), [])

    def test_watch_waits_for_ci_then_downstream_deploy_handoff(self) -> None:
        fc = FakeClock()
        polls = [
            [],
            [make_run(1, "CI", status="in_progress", conclusion=""), make_run(2, "Records", status="completed", conclusion="success")],
            [make_run(1, "CI", status="completed", conclusion="success"), make_run(2, "Records", status="completed", conclusion="success")],
            [
                make_run(1, "CI", status="completed", conclusion="success"),
                make_run(2, "Records", status="completed", conclusion="success"),
                make_run(3, "Deploy demo", event="workflow_run", status="in_progress", conclusion=""),
            ],
            [
                make_run(1, "CI", status="completed", conclusion="success"),
                make_run(2, "Records", status="completed", conclusion="success"),
                make_run(3, "Deploy demo", event="workflow_run", status="completed", conclusion="success"),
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
            make_run(3, "Deploy demo", event="workflow_run", status="completed", conclusion="failure"),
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

    def test_follow_ups_match_repository_workflows(self) -> None:
        ci_text = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        deploy_text = (ROOT / ".github/workflows/deploy-demo.yml").read_text(encoding="utf-8")
        self.assertIn("name: CI", ci_text)
        self.assertIn("name: Deploy demo", deploy_text)
        self.assertIn("workflow_run:", deploy_text)
        self.assertIn("workflows: [CI]", deploy_text)


if __name__ == "__main__":
    unittest.main()
