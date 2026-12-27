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
                for q in plan["queries"]:
                    runs = q.get("warmups", plan["warmups"]) + q.get("repeats", plan["repeats"])
                    if q["name"] != "dml_update_range_100":
                        self.assertEqual(len(set(q["sql"])), runs, q["name"])
                    if q["name"] == "dml_insert_row":
                        self.assertGreaterEqual(q.get("repeats", plan["repeats"]), 50)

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
        self.assertEqual(mod.fts_metrics(fts), {"fts/q": 0.5, "fts/fts_update_docs": 0.1})
        self.assertEqual(mod.eshop_metrics({"warm_median_ms": [1.0, 2.0, 3.0]})["eshop/Q3"], 3.0)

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
        with self.assertRaises(RuntimeError):
            mod.sql_metrics([{"name": "explain_empty", "ms": [0.1], "rows": [["Rows: 0"]]}])

        # Sub-10 us queries (e.g. 6.35 vs 6.65 us) must preserve sub-microsecond resolution so
        # a small timing shift does not quantize across a 1 us step (+16.7%) and trip the 10% gate.
        base_m, _, _ = mod.sql_metrics(
            [{"name": "pk", "ms": [0.006342, 0.006351, 0.006360], "rows": [[1]]}]
        )
        cand_m, _, _ = mod.sql_metrics(
            [{"name": "pk", "ms": [0.006640, 0.006650, 0.006660], "rows": [[1]]}]
        )
        self.assertAlmostEqual(base_m["sql/pk"], 0.006351, places=6)
        self.assertAlmostEqual(cand_m["sql/pk"], 0.006650, places=6)
        lines, failed = mod.compare({"metrics": base_m}, {"metrics": cand_m}, 10.0)
        self.assertFalse(failed, "\n".join(lines))
        self.assertTrue(any("0.0064" in line and "0.0066" in line for line in lines), lines)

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

    def test_compare_ignore_timing_enforces_parity_without_timing_flakes(self) -> None:
        base = {"metrics": {"a": 1.0}, "plans": {"p": ["Scan"]}, "digests": {"d": "abc"}}
        slower = {"metrics": {"a": 5.0}, "plans": {"p": ["Scan"]}, "digests": {"d": "abc"}}
        lines, failed = mod.compare(base, slower, 10.0, ignore_timing=True)
        self.assertFalse(failed, "\n".join(lines))
        missing_metric = {"metrics": {}, "plans": {"p": ["Scan"]}, "digests": {"d": "abc"}}
        _, failed = mod.compare(base, missing_metric, 10.0, ignore_timing=True)
        self.assertTrue(failed)
        diff_plan = {"metrics": {"a": 1.0}, "plans": {"p": ["Index"]}, "digests": {"d": "abc"}}
        _, failed = mod.compare(base, diff_plan, 10.0, ignore_timing=True)
        self.assertTrue(failed)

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

    def test_callgrind_total_reads_the_summary_line(self) -> None:
        self.assertEqual(mod.callgrind_total("events: Ir\nsummary: 1234\n"), 1234)
        self.assertEqual(mod.callgrind_total("totals: 77\n"), 77)
        with self.assertRaises(RuntimeError):
            mod.callgrind_total("events: Ir\n")

    def test_callgrind_runs_reach_the_target_in_whole_statement_cycles(self) -> None:
        probe = mod.CALLGRIND_PROBE_RUNS
        self.assertEqual(mod.callgrind_runs(4, None), probe)
        self.assertEqual(mod.callgrind_runs(3, None), 9)
        self.assertEqual(mod.callgrind_runs(1, mod.CALLGRIND_TARGET / 100), 100)
        self.assertEqual(mod.callgrind_runs(8, mod.CALLGRIND_TARGET / 100), 104)
        self.assertEqual(mod.callgrind_runs(1, 1.0), mod.CALLGRIND_MAX_RUNS)
        self.assertEqual(mod.callgrind_runs(2, 10.0 * mod.CALLGRIND_TARGET), probe)

    def test_callgrind_plans_reads_and_writes(self) -> None:
        read = {"name": "q", "sql": ["a", "b"], "warmups": 9, "repeats": 9}
        plan, runs = mod.callgrind_plan(read, writes=False, runs=0)
        self.assertEqual((plan["warmups"], plan["repeats"], runs), (2, 0, 0))
        self.assertEqual(plan["queries"], [{"name": "q", "sql": ["a", "b"]}])
        plan, runs = mod.callgrind_plan(read, writes=False)
        self.assertEqual((plan["repeats"], runs), (8, 8))
        write = {"name": "w", "sql": [f"s{i}" for i in range(18)], "check": "c"}
        plan, runs = mod.callgrind_plan(write, writes=True, runs=0)
        self.assertEqual((plan["warmups"], plan["repeats"]), (3, 0))
        plan, runs = mod.callgrind_plan(write, writes=True, runs=500)
        self.assertEqual((plan["warmups"], plan["repeats"], runs), (3, 15, 15))
        self.assertEqual(plan["queries"][0]["check"], "c")

    def test_callgrind_queries_are_the_timed_suite_queries(self) -> None:
        names = [f"{p}/{q['name']}" for p, q in mod.callgrind_queries(None)]
        self.assertIn("sql/sql_pk_in_50", names)
        self.assertIn("dml/dml_insert_row", names)
        self.assertFalse([n for n in names if "/explain_" in n])
        picked = mod.callgrind_queries(["sql_pk_point", "dml/dml_insert_row"])
        self.assertEqual(
            [f"{p}/{q['name']}" for p, q in picked], ["sql/sql_pk_point", "dml/dml_insert_row"]
        )
        with self.assertRaises(RuntimeError):
            mod.callgrind_queries(["explain_pk_point"])
        with self.assertRaises(SystemExit):
            mod.main(["--queries", "sql_pk_point", "--bin-dir", "x"])
        with self.assertRaises(SystemExit):
            mod.main(["--callgrind", "--suites", "oltp", "--bin-dir", "x"])

    def test_a_baseline_in_another_unit_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            saved = Path(tmp) / "base.json"
            saved.write_text(json.dumps({"scale": "quick", "metrics": {}}), encoding="utf-8")
            real = mod.measure_callgrind
            mod.measure_callgrind = lambda sides, scale, only: [
                {"scale": "quick", "unit": "instructions", "metrics": {}}
            ]
            try:
                code = mod.main(
                    ["--callgrind", "--scale", "quick", "--bin-dir", tmp, "--compare", str(saved)]
                )
            finally:
                mod.measure_callgrind = real
        self.assertEqual(code, 2)

    def test_calibrate_noise_saves_deltas_and_exits_zero_despite_timing_jitter(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "aa.json"
            with self.assertRaises(SystemExit):
                mod.main(
                    [
                        "--calibrate-noise",
                        "--bin-dir",
                        tmp,
                        "--baseline-bin-dir",
                        tmp,
                    ]
                )
            with self.assertRaises(SystemExit):
                mod.main(["--calibrate-noise", "--save-comparison", str(out), "--bin-dir", tmp])

            real = mod.measure
            try:
                # 50% timing jitter on A/A must still save deltas and exit 0 when parity holds.
                mod.measure = lambda sides, suites, scale, rounds: [
                    {"scale": "quick", "metrics": {"oltp/4a": 1.0}, "plans": {}, "digests": {}},
                    {"scale": "quick", "metrics": {"oltp/4a": 1.5}, "plans": {}, "digests": {}},
                ]
                code = mod.main(
                    [
                        "--suites",
                        "oltp",
                        "--scale",
                        "quick",
                        "--bin-dir",
                        tmp,
                        "--baseline-bin-dir",
                        tmp,
                        "--save-comparison",
                        str(out),
                        "--calibrate-noise",
                    ]
                )
                self.assertEqual(code, 0)
                self.assertEqual(json.loads(out.read_text(encoding="utf-8")), {"oltp/4a": 50.0})

                # Plan or row-digest mismatch must still fail even under --calibrate-noise.
                mod.measure = lambda sides, suites, scale, rounds: [
                    {
                        "scale": "quick",
                        "metrics": {"oltp/4a": 1.0},
                        "plans": {},
                        "digests": {"q": "aaa"},
                    },
                    {
                        "scale": "quick",
                        "metrics": {"oltp/4a": 1.0},
                        "plans": {},
                        "digests": {"q": "bbb"},
                    },
                ]
                code = mod.main(
                    [
                        "--suites",
                        "oltp",
                        "--scale",
                        "quick",
                        "--bin-dir",
                        tmp,
                        "--baseline-bin-dir",
                        tmp,
                        "--save-comparison",
                        str(out),
                        "--calibrate-noise",
                    ]
                )
                self.assertEqual(code, 1)
            finally:
                mod.measure = real

    def test_quick_sql_plan_and_shared_aa_items_db(self) -> None:
        self.assertTrue(mod.SCALES["quick"].get("sql_quick"))
        self.assertFalse(mod.SCALES["full"].get("sql_quick"))
        plans = sorted(mod.SUITE.glob("*.json"))
        self.assertTrue(plans)
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            for plan_path in plans:
                quick = mod.quick_sql_plan(plan_path, work)
                data = json.loads(quick.read_text(encoding="utf-8"))
                self.assertEqual((data["warmups"], data["repeats"]), (0, 1), plan_path.name)
                for q in data["queries"]:
                    self.assertEqual(q.get("warmups", 0), 0, q["name"])
                    self.assertEqual(q.get("repeats", 1), 1, q["name"])
            loads: list[Path] = []
            real_load = mod.load_items
            real_round = mod.round_once
            try:

                def fake_load(bins: Path, w: Path, rows: int) -> None:
                    loads.append(w)
                    db = w / "items-db"
                    db.mkdir(parents=True, exist_ok=True)
                    (db / "sentinel").write_text("ok", encoding="utf-8")

                mod.load_items = fake_load
                mod.round_once = lambda *a, **kw: {"sql/q": 1.0}
                bins = work / "bins"
                bins.mkdir()
                base, cand = work / "base", work / "cand"
                mod.measure([(bins, base, {}), (bins, cand, {})], ["sql"], "quick", 1)
                self.assertEqual(loads, [base])
                self.assertEqual((cand / "items-db" / "sentinel").read_text(encoding="utf-8"), "ok")
            finally:
                mod.load_items = real_load
                mod.round_once = real_round


if __name__ == "__main__":
    unittest.main()
