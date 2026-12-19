"""Unit tests for scripts/test-strength.py."""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "test-strength.py"


def load_test_strength():
    spec = importlib.util.spec_from_file_location("test_strength", MODULE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["test_strength"] = mod
    spec.loader.exec_module(mod)
    return mod


class TestStrengthTest(unittest.TestCase):
    def test_coverage_report_filters_tests_and_aggregates_crates(self) -> None:
        mod = load_test_strength()
        sample = {
            "data": [
                {
                    "files": [
                        {
                            "filename": "/repo/crates/rizzdb-log/src/wal.rs",
                            "summary": {
                                "lines": {"covered": 80, "count": 100},
                                "regions": {"covered": 70, "count": 100},
                                "functions": {"covered": 9, "count": 10},
                                "branches": {"covered": 40, "count": 50},
                            },
                        },
                        {
                            "filename": "/repo/crates/rizzdb-log/src/close_tests.rs",
                            "summary": {
                                "lines": {"covered": 10, "count": 10},
                                "regions": {"covered": 10, "count": 10},
                                "functions": {"covered": 1, "count": 1},
                                "branches": {"covered": 2, "count": 2},
                            },
                        },
                        {
                            "filename": "/repo/crates/rizzdb-exec/src/spill.rs",
                            "summary": {
                                "lines": {"covered": 45, "count": 50},
                                "regions": {"covered": 40, "count": 50},
                                "functions": {"covered": 5, "count": 5},
                                "branches": {"covered": 18, "count": 20},
                            },
                        },
                    ]
                }
            ]
        }
        report = mod.summarize_coverage(sample)
        self.assertEqual(report["crates"]["rizzdb-log"]["lines"], [80, 100, 80.0])
        self.assertEqual(report["crates"]["rizzdb-log"]["branches"], [40, 50, 80.0])
        self.assertEqual(report["total"]["branches"], [58, 70, 82.86])
        self.assertIn("crates/rizzdb-log/src/wal.rs", report["key_files"])
        self.assertIn("crates/rizzdb-exec/src/spill.rs", report["key_files"])

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "cov.json"
            p.write_text(json.dumps(sample), encoding="utf-8")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = mod.main(["coverage-report", str(p)])
            self.assertEqual(rc, 0)
            self.assertIn("crates/rizzdb-log/src/wal.rs", buf.getvalue())

    def test_mutants_report_summarizes_outcomes_and_missed(self) -> None:
        mod = load_test_strength()
        sample = {
            "outcomes": [
                {"scenario": "Baseline", "summary": "Success"},
                {
                    "scenario": {
                        "Mutant": {
                            "file": "crates/rizzdb-log/src/wal.rs",
                            "span": {"start": {"line": 120}},
                            "function": {"function_name": "SegmentList::covered"},
                            "replacement": "vec![]",
                            "genre": "FnValue",
                        }
                    },
                    "summary": "CaughtMutant",
                },
                {
                    "scenario": {
                        "Mutant": {
                            "file": "crates/rizzdb-log/src/wal.rs",
                            "span": {"start": {"line": 145}},
                            "function": {"function_name": "SegmentList::count"},
                            "replacement": "0",
                            "genre": "FnValue",
                        }
                    },
                    "summary": "MissedMutant",
                },
                {
                    "scenario": {
                        "Mutant": {
                            "file": "crates/rizzdb-exec/src/spill.rs",
                            "span": {"start": {"line": 88}},
                            "function": {"function_name": "SpillReader::next_row"},
                            "replacement": "Ok(None)",
                            "genre": "FnValue",
                        }
                    },
                    "summary": "Unviable",
                },
            ]
        }
        report = mod.summarize_mutants(sample)
        self.assertEqual(report["counts"]["caught"], 1)
        self.assertEqual(report["counts"]["missed"], 1)
        self.assertEqual(report["counts"]["unviable"], 1)
        self.assertEqual(report["strict_kill_rate_pct"], 50.0)
        self.assertEqual(len(report["missed"]), 1)
        self.assertEqual(report["missed"][0]["line"], 145)

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "outcomes.json"
            p.write_text(json.dumps(sample), encoding="utf-8")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = mod.main(["mutants-report", str(p), "--json"])
            self.assertEqual(rc, 0)
            parsed = json.loads(buf.getvalue())
            self.assertEqual(parsed["strict_kill_rate_pct"], 50.0)


if __name__ == "__main__":
    unittest.main()
