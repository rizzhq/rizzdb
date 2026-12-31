#!/usr/bin/env python3
"""In-process unit tests for `scripts/pg_rulings.py`, `-- @tie-keys`, and `XX*` refusal."""

from __future__ import annotations

import decimal
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import pg_regress_runner
import pg_rulings


def _load_verify_pg_compat():
    spec = importlib.util.spec_from_file_location(
        "verify_pg_compat_rulings_test", SCRIPTS_DIR / "verify-pg-compat.py"
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


_VPC = _load_verify_pg_compat()


class PgRulingsTest(unittest.TestCase):
    def test_checked_in_rulings_toml_loads_cleanly(self) -> None:
        ledger = pg_rulings.load_rulings(pg_rulings.DEFAULT_RULINGS_PATH)
        self.assertGreaterEqual(len(ledger.rulings), 11)
        self.assertEqual(len({r.id for r in ledger.rulings}), len(ledger.rulings))
        for r in ledger.rulings:
            self.assertIn(r.plane, pg_rulings.ALLOWED_PLANES)
            self.assertEqual(r.hits, 0)

    def test_loader_rejects_error_planes_and_xx_patterns(self) -> None:
        bad_plane = """
version = 1
[[ruling]]
id = "mask-internal"
plane = "wire:E"
kind = "oid-map"
ref = "doc"
owner = "query"
created = "2026-12-31"
pg_oids = [23]
rizz_oids = [20]
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_plane)

        bad_xx_stmt = """
version = 1
[[ruling]]
id = "bad-xx"
plane = "wire:oid"
kind = "oid-map"
stmt = "XX000"
ref = "doc"
owner = "query"
created = "2026-12-31"
pg_oids = [23]
rizz_oids = [20]
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_xx_stmt)

        bad_xx_id = """
version = 1
[[ruling]]
id = "mask-xx000-err"
plane = "wire:oid"
kind = "oid-map"
ref = "doc"
owner = "query"
created = "2026-12-31"
pg_oids = [23]
rizz_oids = [20]
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_xx_id)

        bad_unknown_key = """
version = 1
[[ruling]]
id = "ok-id"
plane = "wire:oid"
kind = "oid-map"
ref = "doc"
owner = "query"
created = "2026-12-31"
pg_oids = [23]
rizz_oids = [20]
sqlstate = "XX000"
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_unknown_key)

    def test_compare_query_outcome_hard_forbids_xx_internal_errors(self) -> None:
        for code in ("XX000", "XX001", "XX002", "xx000"):
            # Rejected even when check_sqlstate=False and PG also errored!
            err = _VPC.compare_query_outcome(
                ("ERR", ("42601", "syntax error")),
                ("ERR", (code, "internal panic")),
                check_sqlstate=False,
            )
            self.assertIsNotNone(err)
            assert err is not None
            self.assertIn("forbidden RizzDB internal error", err)

            # Rejected even if both returned XX000!
            err_both = _VPC.compare_query_outcome(
                ("ERR", (code, "pg internal")),
                ("ERR", (code, "rz internal")),
                check_sqlstate=True,
            )
            self.assertIsNotNone(err_both)

        # Unexpected PG XX000 also fails.
        err_pg = _VPC.compare_query_outcome(
            ("ERR", ("XX000", "pg internal")),
            ("ERR", ("42601", "syntax")),
            check_sqlstate=False,
        )
        self.assertIsNotNone(err_pg)
        assert err_pg is not None
        self.assertIn("unexpected PostgreSQL internal error", err_pg)

    def test_hit_accounting_and_stale_rulings(self) -> None:
        ledger = pg_rulings.load_rulings_text(
            """
version = 1
[[ruling]]
id = "oid-hit"
plane = "wire:oid"
kind = "oid-map"
pg_oids = [23]
rizz_oids = [20]
ref = "doc"
owner = "query"
created = "2026-12-31"
suites = ["pg-regress"]

[[ruling]]
id = "oid-stale"
plane = "wire:oid"
kind = "oid-map"
pg_oids = [700]
rizz_oids = [701]
ref = "doc"
owner = "query"
created = "2026-12-31"
suites = ["pg-regress"]
"""
        )
        self.assertIsNone(
            _VPC.compare_query_outcome(
                ("OK", [(1,)], (23,)),
                ("OK", [(1,)], (20,)),
                rulings=ledger,
            )
        )
        self.assertEqual(ledger.hit_summary(), {"oid-hit": 1, "oid-stale": 0})
        self.assertEqual([r.id for r in ledger.stale_rulings(["pg-regress"])], ["oid-stale"])
        self.assertEqual(ledger.stale_rulings(["pgwire"]), [])

    def test_tie_keys_directive_parsing_and_validation(self) -> None:
        rf = pg_regress_runner.parse_pg_regress_text(
            "-- @tie-keys=1\n"
            "SELECT a, b FROM t ORDER BY a;\n"
            "-- @tie-keys = Four, two\n"
            "SELECT four, two, id FROM t ORDER BY four, two;\n"
            "SELECT 1;\n"
        )
        self.assertEqual(len(rf.steps), 3)
        self.assertEqual(rf.steps[0].tie_keys, (1,))
        self.assertEqual(rf.steps[1].tie_keys, ("four", "two"))
        self.assertIsNone(rf.steps[2].tie_keys)

        bad_inputs = [
            "-- @tie-keys\nSELECT 1;\n",
            "-- @tie-keys=\nSELECT 1;\n",
            "-- @tie-keys=0\nSELECT 1;\n",
            "-- @tie-keys=-1\nSELECT 1;\n",
            "-- @tie-keys=1,,2\nSELECT 1;\n",
            "-- @tie-keys=1,1\nSELECT 1;\n",
            "-- @tie-keys=a,A\nSELECT 1;\n",
            "-- @unordered\n-- @tie-keys=1\nSELECT 1;\n",
            "-- @tie-keys=1\n-- @unordered\nSELECT 1;\n",
            "-- @tie-keys=1\n-- @tie-keys=2\nSELECT 1;\n",
            "-- @tie-keys=1\n",
        ]
        for bad in bad_inputs:
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                pg_regress_runner.parse_pg_regress_text(bad)

    def test_tie_group_multiset_normalization(self) -> None:
        # Permuted rows inside the same contiguous tie group MUST pass (ordinals & names & NULLs).
        self.assertIsNone(
            _VPC.compare_query_outcome(
                ("OK", [(1, "b"), (1, "a"), (2, "d"), (2, "c"), (None, "y"), (None, "x")]),
                ("OK", [(1, "a"), (1, "b"), (2, "c"), (2, "d"), (None, "x"), (None, "y")]),
                tie_keys=(1,),
            )
        )
        self.assertIsNone(
            _VPC.compare_query_outcome(
                ("OK", [(1, 10, "b"), (1, 10, "a"), (1, 20, "c")]),
                ("OK", [(1, 10, "a"), (1, 10, "b"), (1, 20, "c")]),
                tie_keys=("grp", "sub"),
                col_names=("grp", "sub", "tag"),
            )
        )
        # Group order reversed MUST fail.
        self.assertIsNotNone(
            _VPC.compare_query_outcome(
                ("OK", [(1, "a"), (2, "b")]),
                ("OK", [(2, "b"), (1, "a")]),
                tie_keys=(1,),
            )
        )
        # Equal keys split into non-contiguous runs MUST fail.
        self.assertIsNotNone(
            _VPC.compare_query_outcome(
                ("OK", [(1, "a"), (2, "b"), (1, "c")]),
                ("OK", [(1, "a"), (1, "c"), (2, "b")]),
                tie_keys=(1,),
            )
        )
        # Wrong row multiset inside a tie group MUST fail.
        self.assertIsNotNone(
            _VPC.compare_query_outcome(
                ("OK", [(1, "a"), (1, "b")]),
                ("OK", [(1, "a"), (1, "a")]),
                tie_keys=(1,),
            )
        )
        # Numeric DEC vs INT agg-diff values inside a tie-keyed query align cleanly.
        self.assertIsNone(
            _VPC.compare_query_outcome(
                ("OK", [(decimal.Decimal(10), "b"), (decimal.Decimal(10), "a")]),
                ("OK", [(10, "a"), (10, "b")]),
                tie_keys=(1,),
                sql="SELECT SUM(x), label FROM t GROUP BY label ORDER BY 1",
            )
        )

    def test_main_stale_rulings_audit_gating(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            fake_bin = td_path / "rizzdb-server"
            fake_bin.write_text("", encoding="utf-8")
            rulings_path = td_path / "rulings.toml"
            rulings_path.write_text(
                """
version = 1
[[ruling]]
id = "never-hit"
plane = "wire:oid"
kind = "oid-map"
pg_oids = [23]
rizz_oids = [20]
ref = "doc"
owner = "query"
created = "2026-12-31"
suites = ["pg-regress"]
""",
                encoding="utf-8",
            )

            class _FakeCtx:
                port = 54321

                def __enter__(self):
                    return self

                def __exit__(self, *_a):
                    return None

                def dsn(self) -> str:
                    return "postgresql://localhost:54321/test"

                def is_alive(self) -> bool:
                    return True

            class _FakeConn:
                def __enter__(self):
                    return self

                def __exit__(self, *_a):
                    return None

                def execute(self, sql: str):
                    m = mock.MagicMock()
                    if "server_version_num" in sql:
                        m.fetchone.return_value = ("190000",)
                    else:
                        m.fetchone.return_value = ("PostgreSQL 19.0",)
                    return m

            fake_psycopg = mock.MagicMock()
            fake_psycopg.connect.return_value = _FakeCtx()
            fake_psycopg.connect.return_value = _FakeConn()
            fake_rows = mock.MagicMock()
            fake_rows.tuple_row = object()

            with (
                mock.patch.dict(sys.modules, {"psycopg": fake_psycopg, "psycopg.rows": fake_rows}),
                mock.patch.object(_VPC, "find_pg_bin", return_value=td_path),
                mock.patch.object(_VPC, "LivePostgres", return_value=_FakeCtx()),
                mock.patch.object(_VPC, "LiveRizzDB", return_value=_FakeCtx()),
                mock.patch.object(
                    _VPC,
                    "run_pg_regress",
                    return_value=_VPC.SuiteResult(name="pg-regress", passed=1, failed=0),
                ),
                mock.patch.object(
                    _VPC,
                    "run_pgwire",
                    return_value=_VPC.SuiteResult(name="pgwire", passed=1, failed=0),
                ),
                mock.patch("sys.stderr"),
                mock.patch("sys.stdout"),
            ):
                # Full pg-regress with 0-hit rule -> auto-audit FAILS (exit 1).
                rc_fail = _VPC.main(
                    [
                        "--server-bin",
                        str(fake_bin),
                        "--rulings",
                        str(rulings_path),
                        "--suite",
                        "pg-regress",
                    ]
                )
                self.assertEqual(rc_fail, 1)

                # Single-file pg-regress -> auto-audit skipped (exit 0).
                rc_single = _VPC.main(
                    [
                        "--server-bin",
                        str(fake_bin),
                        "--rulings",
                        str(rulings_path),
                        "--suite",
                        "pg-regress",
                        "--pg-regress-file",
                        "limit",
                    ]
                )
                self.assertEqual(rc_single, 0)

                # Non-pg-regress suite (e.g. pgwire) -> auto-audit skipped (exit 0).
                rc_pgwire = _VPC.main(
                    [
                        "--server-bin",
                        str(fake_bin),
                        "--rulings",
                        str(rulings_path),
                        "--suite",
                        "pgwire",
                    ]
                )
                self.assertEqual(rc_pgwire, 0)

    def test_loader_rejects_xx_regex_wildcards_substrings_and_schema_violations(self) -> None:
        base_oid_map = (
            "version = 1\n"
            "[[ruling]]\n"
            'id = "{rid}"\n'
            'plane = "wire:oid"\n'
            'kind = "oid-map"\n'
            'stmt = "{stmt}"\n'
            "pg_oids = [23]\n"
            "rizz_oids = [20]\n"
            'ref = "{ref}"\n'
            'owner = "query"\n'
            'created = "2026-12-31"\n'
            'rationale = "{rationale}"\n'
        )
        for bad_stmt in (
            "XX.*",
            "XX.+",
            "XX[0-9]{3}",
            "XX00[012]",
            "prefix_XX000",
            "XX000_suffix",
            "x{2}000",
            "XX\\\\d{3}",
        ):
            with self.assertRaises(pg_rulings.RulingConfigError, msg=f"stmt={bad_stmt!r}"):
                pg_rulings.load_rulings_text(
                    base_oid_map.format(rid="ok-id", stmt=bad_stmt, ref="doc", rationale="ok")
                )

        for bad_id in ("myxx000", "xx000foo", "bad-xx001-mask"):
            with self.assertRaises(pg_rulings.RulingConfigError, msg=f"id={bad_id!r}"):
                pg_rulings.load_rulings_text(
                    base_oid_map.format(rid=bad_id, stmt="SELECT", ref="doc", rationale="ok")
                )

        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(
                base_oid_map.format(
                    rid="ok-id", stmt="SELECT", ref="doc", rationale="mask XX000 internal error"
                )
            )
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(
                base_oid_map.format(rid="ok-id", stmt="SELECT", ref="doc#XX000", rationale="ok")
            )

        # Invalid numeric tag ("STR") for rows:cell must be rejected at load time.
        bad_tag = """
version = 1
[[ruling]]
id = "bad-tag"
plane = "rows:cell"
kind = "dec-int-exact"
stmt = "SUM"
pg_tag = "DEC"
rizz_tag = "STR"
ref = "doc"
owner = "exec"
created = "2026-12-31"
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_tag)

        # Kind-irrelevant keys (e.g., min_scale on oid-map, pg_oids on oid-min) must be rejected.
        bad_kind_key = """
version = 1
[[ruling]]
id = "bad-kind-key"
plane = "wire:oid"
kind = "oid-map"
pg_oids = [23]
rizz_oids = [20]
min_scale = 16
ref = "doc"
owner = "query"
created = "2026-12-31"
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_kind_key)

        bad_oid_min_key = """
version = 1
[[ruling]]
id = "bad-oid-min-key"
plane = "wire:oid"
kind = "oid-min"
min_oid = 16384
pg_oids = [23]
ref = "doc"
owner = "query"
created = "2026-12-31"
"""
        with self.assertRaises(pg_rulings.RulingConfigError):
            pg_rulings.load_rulings_text(bad_oid_min_key)

    def test_dec_scale_round_handles_over_28_digit_decimals(self) -> None:
        ledger = pg_rulings.load_rulings(pg_rulings.DEFAULT_RULINGS_PATH)
        # 38-digit PG Decimal rounded to 16 fractional digits in RizzDB must match without InvalidOperation.
        self.assertIsNone(
            _VPC.compare_query_outcome(
                ("OK", [(decimal.Decimal("12345678901234567890.123456789012345678"),)]),
                ("OK", [(decimal.Decimal("12345678901234567890.1234567890123457"),)]),
                sql="SELECT AVG(x) FROM t",
                rulings=ledger,
            )
        )
        # Wrong last digit on 38-digit Decimal must still fail cleanly.
        self.assertIsNotNone(
            _VPC.compare_query_outcome(
                ("OK", [(decimal.Decimal("12345678901234567890.123456789012345678"),)]),
                ("OK", [(decimal.Decimal("12345678901234567890.1234567890123456"),)]),
                sql="SELECT AVG(x) FROM t",
                rulings=ledger,
            )
        )

    def test_tie_keys_rejects_non_select_block_leaks_and_mixed_duplicates(self) -> None:
        # Block-boundary leaks across -- @tx, -- @end_tx, -- @include, -- @copy_stdin must fail.
        for bad in (
            "-- @tie-keys=1\n-- @tx\nBEGIN;\nSELECT 1;\nCOMMIT;\n-- @end_tx\n",
            "-- @tx\nSELECT 1;\n-- @tie-keys=1\n-- @end_tx\nSELECT 2;\n",
            "COPY t FROM STDIN;\n-- @tie-keys=1\n-- @copy_stdin\n-- |1\n-- @end_copy\n",
        ):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                pg_regress_runner.parse_pg_regress_text(bad)

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            (td_path / "inc.sql").write_text("SELECT 1;\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                pg_regress_runner.parse_pg_regress_text(
                    "-- @tie-keys=1\n-- @include inc.sql\n",
                    base_dir=td_path,
                )

        # Non-row-returning statement (pg_val is None) MUST fail when tie_keys is set.
        err_ins = _VPC.compare_query_outcome(
            ("OK", None),
            ("OK", None),
            tie_keys=(999,),
            col_names=None,
            sql="INSERT INTO t VALUES (1)",
        )
        self.assertIsNotNone(err_ins)
        assert err_ins is not None
        self.assertIn("non-row-returning", err_ins)

        # Mixed ordinal + name pointing to the same column MUST fail.
        with self.assertRaises(ValueError):
            _VPC.resolve_tie_key_indices((1, "a"), ("a", "b"), 2)
        err_dup = _VPC.compare_query_outcome(
            ("OK", [(1, 2)]),
            ("OK", [(1, 2)]),
            tie_keys=(1, "a"),
            col_names=("a", "b"),
        )
        self.assertIsNotNone(err_dup)
        assert err_dup is not None
        self.assertIn("duplicate column reference", err_dup)

    def test_audit_pass_counts_eligible_rulings_only(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            fake_bin = td_path / "rizzdb-server"
            fake_bin.write_text("", encoding="utf-8")
            rulings_path = td_path / "rulings.toml"
            rulings_path.write_text(
                """
version = 1
[[ruling]]
id = "only-pg-regress"
plane = "wire:oid"
kind = "oid-map"
pg_oids = [23]
rizz_oids = [20]
ref = "doc"
owner = "query"
created = "2026-12-31"
suites = ["pg-regress"]
""",
                encoding="utf-8",
            )

            class _FakeCtx:
                port = 54321

                def __enter__(self):
                    return self

                def __exit__(self, *_a):
                    return None

                def dsn(self) -> str:
                    return "postgresql://localhost:54321/test"

                def is_alive(self) -> bool:
                    return True

            class _FakeConn:
                def __enter__(self):
                    return self

                def __exit__(self, *_a):
                    return None

                def execute(self, sql: str):
                    m = mock.MagicMock()
                    if "server_version_num" in sql:
                        m.fetchone.return_value = ("190000",)
                    else:
                        m.fetchone.return_value = ("PostgreSQL 19.0",)
                    return m

            fake_psycopg = mock.MagicMock()
            fake_psycopg.connect.return_value = _FakeConn()
            fake_rows = mock.MagicMock()
            fake_rows.tuple_row = object()
            out_buf = mock.MagicMock()
            captured: list[str] = []
            out_buf.write.side_effect = captured.append

            with (
                mock.patch.dict(sys.modules, {"psycopg": fake_psycopg, "psycopg.rows": fake_rows}),
                mock.patch.object(_VPC, "find_pg_bin", return_value=td_path),
                mock.patch.object(_VPC, "LivePostgres", return_value=_FakeCtx()),
                mock.patch.object(_VPC, "LiveRizzDB", return_value=_FakeCtx()),
                mock.patch.object(
                    _VPC,
                    "run_pgwire",
                    return_value=_VPC.SuiteResult(name="pgwire", passed=1, failed=0),
                ),
                mock.patch("sys.stderr"),
                mock.patch("sys.stdout", out_buf),
            ):
                rc = _VPC.main(
                    [
                        "--server-bin",
                        str(fake_bin),
                        "--rulings",
                        str(rulings_path),
                        "--suite",
                        "pgwire",
                        "--audit-rulings",
                    ]
                )
                self.assertEqual(rc, 0)
                joined = "".join(captured)
                self.assertIn("0/1 active, 0 stale, hits=0", joined)


if __name__ == "__main__":
    unittest.main()
