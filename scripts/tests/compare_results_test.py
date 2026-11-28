#!/usr/bin/env python3
"""Self-test of `scripts/bench/compare-results.py` (Phase 30b item 9, spec "Test plan": equal,
float within and beyond tolerance, missing row, extra row; the review of items 9-12, rows 6
and 7: plain literals exact, `--float-columns`, `--min-rows`, overflow and the other paths).

Each case writes two CSV files to a temporary directory and runs the script on them as the
startup script does. Run by `scripts/check-scripts.sh`; alone:
`python3 scripts/tests/compare_results_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "compare-results.py"

Q2 = "category,sum\n-1,5\n0,100\n1,250\n2,7\n"


class CompareResults(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def run_on(self, left, right, *flags):
        a, b = self.tmp / "left.csv", self.tmp / "right.csv"
        a.write_text(left, encoding="utf-8")
        b.write_text(right, encoding="utf-8")
        p = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *flags, str(a), str(b)],
            capture_output=True,
            text=True,
            check=False,
        )
        return p.returncode, p.stdout + p.stderr

    def assert_result(self, left, right, code, needle, *flags):
        rc, out = self.run_on(left, right, *flags)
        self.assertEqual(rc, code, f"exit {rc}, expected {code}\n{out}")
        self.assertIn(needle, out, out)

    def test_equal(self):
        self.assert_result(Q2, Q2, 0, "equal: 4 rows")

    def test_equal_in_another_order_without_order_by(self):
        shuffled = "category,sum\n2,7\n0,100\n-1,5\n1,250\n"
        self.assert_result(Q2, shuffled, 0, "equal: 4 rows")

    def test_another_order_differs_with_order_by(self):
        swapped = "category,sum\n0,100\n-1,5\n1,250\n2,7\n"
        self.assert_result(Q2, swapped, 1, "row 1: -1,5 != 0,100", "--ordered")

    def test_float_within_tolerance(self):
        self.assert_result("x\n1.0e6\n", "x\n1.0000000009e6\n", 0, "equal: 1 rows")

    def test_float_beyond_tolerance(self):
        self.assert_result("x\n1.0e6\n", "x\n1.000000002e6\n", 1, "different")

    def test_the_tolerance_bound_is_inclusive_and_exact(self):
        # |1e9 - 999999999| = 1 = 1e-9 * 1e9: equal; a hair more is not (exact arithmetic).
        self.assert_result("x\n1e9\n", "x\n999999999\n", 0, "equal: 1 rows")
        self.assert_result("x\n1e9\n", "x\n999999998.9999\n", 1, "different")

    def test_plain_against_exponent_form_uses_the_tolerance(self):
        self.assert_result("x\n3\n", "x\n3e0\n", 0, "equal: 1 rows")
        self.assert_result("x\n1000000.0\n", "x\n1.0000000009E+6\n", 0, "equal: 1 rows")

    def test_integers_compare_exactly(self):
        # 2^53 + 1 against 2^53: equal as floats, different as integers.
        self.assert_result("x\n9007199254740993\n", "x\n9007199254740992\n", 1, "different")

    # Review of items 9-12, row 6: two plain literals compare exactly, as their text.

    def test_long_decimals_compare_exactly(self):
        self.assert_result("x\n12345678901234567.89\n", "x\n12345678901234567.88\n", 1,
                           "different")
        self.assert_result("x\n12345678901234567.89\n", "x\n12345678901234567.89\n", 0,
                           "equal: 1 rows")

    def test_plain_decimals_within_the_float_tolerance_differ(self):
        self.assert_result("x\n1000000.0\n", "x\n1000000.0009\n", 1, "different")

    def test_differently_written_equal_numbers_differ(self):
        self.assert_result("x\n007\n", "x\n7\n", 1, "different")
        self.assert_result("x\n1.0\n", "x\n1.00\n", 1, "different")
        self.assert_result("x\n3\n", "x\n3.0\n", 1, "different")
        self.assert_result("x\n+5\n", "x\n5\n", 1, "different")

    def test_float_columns_compare_plain_decimals_with_the_tolerance(self):
        flags = ("--float-columns", "x")
        self.assert_result("x,k\n1000000.0,7\n", "x,k\n1000000.0009,7\n", 0, "equal: 1 rows",
                           *flags)
        self.assert_result("x,k\n1.0,7\n", "x,k\n1.00,7\n", 0, "equal: 1 rows", *flags)
        self.assert_result("x,k\n1000000.0,7\n", "x,k\n1000000.002,7\n", 1, "different",
                           *flags)
        # Only the named column: k stays exact.
        self.assert_result("x,k\n1.0,7\n", "x,k\n1.0,007\n", 1, "different", *flags)
        # A string in a float column compares exactly.
        self.assert_result("x\nabc\n", "x\nabc\n", 0, "equal: 1 rows", *flags)
        self.assert_result("x\nabc\n", "x\n1.0\n", 1, "different", *flags)

    def test_an_unknown_float_column_is_a_usage_error(self):
        self.assert_result("x\n1\n", "x\n1\n", 2, "no column y", "--float-columns", "y")

    def test_min_rows(self):
        self.assert_result("sum\n", "sum\n", 1, "too few rows: 0 and 0 (at least 1)",
                           "--min-rows", "1")
        self.assert_result("sum\n5\n", "sum\n", 1, "too few rows: 1 and 0", "--min-rows", "1")
        self.assert_result("sum\n5\n", "sum\n5\n", 0, "equal: 1 rows", "--min-rows", "1")
        self.assert_result("sum\n5\n", "sum\n5\n", 1, "too few rows: 1 and 1 (at least 2)",
                           "--min-rows", "2")
        self.assert_result("sum\n5\n", "sum\n5\n", 2, "--min-rows", "--min-rows", "-1")

    # Review row 7: the paths the first self-test left out.

    def test_nan_and_infinities(self):
        self.assert_result("x\nnan\n", "x\nNaN\n", 0, "equal: 1 rows")
        self.assert_result("x\nnan\n", "x\n1\n", 1, "different")
        self.assert_result("x\ninf\n", "x\nInfinity\n", 0, "equal: 1 rows")
        self.assert_result("x\ninf\n", "x\n-inf\n", 1, "different")
        self.assert_result("x\ninf\n", "x\n1e308\n", 1, "different")
        # nan sorts last on both sides, so the other rows still pair.
        self.assert_result("x\nnan\n2\n1\n", "x\n1\n2\nnan\n", 0, "equal: 3 rows")

    def test_huge_numbers_do_not_overflow(self):
        huge = "1" + "0" * 400
        rc, out = self.run_on(f"x\n{huge}\n", "x\n1.5e0\n")
        self.assertEqual(rc, 1, out)
        self.assertNotIn("Traceback", out)
        self.assert_result(f"x\n{huge}\n", "x\n1e400\n", 0, "equal: 1 rows")
        self.assert_result("x\n1e400\n", "x\n2e400\n", 1, "different")
        rc, out = self.run_on("x\n9e999999\n", "x\n-9e999999\n")
        self.assertEqual(rc, 1, out)
        self.assertIn("cannot compare", out)
        self.assertNotIn("Traceback", out)

    def test_rows_of_different_length(self):
        rc, out = self.run_on("a,b\n1,2\n", "a,b\n1\n")
        self.assertEqual(rc, 1, out)
        self.assertIn("row 1: 1,2 != 1", out)

    def test_many_differences_are_cut_after_twenty(self):
        left = "x\n" + "".join(f"{k}\n" for k in range(30))
        right = "x\n" + "".join(f"{k + 100}\n" for k in range(30))
        rc, out = self.run_on(left, right)
        self.assertEqual(rc, 1, out)
        self.assertEqual(sum(1 for line in out.splitlines() if line.startswith("  only")), 20, out)
        self.assertIn("... 40 more", out)

    def test_ordered_extra_and_missing_rows(self):
        self.assert_result("x\n1\n", "x\n1\n2\n", 1, "only right: 2", "--ordered")
        self.assert_result("x\n1\n2\n", "x\n1\n", 1, "only left: 2", "--ordered")

    def test_tolerance_equal_values_can_mis_pair_and_fail_closed(self):
        # Sorted, (1.0, b) meets (1.0, a): the sides are equal under the tolerance as
        # multisets, but the walk pairs by sort order and reports a difference (never a false
        # "equal"). Q1-Q3 hold integers only, so the case cannot arise there.
        left = "x,y\n1.0e0,b\n1.0000000001e0,a\n"
        right = "x,y\n1.0000000001e0,b\n1.0e0,a\n"
        self.assert_result(left, right, 1, "different")

    def test_numbers_against_strings(self):
        self.assert_result("x\nabc\n", "x\n1\n", 1, "different")
        self.assert_result("x\n1\nabc\n", "x\nabc\n1\n", 0, "equal: 2 rows")

    def test_strings_compare_exactly(self):
        self.assert_result("name\nabc\n", "name\nabc \n", 1, "different")
        self.assert_result("name\nabc\n", "name\nabc\n", 0, "equal: 1 rows")

    def test_missing_row(self):
        missing = "category,sum\n-1,5\n0,100\n2,7\n"
        rc, out = self.run_on(Q2, missing)
        self.assertEqual(rc, 1, out)
        self.assertIn("row count: 4 != 3", out)
        self.assertIn("only left: 1,250", out)
        self.assertNotIn("only right", out, "one missing row is one difference")

    def test_extra_row(self):
        extra = Q2 + "3,1\n"
        rc, out = self.run_on(Q2, extra)
        self.assertEqual(rc, 1, out)
        self.assertIn("row count: 4 != 5", out)
        self.assertIn("only right: 3,1", out)

    def test_changed_value(self):
        changed = "category,sum\n-1,5\n0,101\n1,250\n2,7\n"
        rc, out = self.run_on(Q2, changed)
        self.assertEqual(rc, 1, out)
        self.assertIn("only left: 0,100", out)
        self.assertIn("only right: 0,101", out)

    def test_header_differs(self):
        self.assert_result(Q2, Q2.replace("sum", "total", 1), 1, "header: category,sum")

    def test_empty_results_are_equal(self):
        self.assert_result("sum\n", "sum\n", 0, "equal: 0 rows")

    def test_missing_file_is_an_error(self):
        a = self.tmp / "left.csv"
        a.write_text(Q2, encoding="utf-8")
        p = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), str(a), str(self.tmp / "absent.csv")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(p.returncode, 2, p.stdout + p.stderr)

    def test_empty_file_is_an_error(self):
        rc, out = self.run_on("", Q2)
        self.assertEqual(rc, 2, out)
        self.assertIn("no header line", out)

    def test_a_field_over_the_csv_limit_is_an_error(self):
        rc, out = self.run_on("x\n" + "a" * 200_000 + "\n", Q2)
        self.assertEqual(rc, 2, out)
        self.assertNotIn("Traceback", out)

    def test_a_file_that_is_not_utf8_is_an_error(self):
        a = self.tmp / "left.csv"
        a.write_bytes(b"x\n\xff\xfe\n")
        b = self.tmp / "right.csv"
        b.write_text("x\n1\n", encoding="utf-8")
        p = subprocess.run([sys.executable, "-I", str(SCRIPT), str(a), str(b)],
                           capture_output=True, text=True, check=False)
        self.assertEqual(p.returncode, 2, p.stdout + p.stderr)
        self.assertNotIn("Traceback", p.stdout + p.stderr)

    def test_help_exits_0(self):
        p = subprocess.run([sys.executable, "-I", str(SCRIPT), "--help"],
                           capture_output=True, text=True, check=False)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertIn("--min-rows", p.stdout)

    def test_usage_error(self):
        p = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "only-one.csv"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(p.returncode, 2, p.stdout + p.stderr)


if __name__ == "__main__":
    unittest.main()
