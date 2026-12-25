#!/usr/bin/env python3
"""Unit tests for `scripts/bench/stage-bins.py` (plan, deterministic pack, and gateway upload)."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import io
import sys
import tempfile
import unittest
import urllib.error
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
            # Identical bytes and manifest across runs (`mtime=0`).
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

    def test_upload_sends_binaries_before_manifest_and_retries_5xx(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            bin_dir = tmp / "release"
            bin_dir.mkdir()
            (bin_dir / "rizzdb-experiment").write_bytes(b"exp")
            out = tmp / "out"
            sb.pack(bin_dir, out)

            calls = []
            sleeps = []

            class _Resp:
                def __init__(self, status=200, body=b"ok"):
                    self.status = status
                    self._body = body

                def read(self):
                    return self._body

                def __enter__(self):
                    return self

                def __exit__(self, *a):
                    return False

            def fake_urlopen(req, timeout=None):
                calls.append((req.get_method(), req.full_url, req.get_header("X-bench-key")))
                if len(calls) == 1:
                    raise urllib.error.HTTPError(
                        req.full_url, 503, "unavailable", {}, io.BytesIO(b"busy")
                    )
                return _Resp(200, b'{"ok":true}')

            commit = "a" * 40
            with mock.patch("urllib.request.urlopen", side_effect=fake_urlopen):
                uploaded = sb.upload(
                    out, commit, "https://gw.example", "secret-key", sleep=sleeps.append
                )
            self.assertEqual(uploaded, ["rizzdb-experiment.gz", "manifest.sha256"])
            self.assertEqual(sleeps, [2])
            self.assertEqual(len(calls), 3)
            self.assertEqual(calls[0][0], "PUT")
            self.assertTrue(calls[0][1].endswith(f"/bins/{commit}/rizzdb-experiment.gz"))
            self.assertTrue(calls[2][1].endswith(f"/bins/{commit}/manifest.sha256"))
            self.assertEqual(calls[0][2], "secret-key")


if __name__ == "__main__":
    unittest.main()
