#!/usr/bin/env python3
"""Self-test of `scripts/bench/compare-results.py` (Phase 30b item 9, spec "Test plan": equal,
float within and beyond tolerance, missing row, extra row).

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
        self.assert_result("x\n1000000.0\n", "x\n1000000.0009\n", 0, "equal: 1 rows")

    def test_float_beyond_tolerance(self):
        self.assert_result("x\n1000000.0\n", "x\n1000000.002\n", 1, "different")

    def test_integer_against_float_uses_the_tolerance(self):
        self.assert_result("x\n3\n", "x\n3.0\n", 0, "equal: 1 rows")

    def test_integers_compare_exactly(self):
        # 2^53 + 1 against 2^53: equal as floats, different as integers.
        self.assert_result("x\n9007199254740993\n", "x\n9007199254740992\n", 1, "different")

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
