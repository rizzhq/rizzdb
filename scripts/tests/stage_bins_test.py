#!/usr/bin/env python3
"""Unit tests for `scripts/bench/stage-bins.py` (plan, deterministic pack, and GCS upload)."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "stage-bins.py"


def _load():
    spec = importlib.util.spec_from_file_location("stage_bins", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


sb = _load()


class StageBinsTest(unittest.TestCase):
    def test_suite_plan(self):
        smoke = sb.suite_plan("smoke")
        self.assertEqual(smoke["bins"], ["rizzdb-experiment", "rizzdb-memory", "rizzdb-sqlbench"])
        self.assertFalse(smoke["verify"])

        baseline = sb.suite_plan("baseline")
        self.assertTrue(baseline["verify"])

        ms46 = sb.suite_plan("ms46-baseline")
        self.assertIn("rizzdb-server", ms46["bins"])
        self.assertIn("rizzdb-demo-shop", ms46["bins"])
        self.assertFalse(ms46["verify"])

        with self.assertRaises(ValueError):
            sb.suite_plan("no-such-suite")

    def test_pack_is_deterministic_and_verifies_checksums(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            bin_dir = tmp / "release"
            bin_dir.mkdir()
            (bin_dir / "rizzdb-experiment").write_bytes(b"ELF-exp-data")
            (bin_dir / "rizzdb-sqlbench").write_bytes(b"ELF-sql-data")
            verify_bin = tmp / "verify-exp"
            verify_bin.write_bytes(b"ELF-verify-data")

            out1, out2 = tmp / "out1", tmp / "out2"
            names1 = sb.pack(bin_dir, out1, verify_bin)
            names2 = sb.pack(bin_dir, out2, verify_bin)
            self.assertEqual(
                names1,
                ["rizzdb-experiment.gz", "rizzdb-sqlbench.gz", "verify-rizzdb-experiment.gz"],
            )
            self.assertEqual(names1, names2)
            self.assertEqual(
                (out1 / "manifest.sha256").read_text(encoding="utf-8"),
                (out2 / "manifest.sha256").read_text(encoding="utf-8"),
            )
            for line in (out1 / "manifest.sha256").read_text(encoding="utf-8").splitlines():
                digest, name = line.split("  ", 1)
                raw = (out1 / name).read_bytes()
                self.assertEqual(hashlib.sha256(raw).hexdigest(), digest)
            self.assertEqual(
                gzip.decompress((out1 / "rizzdb-experiment.gz").read_bytes()), b"ELF-exp-data"
            )
            self.assertEqual(
                gzip.decompress((out1 / "verify-rizzdb-experiment.gz").read_bytes()),
                b"ELF-verify-data",
            )

    def test_upload_sends_binaries_before_manifest_and_retries(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            bin_dir = tmp / "release"
            bin_dir.mkdir()
            (bin_dir / "rizzdb-experiment").write_bytes(b"exp")
            out = tmp / "out"
            sb.pack(bin_dir, out)

            calls = []
            sleeps = []

            def fake_run_gcloud(args, *, proj=None, timeout=120, with_billing=True):
                calls.append(args)
                if len(calls) == 1:
                    return subprocess.CompletedProcess(args, 1, "", "transient 503")
                return subprocess.CompletedProcess(args, 0, "", "")

            commit = "a" * 40
            with mock.patch.object(sb.benchgcs, "run_gcloud", side_effect=fake_run_gcloud):
                uploaded = sb.upload(out, commit, bkt="my-bucket", sleep=sleeps.append)
            self.assertEqual(uploaded, ["rizzdb-experiment.gz", "manifest.sha256"])
            self.assertEqual(sleeps, [2])
            self.assertEqual(len(calls), 3)
            self.assertEqual(calls[0][:2], ["storage", "cp"])
            self.assertEqual(calls[0][3], f"gs://my-bucket/bins/{commit}/rizzdb-experiment.gz")
            self.assertEqual(calls[2][3], f"gs://my-bucket/bins/{commit}/manifest.sha256")


if __name__ == "__main__":
    unittest.main()
