#!/usr/bin/env python3
"""Unit tests of `scripts/bench/manifest.py` against mocked GCS/GCE (`benchgcs.py`)."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "bench"))

import benchgcs
import manifest

VM_DONE = {"name": "rizzdb-run-r1", "status": "TERMINATED", "run": "r1"}
VM_BUSY = {"name": "rizzdb-run-r2", "status": "RUNNING", "run": "r2"}


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


FILES = {
    "r1": {"b.txt": "bee", "a/c.csv": "x,y\n"},
    "r2": {"z": ""},
}


class Manifest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.out = self.tmp / "runs.tsv"

    def tearDown(self):
        self._tmp.cleanup()

    def _run_with(self, runs_seq, files_map=FILES):
        seq = list(runs_seq)
        fetched = []

        def fake_fetch_runs(path, **kw):
            item = seq.pop(0) if len(seq) > 1 else seq[0]
            if isinstance(item, str):
                Path(path).write_text(item, encoding="utf-8")
                return {}
            Path(path).write_text(json.dumps(item), encoding="utf-8")
            return item

        def fake_fetch_run(run, dest, **kw):
            fetched.append(run)
            for rel, text in files_map[run].items():
                p = Path(dest) / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(text, encoding="utf-8")
            return sorted(files_map[run])

        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(benchgcs, "fetch_runs", side_effect=fake_fetch_runs),
            mock.patch.object(benchgcs, "fetch_run", side_effect=fake_fetch_run),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            rc = manifest.main([str(self.out)])
        return (
            types.SimpleNamespace(returncode=rc, stdout=out.getvalue(), stderr=err.getvalue()),
            fetched,
        )

    def test_writes_sorted_manifest(self):
        p, _ = self._run_with([{"runs": ["r1", "r2"], "active": [VM_DONE]}])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(
            self.out.read_text(),
            f"r1\ta/c.csv\t4\t{sha('x,y' + chr(10))}\n"
            f"r1\tb.txt\t3\t{sha('bee')}\n"
            f"r2\tz\t0\t{sha('')}\n",
        )
        self.assertIn("manifest: 2 runs, 3 files into ", p.stdout)

    def test_skips_the_run_an_active_vm_writes(self):
        self.out.write_text("old\n")
        p, fetched = self._run_with([{"runs": ["r1", "r2"], "active": [VM_DONE, VM_BUSY]}])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(fetched, ["r1"])
        self.assertIn("manifest: VM rizzdb-run-r2 (RUNNING, run r2) is active", p.stderr)
        self.assertEqual(
            self.out.read_text(),
            f"r1\ta/c.csv\t4\t{sha('x,y' + chr(10))}\nr1\tb.txt\t3\t{sha('bee')}\n",
        )
        self.assertIn("skipped the active run(s) r2", p.stdout)

    def test_every_run_active_writes_nothing(self):
        busy1 = {"name": "rizzdb-run-r1", "status": "RUNNING", "run": "r1"}
        p, _ = self._run_with([{"runs": ["r1", "r2"], "active": [busy1, VM_BUSY]}])
        self.assertEqual(p.returncode, 1)
        self.assertIn("every listed run is active; nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_vm_started_during_the_fetches(self):
        p, _ = self._run_with(
            [
                {"runs": ["r1", "r2"], "active": []},
                {"runs": ["r1", "r2"], "active": [VM_BUSY]},
            ]
        )
        self.assertEqual(p.returncode, 1)
        self.assertIn("a bench VM is writing a fetched run (r2); nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_a_new_run_during_the_fetches_is_left_for_later(self):
        new = {"name": "rizzdb-run-r3", "status": "RUNNING", "run": "r3"}
        p, _ = self._run_with(
            [
                {"runs": ["r1", "r2"], "active": []},
                {"runs": ["r1", "r2", "r3"], "active": [new]},
            ]
        )
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("manifest: 2 runs, 3 files into ", p.stdout)

    def test_run_list_changed_while_fetching(self):
        p, _ = self._run_with(
            [
                {"runs": ["r1", "r2"], "active": []},
                {"runs": ["r1"], "active": []},
            ]
        )
        self.assertEqual(p.returncode, 1)
        self.assertIn("the bucket's run list changed while fetching; nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_no_runs(self):
        p, _ = self._run_with([{"runs": [], "active": []}])
        self.assertEqual((p.returncode, p.stderr), (1, "manifest: the bucket lists no runs\n"))

    def test_invalid_json(self):
        for body in ("<html>", "{}", '{"runs": [], "active": [{"name": "x"}]}'):
            with self.subTest(body=body):
                p, _ = self._run_with([body])
                self.assertEqual(p.returncode, 1)
                self.assertIn("manifest: the run list is not valid bench JSON", p.stderr)
                self.assertFalse(self.out.exists())

    def test_bad_lines(self):
        good = "r\tf\t3\t" + "a" * 64
        self.assertEqual(manifest.bad_lines([good]), [])
        bad = [
            "r\tf\t3",
            "\tf\t3\t" + "a" * 64,
            "r\t\t3\t" + "a" * 64,
            "r\tf\tx\t" + "a" * 64,
            "r\tf\t3\t" + "a" * 63,
            "r\tf\t3\t" + "A" * 64,
            "r\tf\t3\t" + "g" * 64,
            "r\tf\t3\t" + "a" * 64 + "\textra",
        ]
        got = manifest.bad_lines([good, *bad])
        self.assertEqual(got, [f"{i}: {line}" for i, line in enumerate(bad, 2)])


if __name__ == "__main__":
    unittest.main()
