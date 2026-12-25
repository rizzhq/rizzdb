#!/usr/bin/env python3
"""Unit tests of `scripts/bench/fetch-run.py` and `scripts/bench/benchgcs.py` (direct GCS/GCE)."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "fetch-run.py"
sys.path.insert(0, str(ROOT / "scripts" / "bench"))

import benchgcs

_SPEC = importlib.util.spec_from_file_location("fetch_run_cli", SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
_FETCH_RUN = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(_FETCH_RUN)


def _ok(stdout: str = "", stderr: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(["gcloud"], 0, stdout, stderr)


def _err(stderr: str = "boom", rc: int = 1) -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(["gcloud"], rc, "", stderr)


class FetchRun(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def cli(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = _FETCH_RUN.main(list(args))
        return types.SimpleNamespace(returncode=rc, stdout=out.getvalue(), stderr=err.getvalue())

    def test_downloads_every_file(self):
        def fake(args, **kw):
            if args[:3] == ["storage", "ls", "-r"]:
                return _ok(
                    "gs://rizzdb-bench-results/runs/r1/:\n"
                    "gs://rizzdb-bench-results/runs/r1/a.csv\n"
                    "gs://rizzdb-bench-results/runs/r1/sub/b.txt\n"
                )
            if args[:3] == ["storage", "rsync", "-r"]:
                dest = Path(args[4])
                (dest / "a.csv").write_text("x,y\n1,2\n", encoding="utf-8")
                (dest / "sub").mkdir(parents=True, exist_ok=True)
                (dest / "sub" / "b.txt").write_text("hello", encoding="utf-8")
                return _ok()
            raise AssertionError(f"unexpected gcloud call: {args}")

        dest = self.tmp / "out"
        with mock.patch.object(benchgcs, "run_gcloud", side_effect=fake):
            p = self.cli("r1", str(dest))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual((dest / "a.csv").read_text(), "x,y\n1,2\n")
        self.assertEqual((dest / "sub" / "b.txt").read_text(), "hello")
        self.assertEqual(p.stdout, f"fetch-run: r1: 2 files into {dest}\n")

    def test_runs_option(self):
        def fake(args, **kw):
            if args[:3] == ["compute", "instances", "list"]:
                return _ok(
                    json.dumps(
                        [
                            {
                                "name": "rizzdb-run-r1",
                                "status": "RUNNING",
                                "labels": {"rizzdb-run": "r1"},
                            }
                        ]
                    )
                )
            if args[:2] == ["storage", "ls"]:
                return _ok(
                    "gs://rizzdb-bench-results/runs/r1/\ngs://rizzdb-bench-results/runs/r2/\n"
                )
            raise AssertionError(f"unexpected gcloud call: {args}")

        out = self.tmp / "runs.json"
        with mock.patch.object(benchgcs, "run_gcloud", side_effect=fake):
            p = self.cli("--runs", str(out))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(
            json.loads(out.read_text()),
            {
                "active": [{"name": "rizzdb-run-r1", "status": "RUNNING", "run": "r1"}],
                "runs": ["r1", "r2"],
            },
        )

    def test_bad_run_name(self):
        for run in ("", "UPPER", "-lead", "a/b", "x" * 41, "a b"):
            with self.subTest(run=run):
                p = self.cli(run)
                self.assertEqual(p.returncode, 2)
                self.assertIn("usage: scripts/bench/fetch-run.py RUN [DEST]", p.stderr)
        p = self.cli("--runs")
        self.assertEqual(
            (p.returncode, p.stderr), (2, "usage: scripts/bench/fetch-run.py --runs OUT\n")
        )

    def test_bad_file_name_downloads_nothing(self):
        for name in ("../escape", "a b", "x" * 201):
            with (
                self.subTest(name=name),
                mock.patch.object(
                    benchgcs,
                    "run_gcloud",
                    return_value=_ok(f"gs://rizzdb-bench-results/runs/r1/{name}\n"),
                ),
            ):
                dest = self.tmp / "out"
                p = self.cli("r1", str(dest))
                self.assertEqual(p.returncode, 1)
                self.assertIn("lists an unexpected file name", p.stderr)
                self.assertFalse(dest.exists())

    def test_empty_listing_fails_without_creating_dest(self):
        dest = self.tmp / "out"
        with mock.patch.object(
            benchgcs, "run_gcloud", return_value=_err("One or more URLs matched no objects.")
        ):
            p = self.cli("r1", str(dest))
        self.assertEqual(p.returncode, 1)
        self.assertIn("run r1 lists no files", p.stderr)
        self.assertFalse(dest.exists())


if __name__ == "__main__":
    unittest.main()
