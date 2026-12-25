#!/usr/bin/env python3
"""Unit tests for `scripts/bench/gh-run.py` (direct GCE VM launch, serial streaming, cleanup)."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "bench" / "gh-run.py"
sys.path.insert(0, str(ROOT / "scripts" / "bench"))

_SPEC = importlib.util.spec_from_file_location("gh_run", SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
gh_run = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(gh_run)


def _ok(stdout: str = "", stderr: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(["gcloud"], 0, stdout, stderr)


class GhRunTest(unittest.TestCase):
    def test_launch_vm_passes_spot_max_duration_and_rizzdb_metadata(self):
        calls = []

        def fake_gcloud(args, **kw):
            calls.append(args)
            if args[:3] == ["compute", "instances", "list"]:
                return _ok("[]")
            if args[:3] == ["storage", "ls", "-r"]:
                return subprocess.CompletedProcess(["gcloud"], 1, "", "matched no objects")
            if args[:2] == ["storage", "ls"]:
                return _ok("gs://rizzdb-bench-results/bins/" + "a" * 40 + "/manifest.sha256\n")
            if args[:3] == ["compute", "instances", "create"]:
                return _ok()
            raise AssertionError(f"unexpected call: {args}")

        with mock.patch.object(gh_run.benchgcs, "run_gcloud", side_effect=fake_gcloud):
            gh_run.launch_vm(
                "smoke-1",
                "smoke",
                "a" * 40,
                prebuilt=True,
                proj="rizzdb",
                zn="us-central1-a",
                bkt="rizzdb-bench-results",
                machine="c3-standard-4-lssd",
            )
        create = next(c for c in calls if c[:3] == ["compute", "instances", "create"])
        self.assertEqual(create[3], "rizzdb-run-smoke-1")
        self.assertIn("--provisioning-model=SPOT", create)
        self.assertIn("--instance-termination-action=DELETE", create)
        self.assertIn("--max-run-duration=4h", create)
        self.assertIn("--labels=purpose=rizzdb-bench,rizzdb-run=smoke-1", create)
        self.assertIn("--service-account=rizzdb-bench-vm@rizzdb.iam.gserviceaccount.com", create)
        md_arg = next(a for a in create if a.startswith("--metadata="))
        self.assertIn("rizzdb-prebuilt=1", md_arg)
        self.assertIn("rizzdb-bucket=rizzdb-bench-results", md_arg)
        self.assertNotIn("nexdb", " ".join(create))

    def test_launch_vm_rejects_active_vm(self):
        with (
            mock.patch.object(
                gh_run.benchgcs,
                "list_active_vms",
                return_value=[{"name": "rizzdb-run-old", "status": "RUNNING", "run": "old"}],
            ),
            self.assertRaisesRegex(RuntimeError, "bench VM already active"),
        ):
            gh_run.launch_vm(
                "smoke-2",
                "smoke",
                "b" * 40,
                prebuilt=False,
                proj="rizzdb",
                zn="us-central1-a",
                bkt="rizzdb-bench-results",
                machine="c3-standard-4-lssd",
            )

    def test_cleanup_deletes_matching_active_vm_only(self):
        with (
            mock.patch.dict(os.environ, {"RUN": "smoke-9"}),
            mock.patch.object(
                gh_run.benchgcs,
                "list_active_vms",
                return_value=[
                    {"name": "rizzdb-run-smoke-9", "status": "RUNNING", "run": "smoke-9"}
                ],
            ),
            mock.patch.object(gh_run.benchgcs, "delete_vm", return_value=True) as del_vm,
        ):
            rc = gh_run.main(["--cleanup"])
        self.assertEqual(rc, 0)
        del_vm.assert_called_once_with("smoke-9", proj="rizzdb", zn="us-central1-a")

    def test_bootstrap_has_no_nexdb_or_secrets(self):
        self.assertNotIn("nexdb", gh_run.BOOTSTRAP)
        self.assertNotIn("secretmanager", gh_run.BOOTSTRAP)
        self.assertIn("exec python3 scripts/bench/gce_startup.py", gh_run.BOOTSTRAP)


if __name__ == "__main__":
    unittest.main()
