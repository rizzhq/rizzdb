#!/usr/bin/env python3
"""Unit tests for `scripts/bench-smoke.py`: data generation, output parsing, baseline diff."""

from __future__ import annotations

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/bench-smoke.py"
SPEC = importlib.util.spec_from_file_location("bench_smoke", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class BenchSmokeTests(unittest.TestCase):
    def test_items_are_deterministic_and_typed(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            a, b = Path(d) / "a.tsv", Path(d) / "b.tsv"
            mod.generate_items(a, 200)
            mod.generate_items(b, 200)
            self.assertEqual(a.read_bytes(), b.read_bytes())
            rows = a.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(rows), 200)
            fields = rows[0].split("\t")
            self.assertEqual(len(fields), 6)
            self.assertEqual(fields[0], "1")
            for f in fields[1:4]:
                int(f)
            self.assertEqual(set(json.loads(fields[5])), {"brand", "color", "size"})

    def test_suite_files_exist_and_plans_parse(self) -> None:
        for name in ("schema.sql", "after.sql"):
            self.assertTrue((mod.SUITE / name).is_file(), name)
        for name in ("read.json", "dml.json"):
            plan = json.loads((mod.SUITE / name).read_text(encoding="utf-8"))
            self.assertTrue(plan["queries"], name)
            # Every DML run executes a different statement (one per warm-up and repeat).
            if name == "dml.json":
                runs = plan["warmups"] + plan["repeats"]
                for q in plan["queries"]:
                    if q["name"] != "dml_update_range_100":
                        self.assertEqual(len(set(q["sql"])), runs, q["name"])

    def test_json_lines_skips_text(self) -> None:
        self.assertEqual(
            mod.json_lines('noise\n{"a": 1}\n{bad\n  {"b": 2}\n'), [{"a": 1}, {"b": 2}]
        )

    def test_suite_metrics(self) -> None:
        oltp = {
            "ops": [
                {"name": "read", "ops": 100, "elapsed_ms": 2.0},
                {"name": "none", "ops": 0, "elapsed_ms": 0},
            ]
        }
        self.assertEqual(mod.oltp_metrics(oltp), {"oltp/read": 20.0})
        fts = {
            "queries": [{"name": "q", "p50_ms": 0.5, "hits": 3}],
            "update_per_doc_ms": 0.1,
        }
        self.assertEqual(
            mod.fts_metrics(fts), {"fts/q": 0.5, "fts/fts_update_docs": 0.1}
        )
        self.assertEqual(
            mod.eshop_metrics({"warm_median_ms": [1.0, 2.0, 3.0]})["eshop/Q3"], 3.0
        )

    def test_sql_metrics_medians_plans_digests_and_errors(self) -> None:
        lines = [
            {"open_ms": 1.0},
            {"name": "q", "ms": [3.0, 1.0, 2.0], "rows": [[1]]},
            {
                "name": "explain_q",
                "ms": [0.1],
                "rows": [["Scan items"], ["  Filter"], [""], ["Total: 1 ms"]],
            },
            {"peak_rss_kb": 10},
        ]
        metrics, plans, digests = mod.sql_metrics(lines)
        self.assertEqual(metrics, {"sql/q": 2.0})
        self.assertEqual(plans, {"sql/explain_q": ["Scan items", "  Filter"]})
        analyzed = ["Scan items", "Rows: 1", "Total: 0.360 ms", "  plan 0.052 ms"]
        self.assertEqual(mod.plan_lines(analyzed), ["Scan items"])
        self.assertEqual(digests["sql/q"], mod.rows_digest([[1]]))
        with self.assertRaises(RuntimeError):
            mod.sql_metrics([{"name": "bad", "error": "no such column"}])

    def test_compare_flags_regressions_plan_and_row_changes(self) -> None:
        base = {
            "metrics": {"a": 1.0, "b": 1.0, "gone": 1.0},
            "plans": {"p": ["x"]},
            "digests": {"d": "1"},
        }
        same = {
            "metrics": {"a": 1.05, "b": 0.5, "new": 1.0},
            "plans": {"p": ["x"]},
            "digests": {"d": "1"},
        }
        lines, failed = mod.compare(base, same, 10.0)
        self.assertFalse(failed, "\n".join(lines))
        self.assertTrue(any("only in baseline" in x for x in lines))
        slow = {
            "metrics": {"a": 1.2, "b": 1.0},
            "plans": {"p": ["x"]},
            "digests": {"d": "1"},
        }
        lines, failed = mod.compare(base, slow, 10.0)
        self.assertTrue(failed)
        self.assertTrue(any(x.startswith("a ") and "REGRESSION" in x for x in lines))
        plan = {"metrics": {}, "plans": {"p": ["y"]}, "digests": {"d": "2"}}
        lines, failed = mod.compare(base, plan, 10.0)
        self.assertTrue(failed)
        self.assertIn("PLAN CHANGED p:", lines)
        self.assertIn("ROWS CHANGED d", lines)

    def test_noise_widens_the_bar_by_the_metrics_aa_delta(self) -> None:
        base = {"metrics": {"quiet": 1.0, "noisy": 1.0}}
        cand = {"metrics": {"quiet": 1.15, "noisy": 1.3}}
        self.assertEqual(mod.deltas(base, cand), {"noisy": 30.0, "quiet": 15.0})
        noise = {"quiet": 2.0, "noisy": -25.0}
        lines, failed = mod.compare(base, cand, 10.0, noise)
        self.assertTrue(failed)
        self.assertTrue(any(x.startswith("quiet ") and "REGRESSION" in x for x in lines))
        noisy = next(x for x in lines if x.startswith("noisy "))
        self.assertIn("NOISY (A/A 25.0%)", noisy)
        self.assertNotIn("REGRESSION", noisy)
        lines, failed = mod.compare(base, {"metrics": {"quiet": 1.05, "noisy": 1.4}}, 10.0, noise)
        self.assertTrue(failed)
        self.assertIn("REGRESSION", next(x for x in lines if x.startswith("noisy ")))

    def test_env_reaches_only_the_candidate_runs(self) -> None:
        seen: list[tuple[str, dict | None]] = []

        def fake_round(bins, work, suites, scale, result, env=None):
            seen.append((str(work.name), env))
            return {"m": 1.0}

        real = mod.round_once
        mod.round_once = fake_round
        try:
            with tempfile.TemporaryDirectory() as tmp:
                base, cand = Path(tmp) / "baseline", Path(tmp) / "candidate"
                env = {"RIZZDB_SETTING": "1"}
                mod.measure([(base, base, {}), (cand, cand, env)], ["oltp"], "quick", 2)
        finally:
            mod.round_once = real
        self.assertEqual(
            seen,
            [("baseline", {}), ("candidate", env), ("baseline", {}), ("candidate", env)],
        )
        with self.assertRaises(SystemExit):
            mod.main(["--env", "NOEQUALS", "--bin-dir", "x"])


if __name__ == "__main__":
    unittest.main()
