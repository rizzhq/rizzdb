#!/usr/bin/env python3
"""In-process unit tests for scripts/verify-pg-compat.py."""

from __future__ import annotations

import datetime
import decimal
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Self
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "verify-pg-compat.py"


def load_mod():
    spec = importlib.util.spec_from_file_location("verify_pg_compat", MODULE_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


_MOD = load_mod()


class VerifyPgCompatTest(unittest.TestCase):
    def test_parse_args_defaults_and_overrides(self) -> None:
        mod = _MOD
        args = mod.parse_args([])
        self.assertIsNone(args.suite)
        self.assertEqual(args.seed, 20261211)
        self.assertEqual(args.tlp_queries, 60)

        custom = mod.parse_args(
            ["--suite", "pg-regress", "--suite", "pgwire", "--seed", "7", "--tlp-queries", "12"]
        )
        self.assertEqual(custom.suite, ["pg-regress", "pgwire"])
        self.assertEqual(custom.seed, 7)
        self.assertEqual(custom.tlp_queries, 12)

    def test_type_oracle_builds_server_with_the_feature(self) -> None:
        mod = _MOD
        self.assertFalse(mod.parse_args([]).type_oracle)
        self.assertTrue(mod.parse_args(["--type-oracle"]).type_oracle)
        cmd = mod.type_oracle_build_cmd()
        self.assertEqual(cmd[cmd.index("--features") + 1], "type-oracle")
        self.assertEqual(cmd[cmd.index("-p") + 1], "rizzdb-server")
        # The oracle build keeps its own target directory, so it never replaces the
        # production binary the default --server-bin points at.
        target = Path(cmd[cmd.index("--target-dir") + 1])
        self.assertNotEqual(target / "release" / "rizzdb-server", mod.default_server_bin())
        with mock.patch.object(mod, "build_type_oracle_server", return_value=None) as build:
            self.assertEqual(mod.main(["--type-oracle"]), 2)
            build.assert_called_once()

    def test_auto_build_default_and_no_build_flag(self) -> None:
        mod = _MOD
        args = mod.parse_args([])
        self.assertIsNone(args.server_bin)
        self.assertFalse(args.no_build)
        self.assertTrue(mod.parse_args(["--no-build"]).no_build)
        with mock.patch.object(mod, "build_debug_server", return_value=None) as build:
            self.assertEqual(mod.main([]), 2)
            build.assert_called_once()
        with (
            mock.patch.object(mod, "build_debug_server") as build,
            mock.patch.object(mod, "default_server_bin", return_value=Path("/nonexistent/bin")),
            mock.patch("sys.stderr"),
        ):
            self.assertEqual(mod.main(["--no-build"]), 2)
            build.assert_not_called()

    def test_norm_val_and_norm_rows(self) -> None:
        mod = _MOD
        self.assertEqual(mod.norm_val(None), ("NULL",))
        self.assertEqual(mod.norm_val(True), ("BOOL", True))
        self.assertEqual(mod.norm_val(1), ("INT", 1))
        self.assertNotEqual(mod.norm_val(True), mod.norm_val(1))
        self.assertNotEqual(mod.norm_val(1), mod.norm_val(decimal.Decimal(1)))
        self.assertNotEqual(mod.norm_val(1), mod.norm_val(1.0))
        self.assertNotEqual(mod.norm_val(decimal.Decimal("1.0")), mod.norm_val(1.0))
        self.assertEqual(
            mod.norm_val(decimal.Decimal("12.300")),
            mod.norm_val(decimal.Decimal("12.3")),
        )
        self.assertNotEqual(
            mod.norm_val(decimal.Decimal(99999999999999999999999999999999999998)),
            mod.norm_val(decimal.Decimal(99999999999999999999999999999999999999)),
        )
        self.assertEqual(mod.norm_val(-0.0), mod.norm_val(0.0))
        self.assertEqual(mod.norm_val(float("nan")), ("FLT_NAN",))
        self.assertEqual(mod.norm_val(memoryview(b"\x01\x02")), ("BYTES", b"\x01\x02"))
        self.assertEqual(mod.norm_val(datetime.date(2024, 2, 29)), ("DATE", "2024-02-29"))
        self.assertEqual(
            mod.norm_val(datetime.datetime.fromisoformat("2024-03-15 01:02:03.000456")),
            ("TS", "2024-03-15 01:02:03.000456"),
        )
        self.assertEqual(mod.norm_val({"b": 1, "a": 2}), mod.norm_val({"a": 2, "b": 1}))

        r1 = [(2, "b"), (1, "a")]
        r2 = [(1, "a"), (2, "b")]
        self.assertNotEqual(mod.norm_rows(r1, ordered=True), mod.norm_rows(r2, ordered=True))
        self.assertEqual(mod.norm_rows(r1, ordered=False), mod.norm_rows(r2, ordered=False))

    def test_compare_query_outcome(self) -> None:
        mod = _MOD
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [(1, decimal.Decimal("1.50"))], (23, 1700)),
                ("OK", [(1, decimal.Decimal("1.5"))], (20, 1700)),
            )
        )
        # Non-aggregate INT vs DEC/FLT must fail.
        self.assertIsNotNone(
            mod.compare_query_outcome(
                ("OK", [(decimal.Decimal(1),)], (1700,)),
                ("OK", [(1,)], (20,)),
                sql="SELECT 1::numeric",
            )
        )
        # Documented DIFF-11/DIFF-12/EXTRACT numeric diff allowed for SUM/AVG/EXTRACT.
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [(decimal.Decimal(15),)], (1700,)),
                ("OK", [(15,)], (20,)),
                sql="SELECT SUM(b) FROM t",
            )
        )
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [(decimal.Decimal(2024),)], (1700,)),
                ("OK", [(2024.0,)], (701,)),
                sql="SELECT EXTRACT(YEAR FROM d) FROM t",
            )
        )
        # Catalog regtype(2206) -> text(25) and name[](1003) -> text[](1009) are allowed.
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [("integer",)], (2206,)),
                ("OK", [("integer",)], (25,)),
                sql="SELECT pg_typeof(1)",
            )
        )
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [(["public"],)], (1003,)),
                ("OK", [(["public"],)], (1009,)),
                sql="SELECT current_schemas(true)",
            )
        )
        # Wire OID mismatch (e.g. UUID 2950 vs TEXT 25) must fail.
        self.assertIsNotNone(
            mod.compare_query_outcome(
                ("OK", [("abc",)], (2950,)),
                ("OK", [("abc",)], (25,)),
                sql="SELECT u FROM t",
            )
        )
        self.assertIsNotNone(
            mod.compare_query_outcome(("OK", [(1,)]), ("ERR", ("42601", "syntax")))
        )
        self.assertIsNone(
            mod.compare_query_outcome(
                ("ERR", ("22012", "div0")),
                ("ERR", ("22012", "division by zero")),
                check_sqlstate=True,
            )
        )
        self.assertIsNotNone(
            mod.compare_query_outcome(
                ("ERR", ("22012", "div0")),
                ("ERR", ("42601", "bad")),
                check_sqlstate=True,
            )
        )
        # PG variable-scale AVG(DECIMAL) (20 digits for |x| < 1) vs RizzDB fixed 16-digit scale.
        self.assertIsNone(
            mod.compare_query_outcome(
                ("OK", [(decimal.Decimal("0.83333333333333333333"),)]),
                ("OK", [(decimal.Decimal("0.8333333333333333"),)]),
                sql="SELECT AVG(amt) FROM t",
            )
        )
        self.assertIsNotNone(
            mod.compare_query_outcome(
                ("OK", [(decimal.Decimal("0.83333333333333333333"),)]),
                ("OK", [(decimal.Decimal("0.8333333333333334"),)]),
                sql="SELECT AVG(amt) FROM t",
            )
        )

    def test_find_pg_bin_explicit_validation(self) -> None:
        mod = _MOD
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            with self.assertRaises(RuntimeError):
                mod.find_pg_bin(d)
            (d / "postgres").write_text("", encoding="utf-8")
            (d / "initdb").write_text("", encoding="utf-8")
            self.assertEqual(mod.find_pg_bin(d), d)

    def test_summarize_and_missing_server_bin_exit_code(self) -> None:
        mod = _MOD
        s1 = mod.SuiteResult(name="a", passed=5, failed=0)
        s2 = mod.SuiteResult(name="b", passed=3, failed=1)
        self.assertEqual(mod.summarize([s1, s2]), (8, 1))
        with mock.patch("sys.stderr"):
            rc = mod.main(["--server-bin", "/nonexistent/path/rizzdb-server"])
        self.assertEqual(rc, 2)

    def test_expect_pg_major_parsing_validation_and_json(self) -> None:
        import json

        mod = _MOD
        args = mod.parse_args(["--expect-pg-major", "16"])
        self.assertEqual(args.expect_pg_major, 16)
        self.assertIsNone(mod.parse_args([]).expect_pg_major)
        self.assertEqual(mod.parse_pg_major(160016), 16)
        self.assertEqual(mod.parse_pg_major(180007), 18)
        self.assertEqual(mod.check_expected_pg_major(160016, None), 16)
        self.assertEqual(mod.check_expected_pg_major(160016, 16), 16)
        with self.assertRaises(ValueError):
            mod.check_expected_pg_major(180007, 16)

        class FakeCursor:
            def __init__(self, val: object) -> None:
                self._val = val

            def fetchone(self) -> tuple[object]:
                return (self._val,)

        class FakeConn:
            def __init__(self, version_str: str, version_num: str) -> None:
                self._ver = version_str
                self._num = version_num

            def __enter__(self) -> Self:
                return self

            def __exit__(self, *_exc: object) -> None:
                return None

            def execute(self, sql: str) -> FakeCursor:
                if "version()" in sql:
                    return FakeCursor(self._ver)
                if "server_version_num" in sql:
                    return FakeCursor(self._num)
                raise AssertionError(f"unexpected SQL: {sql}")

        class FakeCtx:
            def __init__(self, dsn: str = "fake", port: int = 54321) -> None:
                self._dsn = dsn
                self.port = port

            def __enter__(self) -> Self:
                return self

            def __exit__(self, *_exc: object) -> None:
                return None

            def dsn(self) -> str:
                return self._dsn

            def is_alive(self) -> bool:
                return True

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv_bin = root / "rizzdb-server"
            srv_bin.write_text("", encoding="utf-8")
            pg_dir = root / "pg"
            pg_dir.mkdir()
            (pg_dir / "postgres").write_text("", encoding="utf-8")
            (pg_dir / "initdb").write_text("", encoding="utf-8")
            json_out = root / "report.json"

            fake_psycopg = mock.MagicMock()
            fake_psycopg.connect.return_value = FakeConn("PostgreSQL 18.7", "180007")
            fake_rows_mod = mock.MagicMock()
            fake_rows_mod.tuple_row = object()
            suite_spy = mock.MagicMock(
                return_value=mod.SuiteResult(name="pgwire", passed=1, failed=0)
            )
            with (
                mock.patch.dict(
                    sys.modules, {"psycopg": fake_psycopg, "psycopg.rows": fake_rows_mod}
                ),
                mock.patch.object(mod, "LivePostgres", return_value=FakeCtx()),
                mock.patch.object(mod, "LiveRizzDB", return_value=FakeCtx()),
                mock.patch.object(mod, "run_pgwire", suite_spy),
                mock.patch("sys.stderr"),
                mock.patch("sys.stdout"),
            ):
                rc = mod.main(
                    [
                        "--server-bin",
                        str(srv_bin),
                        "--pg-bin",
                        str(pg_dir),
                        "--expect-pg-major",
                        "16",
                        "--suite",
                        "pgwire",
                        "--json",
                        str(json_out),
                    ]
                )
            self.assertEqual(rc, 2)
            suite_spy.assert_not_called()
            self.assertFalse(json_out.exists())

            fake_psycopg.connect.return_value = FakeConn("PostgreSQL 16.16", "160016")
            with (
                mock.patch.dict(
                    sys.modules, {"psycopg": fake_psycopg, "psycopg.rows": fake_rows_mod}
                ),
                mock.patch.object(mod, "LivePostgres", return_value=FakeCtx()),
                mock.patch.object(mod, "LiveRizzDB", return_value=FakeCtx()),
                mock.patch.object(mod, "run_pgwire", suite_spy),
                mock.patch("sys.stdout"),
            ):
                rc = mod.main(
                    [
                        "--server-bin",
                        str(srv_bin),
                        "--pg-bin",
                        str(pg_dir),
                        "--expect-pg-major",
                        "16",
                        "--suite",
                        "pgwire",
                        "--json",
                        str(json_out),
                    ]
                )
            self.assertEqual(rc, 0)
            suite_spy.assert_called_once()
            data = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(data["pg_version"], "PostgreSQL 16.16")
            self.assertEqual(data["pg_version_num"], 160016)
            self.assertEqual(data["pg_major"], 16)
            self.assertEqual(data["total_passed"], 1)
            self.assertEqual(data["total_failed"], 0)


class PgRegressRunnerTest(unittest.TestCase):
    def test_statement_splitter_handles_quotes_comments_and_directives(self) -> None:
        runner = _MOD.pg_regress_runner
        sql = """
        -- @skip[non-goal:plpgsql]: PL/pgSQL blocks
        -- @skip[planned:set-returning-funcs]: generate_series SRF
        SELECT 'semi;inside''quote' AS a, /* block ; comment */ 1 + 1;
        -- @unordered
        -- @sqlstate
        SELECT "col;name" FROM t; -- trailing comment; ignored
        COPY t FROM STDIN;
        -- @copy_stdin
        -- |1,alpha
        -- |2,beta
        -- @end_copy
        """
        rf = runner.parse_pg_regress_text(sql, filename="sample.sql")
        self.assertEqual(len(rf.skip_tags), 2)
        self.assertEqual(rf.skip_tags[0].category, "non-goal:plpgsql")
        self.assertEqual(rf.skip_tags[1].category, "planned:set-returning-funcs")
        self.assertEqual(len(rf.steps), 3)
        self.assertIn("'semi;inside''quote'", rf.steps[0].sql)
        self.assertFalse(rf.steps[0].unordered)
        self.assertTrue(rf.steps[1].unordered)
        self.assertTrue(rf.steps[1].check_sqlstate)
        self.assertEqual(rf.steps[2].copy_lines, ["1,alpha", "2,beta"])

    def test_skip_tag_validation_rejects_malformed_and_unknown_issues(self) -> None:
        runner = _MOD.pg_regress_runner
        with self.assertRaises(ValueError):
            runner.parse_pg_regress_text("-- @skip[bad-prefix:foo]: nope\nSELECT 1;", "bad.sql")
        with self.assertRaises(ValueError):
            runner.parse_pg_regress_text("-- @skip[non-goal:foo]\nSELECT 1;", "bad.sql")
        with self.assertRaises(ValueError):
            runner.parse_pg_regress_text("-- @skip: untagged\nSELECT 1;", "bad.sql")
        with self.assertRaises(ValueError):
            runner.parse_pg_regress_text(
                "-- @skip[planned:IS-0023]: internal id rejected\nSELECT 1;", "bad_id.sql"
            )

        rf_valid = runner.parse_pg_regress_text(
            "-- @skip[planned:partitioning]: planned feature\nSELECT 1;", "valid.sql"
        )
        runner.validate_skip_tags(rf_valid.skip_tags, REPO_ROOT)

    def test_rewrite_create_table_column_and_repo_files(self) -> None:
        runner = _MOD.pg_regress_runner
        self.assertEqual(
            runner.rewrite_create_table_column("CREATE TABLE foo (id BIGINT PRIMARY KEY);"),
            "CREATE TABLE foo (id BIGINT PRIMARY KEY) WITH (storage = 'column');",
        )
        self.assertEqual(
            runner.rewrite_create_table_column(
                "CREATE TABLE foo (id BIGINT PRIMARY KEY) WITH (storage = 'row')"
            ),
            "CREATE TABLE foo (id BIGINT PRIMARY KEY) WITH (storage = 'row')",
        )
        self.assertEqual(
            runner.rewrite_create_table_column("SELECT 1"),
            "SELECT 1",
        )
        self.assertEqual(
            runner.rewrite_create_table_column("CREATE TABLE foo (a, b) AS SELECT 1, 2;"),
            "CREATE TABLE foo (a, b) WITH (storage = 'column') AS SELECT 1, 2;",
        )
        self.assertEqual(
            runner.rewrite_create_table_column(
                "CREATE TABLE IF NOT EXISTS foo AS SELECT 1 AS x WITH NO DATA;"
            ),
            "CREATE TABLE IF NOT EXISTS foo WITH (storage = 'column') AS SELECT 1 AS x WITH NO DATA;",
        )

        # Every checked-in tests/pg_regress/*.sql file must parse cleanly and pass skip validation.
        regress_dir = REPO_ROOT / "tests" / "pg_regress"
        files = sorted(p for p in regress_dir.glob("*.sql") if not p.name.startswith("_"))
        self.assertGreaterEqual(len(files), 31)
        all_tags = []
        for f in files:
            rf = runner.parse_pg_regress_file(f)
            self.assertGreater(len(rf.steps), 0, f"{f.name} has no SQL statements")
            all_tags.extend(rf.skip_tags)
        runner.validate_skip_tags(all_tags, REPO_ROOT)


class PgIsolationRunnerTest(unittest.TestCase):
    def test_parse_isolation_spec_and_directives(self) -> None:
        iso = _MOD.pg_isolation_runner
        spec_text = """
        # @skip[non-goal:read-committed-row-locks]: pessimistic row locks
        setup
        {
          CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT);
          INSERT INTO t VALUES (1, 10);
        }
        teardown { DROP TABLE IF EXISTS t; }
        session s1
        step s1b { BEGIN; }
        step s1u { UPDATE t SET v = 20 WHERE id = 1; }
        step s1c { COMMIT; }
        session s2
        step s2b { BEGIN; }
        step s2u { UPDATE t SET v = 30 WHERE id = 1; }
        step s2c { COMMIT; }
        # @pg_compare
        # @expect s2c=ERR:40001
        # @verify SELECT id, v FROM t ORDER BY id == [[1, 20]]
        permutation s1b s2b s1u s2u s1c s2c
        """
        sp = iso.parse_isolation_spec_text(spec_text, filename="sample.spec")
        self.assertEqual(len(sp.setup), 2)
        self.assertEqual(len(sp.teardown), 1)
        self.assertEqual(set(sp.sessions.keys()), {"s1", "s2"})
        self.assertEqual(len(sp.permutations), 1)
        perm = sp.permutations[0]
        self.assertTrue(perm.pg_compare)
        self.assertEqual(perm.expects, {"s2c": ["ERR:40001"]})
        self.assertEqual(perm.verifies, [("SELECT id, v FROM t ORDER BY id", [[1, 20]])])
        self.assertEqual(len(sp.skip_tags), 1)

    def test_parse_isolation_spec_validation_errors(self) -> None:
        iso = _MOD.pg_isolation_runner
        with self.assertRaises(ValueError):
            iso.parse_isolation_spec_text("# @skip[bad:x]: nope\n", "bad.spec")
        with self.assertRaises(ValueError):
            iso.parse_isolation_spec_text(
                "session s1\nstep a { SELECT 1; }\npermutation a missing\n",
                "bad.spec",
            )
        with self.assertRaises(ValueError):
            iso.parse_isolation_spec_text(
                "session s1\nstep a { SELECT 1; }\n# @expect b=OK\npermutation a\n",
                "bad.spec",
            )

    def test_match_expect_token_and_repo_specs(self) -> None:
        iso = _MOD.pg_isolation_runner
        self.assertTrue(iso.match_expect_token(("OK", None), "OK"))
        self.assertFalse(iso.match_expect_token(("ERR", ("40001", "conflict")), "OK"))
        self.assertTrue(iso.match_expect_token(("ERR", ("40001", "conflict")), "ERR:40001"))
        self.assertFalse(iso.match_expect_token(("ERR", ("23503", "fk")), "ERR:40001"))
        self.assertTrue(iso.match_expect_token(("OK", [(1, "a")]), 'OK:[[1, "a"]]'))

        iso_dir = REPO_ROOT / "tests" / "pg_isolation"
        specs = sorted(iso_dir.glob("*.spec"))
        self.assertGreaterEqual(len(specs), 7)
        all_tags = []
        for s in specs:
            sp = iso.parse_isolation_spec_file(s)
            self.assertGreater(len(sp.permutations), 0, f"{s.name} has no permutations")
            all_tags.extend(sp.skip_tags)
        _MOD.pg_regress_runner.validate_skip_tags(all_tags, REPO_ROOT)


class SqlancerOraclesTest(unittest.TestCase):
    def test_generators_are_seed_deterministic(self) -> None:
        so = _MOD.sqlancer_oracles
        self.assertEqual(so.build_norec_predicates(42, 15), so.build_norec_predicates(42, 15))
        self.assertNotEqual(so.build_norec_predicates(42, 15), so.build_norec_predicates(43, 15))

        self.assertEqual(so.build_dqe_predicates(42, 12), so.build_dqe_predicates(42, 12))
        self.assertNotEqual(so.build_dqe_predicates(42, 12), so.build_dqe_predicates(99, 12))

        self.assertEqual(so.build_join_having_cases(42, 10), so.build_join_having_cases(42, 10))
        self.assertNotEqual(so.build_join_having_cases(42, 10), so.build_join_having_cases(43, 10))

        tables = [
            so.TableInfo(
                name="u",
                columns=(
                    so.ColumnInfo("id", "bigint"),
                    so.ColumnInfo("age", "bigint"),
                    so.ColumnInfo("tag", "text"),
                    so.ColumnInfo("bal", "numeric"),
                    so.ColumnInfo("active", "boolean"),
                ),
            ),
            so.TableInfo(
                name="it",
                columns=(
                    so.ColumnInfo("id", "bigint"),
                    so.ColumnInfo("uid", "bigint"),
                    so.ColumnInfo("kind", "text"),
                ),
            ),
        ]
        q1 = so.generate_sqlsmith_queries(tables, seed=1234, count=25)
        q2 = so.generate_sqlsmith_queries(tables, seed=1234, count=25)
        q3 = so.generate_sqlsmith_queries(tables, seed=5678, count=25)
        self.assertEqual(len(q1), 25)
        self.assertEqual(q1, q2)
        self.assertNotEqual(q1, q3)
        self.assertTrue(any("JOIN" in q for q in q1))
        self.assertTrue(any("GROUP BY" in q for q in q1))
        self.assertTrue(any("WITH " in q for q in q1))

        args = _MOD.parse_args(["--suite", "sqlsmith", "--sqlsmith-queries", "30"])
        self.assertEqual(args.suite, ["sqlsmith"])
        self.assertEqual(args.sqlsmith_queries, 30)


class ElleCycleDetectorTest(unittest.TestCase):
    def test_accepts_valid_si_and_g2_item_write_skew(self) -> None:
        he = _MOD.hermitage_elle
        # Valid sequential + concurrent SI history including G2-item (2 rw edges: T2 -rw-> T3 -rw-> T2).
        txns = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 10), he.TxnOp("append", 2, 20)]),
            he.TxnRecord(
                2,
                True,
                [he.TxnOp("r", 1, [10]), he.TxnOp("r", 2, [20]), he.TxnOp("append", 1, 11)],
            ),
            he.TxnRecord(
                3,
                True,
                [he.TxnOp("r", 1, [10]), he.TxnOp("r", 2, [20]), he.TxnOp("append", 2, 21)],
            ),
            # Aborted txn whose writes do NOT appear anywhere.
            he.TxnRecord(4, False, [he.TxnOp("append", 1, 99)]),
        ]
        rep = he.verify_elle_si_history(txns, {1: [10, 11], 2: [20, 21]})
        self.assertTrue(rep.ok, rep.violations)
        self.assertEqual(rep.committed_txns, 3)
        self.assertEqual(rep.aborted_txns, 1)
        self.assertGreaterEqual(rep.edges["rw"], 2)

    def test_catches_g0_dirty_write_cycle(self) -> None:
        he = _MOD.hermitage_elle
        # T1 writes before T2 on key 1 (T1 -ww-> T2), T2 writes before T1 on key 2 (T2 -ww-> T1).
        txns = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 11), he.TxnOp("append", 2, 12)]),
            he.TxnRecord(2, True, [he.TxnOp("append", 1, 21), he.TxnOp("append", 2, 22)]),
        ]
        rep = he.verify_elle_si_history(txns, {1: [11, 21], 2: [22, 12]})
        self.assertFalse(rep.ok)
        self.assertTrue(any("G0/G1c cycle" in v for v in rep.violations), rep.violations)

    def test_catches_g1a_aborted_and_savepoint_read(self) -> None:
        he = _MOD.hermitage_elle
        txns = [
            he.TxnRecord(1, False, [he.TxnOp("append", 1, 999)]),
            he.TxnRecord(2, True, [he.TxnOp("r", 1, [999])]),
        ]
        rep = he.verify_elle_si_history(txns, {1: []})
        self.assertFalse(rep.ok)
        self.assertTrue(any("G1a" in v for v in rep.violations), rep.violations)

        # Savepoint rolled-back append leaked into another txn's read.
        txns_sp = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 10)], rolled_back_appends=[(1, 555)]),
            he.TxnRecord(2, True, [he.TxnOp("r", 1, [555])]),
        ]
        rep_sp = he.verify_elle_si_history(txns_sp, {1: [10]})
        self.assertFalse(rep_sp.ok)
        self.assertTrue(any("G1a" in v for v in rep_sp.violations), rep_sp.violations)

    def test_catches_g1b_intermediate_read(self) -> None:
        he = _MOD.hermitage_elle
        txns = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 10), he.TxnOp("append", 1, 11)]),
            he.TxnRecord(2, True, [he.TxnOp("r", 1, [10])]),
        ]
        rep = he.verify_elle_si_history(txns, {1: [10, 11]})
        self.assertFalse(rep.ok)
        self.assertTrue(any("G1b" in v for v in rep.violations), rep.violations)

    def test_catches_g1c_circular_information_flow(self) -> None:
        he = _MOD.hermitage_elle
        # T1 reads T2's write on k=2 (T2 -wr-> T1), T2 reads T1's write on k=1 (T1 -wr-> T2).
        txns = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 10), he.TxnOp("r", 2, [20])]),
            he.TxnRecord(2, True, [he.TxnOp("append", 2, 20), he.TxnOp("r", 1, [10])]),
        ]
        rep = he.verify_elle_si_history(txns, {1: [10], 2: [20]})
        self.assertFalse(rep.ok)
        self.assertTrue(any("G0/G1c cycle" in v for v in rep.violations), rep.violations)

    def test_catches_g_sia_and_g_sib_and_p4(self) -> None:
        he = _MOD.hermitage_elle
        # G-SIa (read skew): T1 reads [] on k=1 (T1 -rw-> T2), T2 writes k=1 and k=2, T1 reads [20] on k=2 (T2 -wr-> T1).
        txns_sia = [
            he.TxnRecord(1, True, [he.TxnOp("r", 1, []), he.TxnOp("r", 2, [20])]),
            he.TxnRecord(2, True, [he.TxnOp("append", 1, 10), he.TxnOp("append", 2, 20)]),
        ]
        rep_sia = he.verify_elle_si_history(txns_sia, {1: [10], 2: [20]})
        self.assertFalse(rep_sia.ok)
        self.assertTrue(any("G-SIa/G-SIb" in v for v in rep_sia.violations), rep_sia.violations)

        # G-SIb (missed update): T1 reads [] on k=1 (T1 -rw-> T2), T2 writes 10 then T1 writes 11 (T2 -ww-> T1).
        txns_sib = [
            he.TxnRecord(1, True, [he.TxnOp("r", 1, []), he.TxnOp("append", 1, 11)]),
            he.TxnRecord(2, True, [he.TxnOp("append", 1, 10)]),
        ]
        rep_sib = he.verify_elle_si_history(txns_sib, {1: [10, 11]})
        self.assertFalse(rep_sib.ok)
        self.assertTrue(any("G-SIa/G-SIb" in v for v in rep_sib.violations), rep_sib.violations)

        # P4 (lost committed write): T1 committed 10, missing from final state.
        txns_p4 = [
            he.TxnRecord(1, True, [he.TxnOp("append", 1, 10)]),
            he.TxnRecord(2, True, [he.TxnOp("append", 1, 20)]),
        ]
        rep_p4 = he.verify_elle_si_history(txns_p4, {1: [20]})
        self.assertFalse(rep_p4.ok)
        self.assertTrue(any("P4/LostWrite" in v for v in rep_p4.violations), rep_p4.violations)


class PciScorecardTest(unittest.TestCase):
    def test_pci_scorecard_evaluates_12_categories_and_skip_manifest(self) -> None:
        pci_path = REPO_ROOT / "scripts" / "pg_pci_scorecard.py"
        spec = importlib.util.spec_from_file_location("pg_pci_scorecard", pci_path)
        assert spec is not None and spec.loader is not None
        pci = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = pci
        spec.loader.exec_module(pci)

        report = pci.evaluate_pci(REPO_ROOT)
        self.assertEqual(len(report["categories"]), 12)
        self.assertGreater(report["overall_pci_pct"], 70.0)
        self.assertLessEqual(report["overall_pci_pct"], 100.0)
        m = report["skip_manifest"]
        self.assertGreaterEqual(m["pg_regress_files"], 32)
        self.assertGreaterEqual(m["pg_isolation_specs"], 7)
        self.assertGreater(m["total_skip_tags"], 0)
        md = pci.format_markdown(report)
        self.assertIn("PostgreSQL Compatibility Index (PCI) Scorecard", md)
        self.assertIn("| C1 |", md)
        self.assertIn("| C12 |", md)


class Sqlsmith4WayTest(unittest.TestCase):
    def test_compositional_sqlsmith_covers_all_types_empty_table_and_unopt_rewrite(self) -> None:
        so = _MOD.sqlancer_oracles
        cols = (
            so.ColumnInfo("id", "bigint"),
            so.ColumnInfo("age", "bigint"),
            so.ColumnInfo("tag", "text"),
            so.ColumnInfo("bal", "numeric"),
            so.ColumnInfo("active", "boolean"),
            so.ColumnInfo("flt", "double"),
            so.ColumnInfo("ts", "timestamptz"),
            so.ColumnInfo("doc", "json"),
            so.ColumnInfo("raw", "bytea"),
            so.ColumnInfo("arr", "int_array"),
            so.ColumnInfo("pad", "text"),
            so.ColumnInfo("tm", "time"),
            so.ColumnInfo("iv", "interval"),
            so.ColumnInfo("mood", "enum"),
            so.ColumnInfo("dt", "date"),
            so.ColumnInfo("u", "uuid"),
        )
        tables = [
            so.TableInfo("sm_users", cols),
            so.TableInfo("sm_items", cols),
            so.TableInfo("sm_empty", cols),
        ]
        qs = so.generate_sqlsmith_queries(tables, seed=42, count=36)
        self.assertEqual(len(qs), 36)
        # Reproducible for same seed.
        self.assertEqual(qs, so.generate_sqlsmith_queries(tables, seed=42, count=36))
        joined = "\n".join(qs)
        self.assertIn("sm_empty", joined)
        self.assertIn("ROW_NUMBER() OVER", joined)
        self.assertIn("corr_cnt", joined)
        self.assertIn("LATERAL", joined)
        self.assertIn("DISTINCT ON", joined)
        self.assertIn("WITH TIES", joined)
        self.assertNotIn(".pad", joined)

        # Fail-closed type normalization covers all SQL types and rejects unknown types loudly.
        self.assertEqual(so.normalize_pg_type("USER-DEFINED", "sm_mood"), "enum")
        self.assertEqual(so.normalize_pg_type("interval"), "interval")
        self.assertEqual(so.normalize_pg_type("time without time zone"), "time")
        self.assertEqual(so.normalize_pg_type("timestamp with time zone"), "timestamptz")
        self.assertEqual(so.normalize_pg_type("date"), "date")
        self.assertEqual(so.normalize_pg_type("uuid"), "uuid")
        with self.assertRaises(ValueError):
            so.normalize_pg_type("mystery_custom_type_xyz")

        rewritten = so.rewrite_unoptimized_sql(
            "WITH base AS (SELECT t0.id FROM sm_users t0) SELECT * FROM base JOIN sm_empty ON base.id = sm_empty.id",
            {"sm_users": "sm_users_unopt", "sm_empty": "sm_empty_unopt"},
        )
        self.assertIn("AS MATERIALIZED (SELECT", rewritten)
        self.assertIn("sm_users_unopt", rewritten)
        self.assertIn("sm_empty_unopt", rewritten)

    def test_build_env_with_fast_linker_uses_shared_detector(self) -> None:
        mod = _MOD
        with (
            mock.patch.dict(mod.os.environ, {"PATH": "/usr/bin"}, clear=True),
            mock.patch.object(
                mod.closeout_scope,
                "detect_fast_linker_env",
                return_value=(
                    {
                        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-C link-arg=-fuse-ld=mold"
                    },
                    "mold",
                ),
            ),
        ):
            env = mod._build_env_with_fast_linker()
        self.assertEqual(
            env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"],
            "-C link-arg=-fuse-ld=mold",
        )

    def test_pg_regress_expect_error_and_dual_error_ddl_warning(self) -> None:
        pgr = _MOD.pg_regress_runner
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "sample.sql"
            p.write_text(
                "-- @expect-error\nCREATE TABLE bad (x int);\nCREATE TABLE oops (x int);\n",
                encoding="utf-8",
            )
            rf = pgr.parse_pg_regress_file(p)
        self.assertEqual(len(rf.steps), 2)
        self.assertTrue(rf.steps[0].expect_error)
        self.assertFalse(rf.steps[1].expect_error)

        # @expect-error fails if both PG and RizzDB succeed, passes cleanly if both error.
        hard, warn = pgr.check_step_error_expectation(rf.steps[0], ("OK", None), ("OK", None))
        self.assertIsNotNone(hard)
        self.assertIsNone(warn)
        self.assertEqual(
            pgr.check_step_error_expectation(
                rf.steps[0], ("ERR", ("42601", "bad")), ("ERR", ("42601", "bad"))
            ),
            (None, None),
        )

        # Unannotated DDL dual-error emits a warning; annotated @sqlstate does not.
        hard2, warn2 = pgr.check_step_error_expectation(
            rf.steps[1], ("ERR", ("42P07", "dup")), ("ERR", ("42P07", "dup"))
        )
        self.assertIsNone(hard2)
        self.assertIsNotNone(warn2)
        self.assertIn("DDL errored on both PG", warn2 or "")

        rf.steps[1].check_sqlstate = True
        self.assertEqual(
            pgr.check_step_error_expectation(
                rf.steps[1], ("ERR", ("42P07", "dup")), ("ERR", ("42P07", "dup"))
            ),
            (None, None),
        )


if __name__ == "__main__":
    unittest.main()
