#!/usr/bin/env python3
"""Unit tests of `scripts/verify-blackbox.py` that need no server: scenario selection, `--list`,
the missing-binary refusal, how a failing or skipped scenario is reported (with its rerun
command), and that a bounded wait fails instead of hanging. Run by `scripts/check-scripts.py`;
alone: `python3 scripts/tests/verify_blackbox_test.py [-v]`.
"""

from __future__ import annotations

import importlib.util
import io
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "verify_blackbox", ROOT / "scripts/verify-blackbox.py"
)
assert spec is not None and spec.loader is not None
vb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vb)


class SelectTest(unittest.TestCase):
    def test_all_by_default_in_declared_order(self) -> None:
        self.assertEqual(vb.select(None), list(vb.SCENARIOS))

    def test_only_keeps_the_given_order(self) -> None:
        self.assertEqual(vb.select("enospc, accept-emfile"), ["enospc", "accept-emfile"])

    def test_unknown_name_is_refused(self) -> None:
        with self.assertRaises(SystemExit) as cm:
            vb.select("accept-emfile,nope")
        self.assertIn("nope", str(cm.exception.code))

    def test_every_scenario_documents_itself(self) -> None:
        for name, fn in vb.SCENARIOS.items():
            self.assertTrue((fn.__doc__ or "").strip(), name)


class MainTest(unittest.TestCase):
    def test_list_needs_no_driver_or_binary(self) -> None:
        out = io.StringIO()
        with mock.patch.object(vb, "psycopg", None), redirect_stdout(out):
            self.assertEqual(vb.main(["--list"]), 0)
        self.assertEqual(len(out.getvalue().splitlines()), len(vb.SCENARIOS))

    def test_missing_binary_is_refused(self) -> None:
        with mock.patch.object(vb, "psycopg", object()), self.assertRaises(SystemExit) as cm:
            vb.main(["--server-bin", "/nonexistent/rizzdb-server"])
        self.assertIn("no server binary", str(cm.exception.code))

    def test_failure_and_skip_are_reported_with_a_rerun_command(self) -> None:
        def fails():
            """Fails."""
            raise AssertionError("boom")

        def skips():
            """Skips."""
            raise vb.Skip("needs root")

        scenarios = {"a-fail": fails, "b-skip": skips, "c-pass": lambda: "fine"}
        out = io.StringIO()
        with (
            mock.patch.object(vb, "psycopg", object()),
            mock.patch.dict(vb.SCENARIOS, scenarios, clear=True),
            redirect_stdout(out),
        ):
            rc = vb.main(["--server-bin", __file__, "--seed", "7"])
        text = out.getvalue()
        self.assertEqual(rc, 1)
        self.assertRegex(text, r"FAIL +a-fail .*AssertionError: boom")
        self.assertRegex(text, r"SKIPPED b-skip .*needs root")
        self.assertRegex(text, r"PASS +c-pass .*fine")
        self.assertIn("--only a-fail --seed 7", text)
        self.assertIn("1 failed", text)


class WaitTest(unittest.TestCase):
    def test_wait_until_returns_the_value(self) -> None:
        self.assertEqual(vb.wait_until(lambda: 5, 1, "five"), 5)

    def test_wait_until_times_out(self) -> None:
        with self.assertRaisesRegex(AssertionError, "waiting for never"):
            vb.wait_until(lambda: False, 0.1, "never", step=0.01)


if __name__ == "__main__":
    unittest.main()
