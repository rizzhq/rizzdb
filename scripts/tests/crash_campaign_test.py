#!/usr/bin/env python3
"""Unit tests of `scripts/crash-campaign.py`: argument and environment validation (exit 2),
`run_one` with stub binaries (exit status, signal status, the timeout path with terminate and
kill), and a one-seed campaign with the build stubbed out and a stub binary that passes or
fails: the summary file, its format and the exit status. Run by `scripts/check-scripts.py`;
alone: `python3 scripts/tests/crash_campaign_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import importlib.util
import io
import os
import subprocess
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "crash-campaign.py"

spec = importlib.util.spec_from_file_location("crash_campaign", SCRIPT)
cc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cc)


def stub(path: Path, body: str) -> Path:
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o755)
    return path


class Validation(unittest.TestCase):
    def cli(self, *args, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith("CRASH_CAMPAIGN_")}
        e.update(env)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = cc.main(list(args), env=e)
        return subprocess.CompletedProcess(list(args), rc, out.getvalue(), err.getvalue())

    def test_first_seed(self):
        for bad in ("x", "-1", "1.5", "1" * 19):
            with self.subTest(bad=bad):
                p = self.cli(bad, "/nonexistent/out")
                self.assertEqual(p.returncode, 2)
                self.assertEqual(
                    p.stderr,
                    f"crash-campaign: FIRST_SEED must be a non-negative integer, got '{bad}'\n",
                )

    def test_environment(self):
        for var in ("CRASH_CAMPAIGN_SEEDS", "CRASH_CAMPAIGN_TIMEOUT"):
            for bad in ("0", "abc", "-3", "1000000", "007"):
                with self.subTest(var=var, bad=bad):
                    p = self.cli("1", "/nonexistent/out", **{var: bad})
                    self.assertEqual(p.returncode, 2)
                    self.assertEqual(
                        p.stderr, f"crash-campaign: {var} must be a positive integer, got '{bad}'\n"
                    )


class RunOne(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def test_exit_statuses_and_output(self):
        ok = stub(self.tmp / "ok", 'echo "args: $*"\nexit 0\n')
        bad = stub(self.tmp / "bad", "echo oops >&2\nexit 3\n")
        out = self.tmp / "o.txt"
        self.assertEqual(cc.run_one([str(ok), "a", "b"], out, 30), (0, False))
        self.assertEqual(out.read_text(), "args: a b\n")
        self.assertEqual(cc.run_one([str(bad)], out, 30), (3, False))
        self.assertEqual(out.read_text(), "oops\n")
        self.assertEqual(cc.run_one([str(self.tmp / "missing")], out, 30)[0], 127)

    def test_signal_status_is_shell_style(self):
        s = stub(self.tmp / "s", "kill -9 $$\n")
        self.assertEqual(cc.run_one([str(s)], self.tmp / "o", 30), (137, False))

    def test_timeout_terminates(self):
        slow = stub(self.tmp / "slow", "exec sleep 60\n")
        t = time.monotonic()
        status, timed_out = cc.run_one([str(slow)], self.tmp / "o", 0.05, kill_grace=5)
        self.assertTrue(timed_out)
        self.assertEqual(status, 143)  # SIGTERM
        self.assertLess(time.monotonic() - t, 5)

    def test_timeout_kills_what_ignores_terminate(self):
        stubborn = stub(self.tmp / "stubborn", "trap '' TERM\nwhile :; do sleep 0.02; done\n")
        t = time.monotonic()
        status, timed_out = cc.run_one([str(stubborn)], self.tmp / "o", 0.05, kill_grace=0.1)
        self.assertTrue(timed_out)
        self.assertEqual(status, 137)  # SIGKILL
        self.assertLess(time.monotonic() - t, 10)


class Campaign(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.target = self.tmp / "target"
        (self.target / "release-checked").mkdir(parents=True)
        self.out = self.tmp / "out"

    def tearDown(self):
        self._tmp.cleanup()

    def campaign(self, body, timeout="30", build=(0, "cargo build stub")):
        stub(self.target / "release-checked" / "rizzdb-experiment", body)
        env = {
            "CRASH_CAMPAIGN_SEEDS": "1",
            "CRASH_CAMPAIGN_TIMEOUT": timeout,
            "CARGO_TARGET_DIR": str(self.target),
        }
        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(cc, "build", lambda target: build),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            status = cc.main(["7", str(self.out)], env)
        return status, out.getvalue(), err.getvalue()

    def test_all_pass(self):
        (self.out).mkdir()
        (self.out / "run-old.txt").write_text("stale")
        status, out, _ = self.campaign("echo ran\n")
        self.assertEqual(status, 0)
        summary = (self.out / "summary.txt").read_text().splitlines()
        self.assertTrue(
            summary[0].startswith(
                "crash campaign: seeds 7-7 x storage {reference lsm column} x async {0 50} %, "
                "--rows 300 --iterations 2, backups on, per-run limit 30 s"
            )
        )
        self.assertTrue(
            summary[1].startswith("binary: rizzdb-experiment, profile release-checked, commit ")
        )
        self.assertEqual(summary[2], "status: complete")
        self.assertTrue(summary[3].startswith("runs: 6, passed: 6, failed: 0, elapsed: "))
        self.assertEqual(len(summary), 4)
        self.assertEqual(out.splitlines()[1], "crash-campaign: seed 7 done (6 passed, 0 failed)")
        self.assertFalse((self.out / "run-old.txt").exists())
        self.assertEqual(len(list(self.out.glob("run-*.txt"))), 6)
        self.assertEqual((self.out / "run-lsm-async50-seed7.txt").read_text(), "ran\n")

    def test_failures_are_listed(self):
        body = 'case "$*" in *"--storage lsm"*"--async-percent 50"*) exit 4;; esac\nexit 0\n'
        status, _, err = self.campaign(body)
        self.assertEqual(status, 1)
        self.assertIn("crash-campaign: FAILED seed 7, lsm, async 50 % (exit 4)", err)
        summary = (self.out / "summary.txt").read_text().splitlines()
        self.assertTrue(summary[3].startswith("runs: 6, passed: 5, failed: 1, "))
        self.assertEqual(
            summary[4],
            "FAILED seed 7: rizzdb-experiment crash --storage lsm --seed 7 --async-percent 50 "
            "--rows 300 --iterations 2 (exit 4; output run-lsm-async50-seed7.txt)",
        )

    def test_timed_out_run(self):
        def fake_run_one(argv, out_path, timeout):
            out_path.write_text("stub\n")
            if (
                "--storage" in argv
                and argv[argv.index("--storage") + 1] == "column"
                and "--async-percent" in argv
                and argv[argv.index("--async-percent") + 1] == "0"
            ):
                return (143, True)
            return (0, False)

        with mock.patch.object(cc, "run_one", fake_run_one):
            status, _, err = self.campaign("exit 0\n", timeout="1")
        self.assertEqual(status, 1)
        self.assertIn("(timed out after 1 s)", err)
        self.assertIn(
            "(timed out after 1 s; output run-column-async0-seed7.txt)",
            (self.out / "summary.txt").read_text(),
        )

    def test_build_failure_writes_summary(self):
        status, _, err = self.campaign("exit 0\n", build=(101, "cargo build stub"))
        self.assertEqual(status, 2)
        self.assertIn("crash-campaign: build failed", err)
        summary = (self.out / "summary.txt").read_text().splitlines()
        self.assertEqual(summary[2], "status: build failed, no run started")
        self.assertEqual(summary[4], "BUILD FAILED: cargo build stub (exit 101)")
        self.assertEqual(list(self.out.glob("run-*.txt")), [])

    def test_build_only_and_no_build_split(self):
        stub(self.target / "release-checked" / "rizzdb-experiment", "echo ran\n")
        env = {
            "CRASH_CAMPAIGN_SEEDS": "1",
            "CRASH_CAMPAIGN_TIMEOUT": "30",
            "CARGO_TARGET_DIR": str(self.target),
        }
        out, err = io.StringIO(), io.StringIO()
        build_calls = []
        with (
            mock.patch.object(cc, "build", lambda target: (build_calls.append(target) or 0, "ok")),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            rc = cc.main(["--build-only", "7", str(self.out)], env)
        self.assertEqual(rc, 0)
        self.assertEqual(len(build_calls), 1)
        self.assertEqual(list(self.out.glob("run-*.txt")), [])

        out2, err2 = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(
                cc,
                "build",
                lambda target: (_ for _ in ()).throw(AssertionError("should not build")),
            ),
            redirect_stdout(out2),
            redirect_stderr(err2),
        ):
            rc2 = cc.main(["--no-build", "--jobs", "3", "7", str(self.out)], env)
        self.assertEqual(rc2, 0, err2.getvalue())
        self.assertEqual(len(list(self.out.glob("run-*.txt"))), 6)

        # Mutually exclusive flags fail with exit 2.
        out3, err3 = io.StringIO(), io.StringIO()
        with redirect_stdout(out3), redirect_stderr(err3):
            rc3 = cc.main(["--build-only", "--no-build", "7", str(self.out)], env)
        self.assertEqual(rc3, 2)
        self.assertIn("mutually exclusive", err3.getvalue())

    def test_detect_fast_linker_env(self):
        added, name = cc.detect_fast_linker_env(
            {},
            sys_platform="linux",
            machine="x86_64",
            which=lambda x: "/usr/bin/mold" if x == "mold" else None,
        )
        self.assertEqual(name, "mold")
        self.assertEqual(
            added,
            {cc.LINUX_X86_RUSTFLAGS_VAR: "-C link-arg=-fuse-ld=mold"},
        )
        # Respect caller RUSTFLAGS / target rustflags.
        self.assertEqual(
            cc.detect_fast_linker_env(
                {"RUSTFLAGS": "-C target-cpu=native"},
                sys_platform="linux",
                machine="x86_64",
                which=lambda x: "/usr/bin/mold",
            ),
            ({}, None),
        )


if __name__ == "__main__":
    unittest.main()
