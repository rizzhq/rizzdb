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
import shutil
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
            for cls in compare.JOB_CLASSES:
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

    def test_the_writing_classes_run_on_sqlite_and_leave_what_their_statements_say(self):
        with tempfile.TemporaryDirectory() as tmp:
            data, db = f"{tmp}/data", f"{tmp}/db"
            compare.generate(data, 3000, 1)
            pathlib.Path(db).mkdir()
            path = compare.db_path(db, "sqlite")
            compare.Sqlite().build(data, path)
            before = sqlite3.connect(path).execute("SELECT COUNT(*), SUM(amount), SUM(qty) FROM facts").fetchone()
            work, other = f"{tmp}/work", f"{tmp}/mixed"  # each class starts from the loaded database
            shutil.copyfile(path, work)
            shutil.copyfile(path, other)
            p = compare.plan(3000, "write")
            self.assertTrue(p["writing"])
            out = compare.run_engine("sqlite", db, p, 0, path=work, data=data)
            by_name = {q["name"]: q for q in out["queries"]}
            self.assertEqual(list(by_name), [q[0] for q in compare.queries(3000, "write")])
            for q in p["queries"]:
                got = by_name[q["name"]]
                self.assertNotIn("error", got, got)
                if q.get("concurrent"):
                    self.assertEqual(got["concurrent"]["writers"], q["concurrent"])
                    self.assertGreater(got["concurrent"]["done"], 0)
                    self.assertEqual(len(got["ms"]), got["concurrent"]["done"])
                    self.assertNotIn("digest", got)
                else:
                    # Every statement once; the bulk load is one reading.
                    self.assertEqual(len(got["ms"]), len(q["sql"]) or 1)
            con = sqlite3.connect(work)
            after = con.execute("SELECT COUNT(*), SUM(amount), SUM(qty) FROM facts").fetchone()
            conc_done = sum(by_name[q["name"]]["concurrent"]["done"] for q in p["queries"] if q.get("concurrent"))
            self.assertGreater(conc_done, 0)
            # 200 + 5000 + 20 000 + concurrent rows inserted, 200 deleted by key, some by the predicates.
            deleted = before[0] + 25_200 + conc_done - after[0]
            self.assertGreater(deleted, 200)
            self.assertLess(deleted, 200 + 0.1 * (before[0] + 25_200))
            self.assertIn("digest", by_name["delete 1 % of the rows by a predicate"])
            self.assertNotIn("digest", by_name[compare.BULK_LOAD])
            con.close()
            self.assertFalse(pathlib.Path(work + ".load").exists())

            # Mixed: the reads are timed while a second connection writes.
            p = compare.plan(3000, "mixed")
            self.assertGreater(len(set(p["queries"][0]["sql"])), 500)
            p.update(warmups=1, repeats=100_000, budget_ms=150)
            out = compare.Sqlite().run(other, p, 0)
            self.assertEqual([q["name"] for q in out["queries"]], [q[0] for q in compare.queries(3000, "mixed")])
            for q in out["queries"]:
                self.assertNotIn("error", q, q)
                self.assertNotIn("digest", q)
                self.assertGreaterEqual(q["background"]["done"], 1)
                self.assertGreater(len(q["ms"]), 0)

            # A class that writes runs on a copy: the database is as it was, the copy is gone.
            size = pathlib.Path(path).stat().st_size
            res = compare.run_fresh("sqlite", db, "write", 3000, 0, names=["insert 1000 rows in one statement"])
            self.assertEqual([q["name"] for q in res["queries"]], ["insert 1000 rows in one statement"])
            self.assertNotIn("error", res["queries"][0])
            self.assertEqual(pathlib.Path(path).stat().st_size, size)
            self.assertEqual(sorted(f.name for f in pathlib.Path(db).iterdir()), ["sqlite"])

    def test_write_statements_are_new_rows_and_each_engine_s_form(self):
        qs = {q[0]: q for q in compare.queries(1000, "write")}
        one = qs["insert a row, a commit each"]
        self.assertEqual(one[2]["repeats"], len(one[1]))
        ids = [int(sql.split("(")[1].split(",")[0]) for sql in one[1]]
        self.assertEqual(ids, list(range(1001, 1201)))
        self.assertEqual(qs["insert 5000 rows in one statement"][1][0].count("), ("), 4999)
        # The same statements whenever they are asked for.
        self.assertEqual(compare.queries(1000, "write"), compare.queries(1000, "write"))
        update = "UPDATE facts SET qty = qty + 1 WHERE amount <= 10"
        self.assertEqual(compare.clickhouse_write(update),
                         "ALTER TABLE facts UPDATE qty = qty + 1 WHERE amount <= 10 SETTINGS mutations_sync = 2")
        for sql in ("DELETE FROM facts WHERE id = 3", "INSERT INTO facts VALUES (1, 'a')"):
            self.assertEqual(compare.clickhouse_write(sql), sql)
        self.assertTrue(compare.is_read("  select 1"))
        self.assertTrue(compare.is_read("WITH t AS (SELECT 1) SELECT * FROM t"))
        self.assertFalse(compare.is_read(update))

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

    def test_a_query_s_own_repeats_its_check_and_its_background_statements(self):
        calls, behind = [], []

        def execute(sql):
            calls.append(sql)
            return [[len(calls)]]

        def beside():
            def write(sql):
                behind.append(sql)
                if sql == "bad":
                    raise ValueError("refused")
            return write

        p = {"warmups": 2, "repeats": 5, "queries": [
            {"name": "w", "sql": ["u1", "u2", "u3"], "warmups": 0, "repeats": 3, "check": "c"},
            {"name": "m", "sql": ["r"], "warmups": 0, "repeats": 4, "background": ["b1"], "pace_ms": 0},
            {"name": "x", "sql": ["r"], "background": ["bad", "never"]},
            {"name": "load", "sql": [], "build": True}]}
        out = compare.run_queries(execute, p, beside=beside)
        self.assertEqual(calls[:4], ["u1", "u2", "u3", "c"])
        self.assertEqual(len(out[0]["ms"]), 3)
        # The rows compared are the check's.
        self.assertEqual(out[0]["digest"], compare.digest([[4]]))
        self.assertEqual(out[1]["background"]["done"], 1)
        self.assertNotIn("digest", out[1])
        self.assertEqual(len(out[1]["ms"]), 4)
        self.assertIn("background: ValueError: refused", out[2]["error"])
        self.assertEqual(behind, ["b1", "bad"])
        # The bulk load is not a statement: `run_engine` times it.
        self.assertEqual([q["name"] for q in out], ["w", "m", "x"])
        # Without a second connection a query with background statements is an error.
        self.assertIn("no second connection", compare.run_queries(execute, p)[1]["error"])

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

    def test_the_report_of_a_mixed_class_has_the_tail_and_the_writes_a_second(self):
        def result(engine, ms, done, seconds):
            return {"engine": engine, "class": "mixed",
                    "queries": [{"name": "q", "ms": ms, "nrows": 1, "background": {"done": done, "s": seconds}}]}

        text = compare.report([result("sqlite", [1.0] * 99 + [50.0], 300, 2.0), result("duckdb", [2.0, 4.0], 90, 1.0)])
        lines = text.splitlines()
        self.assertIn("| q | 3.00 (3.0x) | **1.00** |  |", lines)
        at = lines.index("### mixed: the reads' 99th percentile (ms) and the writes done a second")
        self.assertEqual(lines[at + 4], "| q | 4.00; 90/s | 50.00; 150/s |")

    def test_the_report_of_concurrent_writes_has_rates_and_p99(self):
        def result(engine, ms, writers, done, seconds):
            return {"engine": engine, "class": "write",
                    "queries": [{"name": "insert a row, 8 writers at once", "ms": ms, "nrows": 0,
                                 "concurrent": {"writers": writers, "done": done, "s": seconds}}]}

        text = compare.report([
            result("rizzdb-row", [0.8] * 99 + [2.5], 8, 512, 0.1),
            result("sqlite", [4.0] * 99 + [25.0], 8, 512, 1.0),
        ])
        lines = text.splitlines()
        at = lines.index("### write: concurrent commits (rows/s; p99 ms)")
        self.assertEqual(
            lines[at + 4],
            "| insert a row, 8 writers at once | **5120/s**; 2.50 ms | 512/s; 25.00 ms |",
        )

    def test_diff_reports_latency_and_concurrent_deltas(self):
        diff_path = PATH.parents[1] / "compare-diff.py"
        dspec = importlib.util.spec_from_file_location("compare_diff", diff_path)
        diff_mod = importlib.util.module_from_spec(dspec)
        dspec.loader.exec_module(diff_mod)

        before = [
            {"engine": "rizzdb-row", "class": "serving", "open_ms": 10.0, "peak_rss_kb": 137216, "disk_bytes": 10 << 20,
             "queries": [{"name": "indexed equality", "ms": [24.0]}]},
            {"engine": "rizzdb-row", "class": "write",
             "queries": [{"name": "insert a row, 8 writers at once", "ms": [2.0] * 99 + [4.0],
                          "concurrent": {"writers": 8, "done": 1000, "s": 0.1}}]},
        ]
        after = [
            {"engine": "rizzdb-row", "class": "serving", "open_ms": 8.0, "peak_rss_kb": 117760, "disk_bytes": 10 << 20,
             "queries": [{"name": "indexed equality", "ms": [4.8]}]},
            {"engine": "rizzdb-row", "class": "write",
             "queries": [{"name": "insert a row, 8 writers at once", "ms": [1.0] * 99 + [2.0],
                          "concurrent": {"writers": 8, "done": 2000, "s": 0.1}}]},
        ]
        text = diff_mod.diff_reports(before, after)
        self.assertIn("24.00 -> 4.80 (**5.00x faster**)", text)
        self.assertIn("10000 -> 20000/s (**2.00x**); p99 4.00 -> 2.00 ms", text)
        self.assertIn("134 -> 115", text)


class Job(unittest.TestCase):
    def test_each_engine_and_class_is_a_task_three_times(self):
        modes = compare.task_modes()
        # The job runs the reading classes: its file system is memory.
        self.assertEqual(compare.JOB_CLASSES, ("scan", "serving", "cold"))
        self.assertEqual(len(modes), len(compare.ENGINES) * len(compare.JOB_CLASSES) * 3)
        self.assertEqual(len(set(modes)), len(compare.ENGINES) * len(compare.JOB_CLASSES))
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

