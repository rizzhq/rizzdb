#!/usr/bin/env python3
"""Unit tests of `scripts/bench/manifest.py` against a local HTTP server: the manifest of two
runs, the run an active bench VM writes skipped (and a refusal when a VM writes a fetched run
after the fetches), a changed run list,
no runs, a run list that is not the gateway's JSON, and the line check. Run by
`scripts/check-scripts.py`; alone: `python3 scripts/tests/manifest_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "manifest.py"
sys.path.insert(0, str(ROOT / "scripts" / "bench"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import manifest
from fake_gateway import FakeGateway, run_listing, runs_body

VM_DONE = {"name": "vm1", "status": "TERMINATED", "run": "r1"}
VM_BUSY = {"name": "vm2", "status": "RUNNING", "run": "r2"}


def sha(text):
    return hashlib.sha256(text.encode()).hexdigest()


def two_runs(runs_answers):
    routes = {"/runs": runs_answers}
    routes.update([run_listing("r1", ["b.txt", "a/c.csv"]), run_listing("r2", ["z"])])
    routes["/runs/r1/files/b.txt"] = (200, "bee")
    routes["/runs/r1/files/a/c.csv"] = (200, "x,y\n")
    routes["/runs/r2/files/z"] = (200, "")
    return routes


class Manifest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.out = self.tmp / "runs.tsv"

    def tearDown(self):
        self._tmp.cleanup()

    def cli(self, gw):
        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.dict(os.environ, gw.gateway_env(), clear=True),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            rc = manifest.main([str(self.out)])
        return types.SimpleNamespace(returncode=rc, stdout=out.getvalue(), stderr=err.getvalue())

    def test_writes_sorted_manifest(self):
        ok = (200, runs_body(["r1", "r2"], [VM_DONE]))
        with FakeGateway(two_runs(ok)) as gw:
            p = self.cli(gw)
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
        with FakeGateway(two_runs((200, runs_body(["r1", "r2"], [VM_DONE, VM_BUSY])))) as gw:
            p = self.cli(gw)
            fetched = {r for r, _ in gw.requests}
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertFalse([r for r in fetched if r.startswith("/runs/r2")])  # r2 not fetched
        self.assertIn("manifest: VM vm2 (RUNNING, run r2) is active", p.stderr)
        self.assertEqual(
            self.out.read_text(),
            f"r1\ta/c.csv\t4\t{sha('x,y' + chr(10))}\nr1\tb.txt\t3\t{sha('bee')}\n",
        )
        self.assertIn("manifest: 1 runs, 2 files into ", p.stdout)
        self.assertIn("skipped the active run(s) r2", p.stdout)

    def test_every_run_active_writes_nothing(self):
        busy = {"name": "vm3", "status": "RUNNING", "run": "r1"}
        body = runs_body(["r1", "r2"], [busy, VM_BUSY])
        with FakeGateway(two_runs((200, body))) as gw:
            p = self.cli(gw)
        self.assertEqual(p.returncode, 1)
        self.assertIn("every listed run is active; nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_vm_started_during_the_fetches(self):
        answers = [(200, runs_body(["r1", "r2"])), (200, runs_body(["r1", "r2"], [VM_BUSY]))]
        with FakeGateway(two_runs(answers)) as gw:
            p = self.cli(gw)
        self.assertEqual(p.returncode, 1)
        self.assertIn("a bench VM is writing a fetched run (r2); nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_a_new_run_during_the_fetches_is_left_for_later(self):
        new = {"name": "vm4", "status": "RUNNING", "run": "r3"}
        answers = [(200, runs_body(["r1", "r2"])), (200, runs_body(["r1", "r2", "r3"], [new]))]
        with FakeGateway(two_runs(answers)) as gw:
            p = self.cli(gw)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("manifest: 2 runs, 3 files into ", p.stdout)

    def test_run_list_changed_while_fetching(self):
        answers = [(200, runs_body(["r1", "r2"])), (200, runs_body(["r1"]))]
        with FakeGateway(two_runs(answers)) as gw:
            p = self.cli(gw)
        self.assertEqual(p.returncode, 1)
        self.assertIn("the gateway's run list changed while fetching; nothing written", p.stderr)
        self.assertFalse(self.out.exists())

    def test_no_runs(self):
        with FakeGateway({"/runs": (200, runs_body([]))}) as gw:
            p = self.cli(gw)
        self.assertEqual((p.returncode, p.stderr), (1, "manifest: the gateway lists no runs\n"))

    def test_run_list_not_the_gateways_json(self):
        for body in ("<html>", "{}", '{"runs": [], "active": [{"name": "x"}]}'):
            with self.subTest(body=body), FakeGateway({"/runs": (200, body)}) as gw:
                p = self.cli(gw)
                self.assertEqual(p.returncode, 1)
                self.assertIn("manifest: the run list is not the gateway's JSON", p.stderr)
                self.assertFalse(self.out.exists())

    def test_bad_lines(self):
        good = "r\tf\t3\t" + "a" * 64
        self.assertEqual(manifest.bad_lines([good]), [])
        bad = [
            "r\tf\t3",  # three fields
            "\tf\t3\t" + "a" * 64,  # empty run
            "r\t\t3\t" + "a" * 64,  # empty file
            "r\tf\tx\t" + "a" * 64,  # bytes not a number
            "r\tf\t3\t" + "a" * 63,  # short hash
            "r\tf\t3\t" + "A" * 64,  # upper case hex
            "r\tf\t3\t" + "g" * 64,  # not hex
            "r\tf\t3\t" + "a" * 64 + "\textra",
        ]
        got = manifest.bad_lines([good, *bad])
        self.assertEqual(got, [f"{i}: {line}" for i, line in enumerate(bad, 2)])

    def test_malformed_line_writes_nothing(self):
        from unittest import mock

        with (
            FakeGateway(two_runs((200, runs_body(["r1", "r2"])))) as gw,
            mock.patch.dict("os.environ", gw.gateway_env()),
            mock.patch.object(manifest, "hash_tree", lambda root: ["r1\tf\tnan\t" + "a" * 64]),
            self.assertRaises(manifest.ManifestError) as cm,
        ):
            manifest.build(self.out, self.tmp)
        self.assertEqual(
            str(cm.exception),
            "manifest: malformed manifest lines (or none); nothing written:\n"
            "1: r1\tf\tnan\t" + "a" * 64,
        )
        self.assertFalse(self.out.exists())


if __name__ == "__main__":
    unittest.main()
