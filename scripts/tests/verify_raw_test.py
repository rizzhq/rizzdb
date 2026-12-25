#!/usr/bin/env python3
"""Unit tests of `scripts/bench/verify-raw.py` against mocked GCS (`benchgcs.py`)."""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "bench"))

import benchgcs

spec = importlib.util.spec_from_file_location("verify_raw", ROOT / "scripts/bench/verify-raw.py")
assert spec is not None and spec.loader is not None
verify_raw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_raw)

REMOTE = {
    "r1": {"same": "aaa", "diff": "remote"},
    "r2": {"only": "o"},
}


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

    def put(self, rel: str, text: str):
        p = self.raw / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def verify(self, remote=REMOTE, fail_run=None):
        def fake_fetch_runs(path, **kw):
            Path(path).write_text(
                json.dumps({"active": [], "runs": sorted(remote)}), encoding="utf-8"
            )

        def fake_fetch_run(run, dest, **kw):
            if run == fail_run:
                raise benchgcs.FetchError("denied")
            for rel, text in remote[run].items():
                p = Path(dest) / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(text, encoding="utf-8")
            return sorted(remote[run])

        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(benchgcs, "fetch_runs", side_effect=fake_fetch_runs),
            mock.patch.object(benchgcs, "fetch_run", side_effect=fake_fetch_run),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            status = verify_raw.verify(self.raw, self.work, str(self.list))
        return status, out.getvalue(), err.getvalue()

    def test_all_equal(self):
        self.put("r1/same", "aaa")
        self.put("r2/only", "o")
        status, out, err = self.verify()
        self.assertEqual(status, 0, err)
        self.assertEqual(out, "compared 2\nequal 2\ndifferent 0\nabsent 0\n")
        self.assertEqual(self.list.read_text(), "equal\tr1/same\t3\nequal\tr2/only\t1\n")

    def test_different_and_absent(self):
        self.put("r1/same", "aaa")
        self.put("r1/diff", "local")
        self.put("r1/extra", "not in the listing")
        self.put("r3/unlisted", "xy")
        self.put("stray.txt", "s")
        status, out, _ = self.verify()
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
        status, out, err = self.verify()
        self.assertEqual(status, 1)
        self.assertIn("compared 0\n", out)
        self.assertIn("no file under", err)

    def test_missing_raw_directory(self):
        status, out, err = self.verify()
        self.assertEqual((status, out), (1, ""))
        self.assertIn("does not exist", err)

    def test_fetch_failure_stops(self):
        self.put("r1/same", "aaa")
        status, out, err = self.verify(fail_run="r1")
        self.assertEqual((status, out), (1, ""))
        self.assertIn("verify-raw: fetching run r1 failed; stopped", err)


if __name__ == "__main__":
    unittest.main()
