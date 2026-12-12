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

    def test_norm_val_and_norm_rows(self) -> None:
        mod = _MOD
        self.assertEqual(mod.norm_val(None), ("NULL",))
        self.assertEqual(mod.norm_val(True), ("BOOL", True))
        self.assertEqual(mod.norm_val(1), ("NUM", decimal.Decimal(1)))
        self.assertNotEqual(mod.norm_val(True), mod.norm_val(1))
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
                ("OK", [(1, decimal.Decimal("1.50"))]),
                ("OK", [(1, decimal.Decimal("1.5"))]),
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


if __name__ == "__main__":
    unittest.main()
