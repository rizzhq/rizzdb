#!/usr/bin/env python3
"""Unit tests of `scripts/bench/verify-raw.py` against a local HTTP server: equal, different
and absent files (absent in a listed run, in an unlisted run, outside any run directory), the
LIST file, a missing raw directory and zero files compared. Run by
`scripts/check-scripts.py`; alone: `python3 scripts/tests/verify_raw_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import importlib.util
import io
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "bench"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from fake_gateway import FakeGateway, run_listing, runs_body

spec = importlib.util.spec_from_file_location("verify_raw", ROOT / "scripts/bench/verify-raw.py")
verify_raw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_raw)


class VerifyRaw(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.raw = self.tmp / "raw"
        self.work = self.tmp / "work"
        self.work.mkdir()
        self.list = self.tmp / "list.tsv"

    def tearDown(self):
        self._tmp.cleanup()

    def put(self, rel, text):
        p = self.raw / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def verify(self, routes):
        out, err = io.StringIO(), io.StringIO()
        with (
            FakeGateway(routes) as gw,
            mock.patch.dict("os.environ", gw.gateway_env()),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            status = verify_raw.verify(self.raw, self.work, str(self.list))
        return status, out.getvalue(), err.getvalue()

    def routes(self):
        routes = {"/runs": (200, runs_body(["r1", "r2"]))}
        routes.update([run_listing("r1", ["same", "diff"]), run_listing("r2", ["only"])])
        routes["/runs/r1/files/same"] = (200, "aaa")
        routes["/runs/r1/files/diff"] = (200, "remote")
        routes["/runs/r2/files/only"] = (200, "o")
        return routes

    def test_all_equal(self):
        self.put("r1/same", "aaa")
        self.put("r2/only", "o")
        status, out, err = self.verify(self.routes())
        self.assertEqual(status, 0, err)
        self.assertEqual(out, "compared 2\nequal 2\ndifferent 0\nabsent 0\n")
        self.assertEqual(self.list.read_text(), "equal\tr1/same\t3\nequal\tr2/only\t1\n")

    def test_different_and_absent(self):
        self.put("r1/same", "aaa")
        self.put("r1/diff", "local")  # same length class, other content
        self.put("r1/extra", "not in the listing")
        self.put("r3/unlisted", "xy")  # a run the gateway does not list
        self.put("stray.txt", "s")
        status, out, _ = self.verify(self.routes())
        self.assertEqual(status, 1)
        self.assertEqual(
            out,
            "different: r1/diff (5 bytes)\n"
            "absent: r1/extra (18 bytes)\n"
            "absent: r3/unlisted (2 bytes)\n"
            "absent: stray.txt (1 bytes, outside any run directory)\n"
            "compared 5\nequal 1\ndifferent 1\nabsent 3\n",
        )
        self.assertEqual(
            self.list.read_text(),
            "different\tr1/diff\t5\nabsent\tr1/extra\t18\nequal\tr1/same\t3\n"
            "absent\tr3/unlisted\t2\nabsent\tstray.txt\t1\n",
        )

    def test_nothing_compared_fails(self):
        self.raw.mkdir()
        status, out, err = self.verify(self.routes())
        self.assertEqual(status, 1)
        self.assertIn("compared 0\n", out)
        self.assertIn("no file under", err)

    def test_missing_raw_directory(self):
        status, out, err = self.verify(self.routes())
        self.assertEqual((status, out), (1, ""))
        self.assertIn("does not exist", err)

    def test_fetch_failure_stops(self):
        self.put("r1/same", "aaa")
        routes = self.routes()
        routes["/runs/r1"] = (403, "no")
        status, out, err = self.verify(routes)
        self.assertEqual((status, out), (1, ""))
        self.assertIn("verify-raw: fetching run r1 failed; stopped", err)


if __name__ == "__main__":
    unittest.main()
