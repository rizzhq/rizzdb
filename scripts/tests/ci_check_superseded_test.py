#!/usr/bin/env python3
"""Unit tests for `scripts/ci-check-superseded.py`."""

from __future__ import annotations

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "ci-check-superseded.py"


def load_module():
    spec = importlib.util.spec_from_file_location("ci_check_superseded", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CiCheckSupersededTests(unittest.TestCase):
    def test_find_superseding_run_ignores_older_and_failed(self) -> None:
        mod = load_module()
        runs = [
            {
                "run_number": 9,
                "status": "completed",
                "conclusion": "success",
                "head_sha": "1111111",
            },
            {
                "run_number": 11,
                "status": "completed",
                "conclusion": "failure",
                "head_sha": "2222222",
            },
            {"run_number": 12, "status": "in_progress", "conclusion": None, "head_sha": "3333333"},
        ]
        top = mod.find_superseding_run(runs, 10)
        self.assertIsNotNone(top)
        assert top is not None
        self.assertEqual(top["run_number"], 12)
        self.assertIsNone(mod.find_superseding_run(runs[:2], 10))

    def test_main_writes_github_output_and_skips_when_superseded(self) -> None:
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "gh_output"
            env = {
                **os.environ,
                "GITHUB_OUTPUT": str(out_file),
                "GITHUB_REPOSITORY": "rizzhq/rizzdb",
            }
            fake_runs = [
                {
                    "run_number": 20,
                    "status": "completed",
                    "conclusion": "success",
                    "head_sha": "bbbbbbb",
                }
            ]
            with (
                mock.patch.dict(os.environ, env, clear=True),
                mock.patch.object(mod.subprocess, "check_output", return_value="aaaaaaa\n"),
                mock.patch.object(mod, "fetch_ci_push_runs", return_value=fake_runs),
            ):
                rc = mod.main(
                    [
                        "--event-name",
                        "workflow_run",
                        "--ci-run-number",
                        "19",
                        "--label",
                        "cache build",
                        "--release-tag",
                        "",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(
                out_file.read_text(encoding="utf-8").splitlines(),
                ["sha=aaaaaaa", "release_tag=", "skip=true"],
            )


if __name__ == "__main__":
    unittest.main()
