#!/usr/bin/env python3
"""Self-test of the pure parts of the engine comparison (`scripts/bench/compare/compare.py`):
the generator, the queries, the result comparison, the report and the job's task modes.

Run by `scripts/check-scripts.py`; alone: `python3 scripts/tests/compare_test.py [-v]`.
"""

from __future__ import annotations

import importlib.util
import io
import json
import pathlib
import sqlite3
import sys
import tempfile
import unittest

PATH = pathlib.Path(__file__).resolve().parent.parent / "bench" / "compare" / "compare.py"
spec = importlib.util.spec_from_file_location("compare", PATH)
compare = importlib.util.module_from_spec(spec)
sys.modules["compare"] = compare
spec.loader.exec_module(compare)


class Data(unittest.TestCase):
    def test_the_generator_is_deterministic_and_has_the_stated_cardinalities(self):
        rows = list(compare.table_rows("facts", 20_000, 7))
        self.assertEqual(rows, list(compare.table_rows("facts", 20_000, 7)))
        self.assertNotEqual(rows[:50], list(compare.table_rows("facts", 50, 8)))
        cols = [c for c, _ in compare.TABLES["facts"]]
        column = lambda name: [r[cols.index(name)] for r in rows]
        self.assertEqual(column("id"), list(range(1, 20_001)))
        self.assertEqual(set(column("grp")), set(range(10)))
        self.assertEqual(set(column("status")), set(compare.STATUSES))
        self.assertEqual(len(set(column("tag"))), 1000)
        self.assertEqual(len(set(column("label"))), 20_000)
        self.assertEqual(len(set(column("dim_id"))), compare.DIMS)
        self.assertTrue(all(len(r) == len(cols) for r in rows))
        self.assertEqual(len(list(compare.table_rows("dims", 10, 1))), compare.DIMS)
        self.assertEqual(len(list(compare.table_rows("big_dims", 10, 1))), compare.BIG_DIMS)

    def test_the_files_load_and_every_query_runs_on_sqlite(self):
        with tempfile.TemporaryDirectory() as tmp:
            data, db = f"{tmp}/data", f"{tmp}/sqlite"
            # Fewer rows than big_dims: the joins still find every key.
            compare.generate(data, 2000, 1)
            self.assertEqual(compare.meta(data), {"rows": 2000, "seed": 1})
            compare.Sqlite().build(data, db)
            con = sqlite3.connect(db)
            self.assertEqual(con.execute("SELECT COUNT(*), SUM(flag) > 0 FROM facts").fetchone(), (2000, 1))
            for cls in compare.CLASSES:
                p = compare.plan(2000, cls)
                p.update(warmups=0, repeats=2)
                out = compare.Sqlite().run(db, p, 0)
                self.assertEqual([q["name"] for q in out["queries"]], [n for n, _ in compare.queries(2000, cls)])
                for q in out["queries"]:
                    self.assertNotIn("error", q, q)
                    self.assertEqual(len(q["ms"]), 2)
            # A serving query reads another key each repeat, and its rows are not empty.
            names = dict(compare.queries(2000, "serving"))
            self.assertGreater(len(set(names["row by primary key"])), 20)
            self.assertEqual(len(con.execute(names["row by primary key"][0]).fetchall()), 1)
            con.close()

    def test_a_plan_keeps_only_the_named_queries(self):
        p = compare.plan(1000, "cold", ["first query: row by key"])
        self.assertEqual([q["name"] for q in p["queries"]], ["first query: row by key"])
        self.assertEqual((p["warmups"], p["repeats"]), (0, 1))


class Results(unittest.TestCase):
    def test_digests_ignore_order_and_number_forms(self):
        a = [[1, 2.0, True, "x", None], [2, 0.1 + 0.2, False, "y", 3]]
        b = [[2, 0.3, 0, "y", 3.0], [1, 2, 1, "x", None]]
        self.assertEqual(compare.digest(a), compare.digest(b))
        self.assertEqual(compare.digest([["12.50"]]), compare.digest([[12.5]]))
        self.assertNotEqual(compare.digest(a), compare.digest([a[0], [2, 0.31, False, "y", 3]]))
        self.assertNotEqual(compare.digest([["tag-0001"]]), compare.digest([["tag-0002"]]))
        self.assertNotEqual(compare.digest([[1]]), compare.digest([[1], [1]]))

    def test_run_queries_times_the_repeats_and_reports_an_error(self):
        clock = iter(range(10_000)).__next__
        calls = []

        def execute(sql):
            calls.append(sql)
            if sql == "bad":
                raise ValueError("no such thing")
            return [[len(calls)]]

        p = {"warmups": 1, "repeats": 3, "queries": [{"name": "a", "sql": ["s0", "s1"]},
                                                     {"name": "b", "sql": ["bad"]}]}
        out = compare.run_queries(execute, p, clock=lambda: clock() / 1000)
        self.assertEqual(calls, ["s0", "s1", "s0", "s1", "bad"])
        self.assertEqual(len(out[0]["ms"]), 3)
        self.assertEqual(out[0]["nrows"], 1)
        # The rows compared are those of the first statement, however many repeats ran.
        self.assertEqual(out[0]["digest"], compare.digest([[1]]))
        self.assertIn("no such thing", out[1]["error"])

    def test_a_slow_query_warms_up_less_and_stops_past_its_budget(self):
        now = [0.0]

        def execute(_sql):
            now[0] += 3.0
            return []

        p = {"warmups": 2, "repeats": 9, "budget_ms": 8000, "queries": [{"name": "a", "sql": ["s"]}]}
        out = compare.run_queries(execute, p, clock=lambda: now[0])
        # One warm-up (3 s is past a quarter of the budget), then readings until 9 s are spent.
        self.assertEqual(out[0]["ms"], [3000.0, 3000.0])
        now[0] = 0.0
        p["budget_ms"] = 0
        self.assertEqual(len(compare.run_queries(execute, p, clock=lambda: now[0])[0]["ms"]), 9)

    def test_the_report_has_medians_ratios_and_disagreements(self):
        def result(engine, ms, digest, **extra):
            return {"engine": engine, "class": "scan", "open_ms": 5.0, "peak_rss_kb": 2048, "disk_bytes": 3 << 20,
                    "queries": [{"name": "q", "ms": ms, "nrows": 1, "digest": digest}], **extra}

        results = [result("duckdb", [2.0, 4.0, 3.0], "d1"), result("duckdb", [5.0], "d1"),
                   result("sqlite", [40.0], "d1"), result("rizzdb-row", [8.0], "d2"),
                   {"engine": "clickhouse", "class": "scan", "error": "exit 137", "queries": []},
                   {"engine": "rizzdb-column", "class": "scan",
                    "queries": [{"name": "q", "error": "unsupported"}]}]
        text = compare.report(results)
        row = next(line for line in text.splitlines() if line.startswith("| q |"))
        # duckdb: the median of its tasks' medians (3 and 5) is the best.
        self.assertIn("**4.00**", row)
        self.assertIn("40.00 (10.0x)", row)
        self.assertIn("8.00 (2.0x)", row)
        self.assertIn("no: ", row)
        self.assertIn("| error |", row)
        self.assertIn("exit 137", json.dumps(compare.collect(results)[0]))
        self.assertIn("- rizzdb-column, scan, q: unsupported", text)
        self.assertIn("| duckdb | 5.00 | 2 | 3 |", text)


class Job(unittest.TestCase):
    def test_each_engine_and_class_is_a_task_three_times(self):
        modes = compare.task_modes()
        self.assertEqual(len(modes), len(compare.ENGINES) * len(compare.CLASSES) * 3)
        self.assertEqual(len(set(modes)), len(compare.ENGINES) * len(compare.CLASSES))
        self.assertEqual(modes[0], ("rizzdb-row", "scan"))
        self.assertEqual(modes[: len(modes) // 3], modes[len(modes) // 3: 2 * len(modes) // 3])

    def test_a_task_logs_its_results_with_the_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            data, db = f"{tmp}/data", f"{tmp}/db"
            compare.generate(data, 500, 1)
            pathlib.Path(db).mkdir()
            compare.Sqlite().build(data, compare.db_path(db, "sqlite"))
            index = compare.task_modes().index(("sqlite", "cold"))
            out = io.StringIO()
            compare.task(index, data, db, 0, out)
            lines = [json.loads(line) for line in out.getvalue().splitlines()]
            self.assertEqual(len(lines), len(compare.queries(500, "cold")))
            for line in lines:
                self.assertEqual((line["bench"], line["engine"], line["class"]), ("sqlite/cold", "sqlite", "cold"))
                self.assertEqual(len(line["queries"]), 1)
                self.assertGreater(line["disk_bytes"], 0)
            with self.assertRaises(SystemExit):
                compare.task(10_000, data, db, 0, out)


if __name__ == "__main__":
    unittest.main()
