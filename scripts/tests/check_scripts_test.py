#!/usr/bin/env python3
"""Unit tests for `scripts/check-scripts.py` workflow inline-Python linting."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/check-scripts.py"
SPEC = importlib.util.spec_from_file_location("check_scripts", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class CheckScriptsWorkflowPythonTests(unittest.TestCase):
    def test_extracts_and_lints_valid_workflow_heredocs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            wf_dir = Path(tmp) / "workflows"
            wf_dir.mkdir()
            (wf_dir / "sample.yml").write_text(
                "jobs:\n"
                "  check:\n"
                "    steps:\n"
                "      - run: |\n"
                "          python3 - <<'PY'\n"
                "          import sys\n"
                "\n"
                "          print(sys.version_info.major)\n"
                "          PY\n",
                encoding="utf-8",
            )
            blocks = mod.extract_workflow_python_heredocs(wf_dir)
            self.assertEqual(len(blocks), 1)
            self.assertEqual(blocks[0][1], 6)
            count, ok = mod.check_workflow_python(wf_dir, tmp)
            self.assertEqual(count, 1)
            self.assertTrue(ok)

    def test_rejects_ruff_and_syntax_errors_in_workflow_heredocs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            wf_dir = Path(tmp) / "workflows"
            wf_dir.mkdir()
            (wf_dir / "bad_lint.yml").write_text(
                "      - run: |\n"
                "          python3 - <<'PY'\n"
                "          import os\n"
                "          print(undefined_name)\n"
                "          PY\n",
                encoding="utf-8",
            )
            count, ok = mod.check_workflow_python(wf_dir, tmp)
            self.assertEqual(count, 1)
            self.assertFalse(ok)

        with tempfile.TemporaryDirectory() as tmp:
            wf_dir = Path(tmp) / "workflows"
            wf_dir.mkdir()
            (wf_dir / "bad_syntax.yml").write_text(
                "      - run: |\n"
                "          python3 - <<'PY'\n"
                "          def broken(:\n"
                "              pass\n"
                "          PY\n",
                encoding="utf-8",
            )
            count, ok = mod.check_workflow_python(wf_dir, tmp)
            self.assertEqual(count, 1)
            self.assertFalse(ok)

    def test_repo_workflows_pass_inline_python_lint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            count, ok = mod.check_workflow_python(ROOT / ".github" / "workflows", tmp)
            self.assertGreaterEqual(count, 2)
            self.assertTrue(ok)

    def test_valid_and_invalid_workflow_yaml(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            wf_dir = Path(tmp) / "workflows"
            wf_dir.mkdir()
            (wf_dir / "good.yml").write_text(
                "name: Good\non: [push]\njobs:\n  ok:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
                encoding="utf-8",
            )
            count, ok = mod.check_workflow_yaml(wf_dir)
            self.assertEqual(count, 1)
            self.assertTrue(ok)

            (wf_dir / "bad.yml").write_text(
                "name: Bad\njobs:\n  ok:\n    steps:\n      - name: Run peak:: check\n        run: echo hi\n",
                encoding="utf-8",
            )
            count, ok = mod.check_workflow_yaml(wf_dir)
            self.assertEqual(count, 2)
            self.assertFalse(ok)

    def test_repo_workflows_pass_yaml_syntax(self) -> None:
        count, ok = mod.check_workflow_yaml(ROOT / ".github" / "workflows")
        self.assertGreaterEqual(count, 5)
        self.assertTrue(ok)


if __name__ == "__main__":
    unittest.main()
