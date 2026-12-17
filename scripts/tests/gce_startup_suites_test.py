#!/usr/bin/env python3
"""Fixture-parity suite replay and bash-shim tests for `scripts/bench/gce_startup.py`
and `scripts/bench/gce-startup.sh` (split from `gce_startup_test.py` so both test modules
run in parallel and stay under the 1 s script-test budget).

Run by `scripts/check-scripts.py`; alone: `python3 scripts/tests/gce_startup_suites_test.py [-v]`.
A new or changed suite records its fixture lines with
`python3 scripts/tests/gce_startup_suites_test.py record SUITE`.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent


def _load_base():
    spec = importlib.util.spec_from_file_location(
        "gce_startup_test_base", HERE / "gce_startup_test.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


_base = _load_base()
gs = _base.gs
FIXTURE = _base.FIXTURE
PINNED = _base.PINNED


class TraceFake(_base.Fake):
    """The tools as the fixture's recording had them (its `_about`): the measured command is
    not run, every call is an event."""

    def __init__(self, tmp):
        super().__init__(tmp)
        self.events = []
        self.mode = "ok"

    def tools_ok(self):
        return 0 if self.mode in ("ok", "noprof") else 1

    def tool_time(self, argv, data, env):
        name = os.path.basename(argv[3])[: -len(".time")]
        self.events.append(["cmd", name, *argv[4:]])
        Path(argv[3]).write_text("Maximum resident set size (kbytes): 1\n", encoding="utf-8")
        if self.mode == "failing":
            return 3, b"", b""
        return 0, b"1234.5 ops/s\n    caches_dropped: true,\nQ1-Q3 warm median: 1.5 s\n", b""

    def tool_fio(self, argv, data, env):
        self.events.append(argv)
        return 0, b'{"jobs": [{"sync": {"lat_ns": {"percentile": {"50.000000": 812999}}}}]}\n', b""

    def tool_gcloud(self, argv, data, env):
        self.events.append(["upload"] if argv[1:3] == ["storage", "cp"] else argv)
        return 0, b"", b""

    def tool_apt_get(self, argv, data, env):
        self.events.append(argv)
        return self.tools_ok(), b"apt-get out\n", b""

    def tool_sysctl(self, argv, data, env):
        self.events.append(argv)
        return 0, b"sysctl out\n", b""

    def tool_perf(self, argv, data, env):
        self.events.append(argv)
        return self.tools_ok(), b"perf out\n", b"perf err\n"

    def tool_du(self, argv, data, env):
        self.events.append(argv)
        return super().tool_du(argv, data, env)


class Suites(_base.Case):
    """The suites against the bash script's (the fixture)."""

    fake_class = TraceFake
    FILES_WITH_TEXT = (
        "fio-gate.txt",
        "failures.txt",
        "status",
        "q3-profile-summary.txt",
        "perf-install.txt",
    )

    @classmethod
    def setUpClass(cls):
        cls.fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))

    def cases(self, key):
        found = [c for c in self.fixture["cases"] if key in c]
        self.assertGreaterEqual(len(found), 1)
        return found

    def test_the_suite_names(self):
        self.assertEqual(gs.suite_names(), self.fixture["suites"])
        self.assertGreaterEqual(len(gs.suite_names()), 10)
        seen = {(c["suite"], bool(c["env"])) for c in self.fixture["cases"]}
        for name in [*gs.suite_names(), "list"]:
            self.assertIn((name, False), seen)
            self.assertIn((name, True), seen)

    def test_dry_runs_print_what_the_shell_script_printed(self):
        for case in self.cases("dry"):
            with self.subTest(suite=case["suite"], env=bool(case["env"])):
                vm = gs.Vm(dry=True, out="/tmp/dry", env=dict(case["env"]))
                self.stdout = ""
                self.step(gs.run_suite, vm, case["suite"])
                self.assertEqual(self.rc, 0)
                self.assertEqual(self.stdout.splitlines(), case["dry"])
                self.assertEqual(self.fake.calls, [])

    def run_like_the_recording(self, case, key):
        root = self.tmp / f"{case['suite']}-{key}-{len(case['env'])}"
        out = root / "out"
        for d in ("out", "mnt/nvme", "mnt/pd", "opt"):
            (root / d).mkdir(parents=True)
        fake = TraceFake(root)
        fake.mode = {
            "run": "ok",
            "run_failing": "failing",
            "run_noprof": "noprof",
            "run_perffail": "perffail",
        }[key]
        vm = gs.Vm(
            repo=f"{root}/repo",
            mnt=f"{root}/mnt",
            out=str(out),
            duckdb_dir=f"{root}/opt",
            drop_caches=f"{root}/drop_caches",
            timer=f"{root}/time",
            bin=f"{root}/bin",
            vbin=f"{root}/vbin",
            bucket="test-bucket",
            run="test-run",
            name="test-vm",
            zone="test-zone",
            project="test-project",
            commit="test-commit",
            suite=case["suite"],
            env=dict(case["env"]),
        )
        if fake.mode in ("ok", "perffail"):
            Path(vm.prof).parent.mkdir(parents=True)
            Path(vm.prof).write_text("#!/bin/sh\n", encoding="utf-8")
            Path(vm.prof).chmod(0o755)

        def side(vm, sfx="", version="", sha="", tag=""):
            fake.events.append(["duckdb_side", sfx, version, sha, tag])

        real_remove = gs.remove
        real_makedirs = os.makedirs
        mnt_prefix = f"{root}/mnt/"
        for sub in (
            "nvme/commit-disk",
            "nvme/eshop",
            "nvme/eshop-paced",
            "nvme/analytics",
            "pd/commit-disk",
            "pd/eshop",
        ):
            real_makedirs(root / "mnt" / sub, exist_ok=True)

        def keep_mnt_remove(*patterns):
            non_mnt = [p for p in patterns if not p.startswith(mnt_prefix)]
            if non_mnt:
                real_remove(*non_mnt)

        def fast_makedirs(name, mode=0o777, exist_ok=False):
            if exist_ok and str(name).startswith(mnt_prefix):
                return
            real_makedirs(name, mode=mode, exist_ok=exist_ok)

        self.stdout = ""
        with (
            mock.patch.object(gs, "run", fake),
            mock.patch.object(gs, "duckdb_side", side),
            mock.patch.object(gs, "remove", keep_mnt_remove),
            mock.patch.object(gs, "_upload_argv", lambda _vm: ["gcloud", "storage", "cp"]),
            mock.patch.object(gs.os, "makedirs", fast_makedirs),
            mock.patch.object(gs, "DUCKDB_CURRENT_SHA256", PINNED[1]),
        ):
            self.step(gs.run_suite, vm, case["suite"])
        if self.rc == 0:
            fake.events.append(["returned", "0"])

        def norm(text):
            return text.replace(str(root), "{root}")

        files = {}
        for path in sorted(out.rglob("*")):
            if path.is_file():
                name = str(path.relative_to(out))
                keep = (
                    name in self.FILES_WITH_TEXT
                    or name.endswith(("-rate.txt", ".err"))
                    or name.startswith("analytics-du")
                )
                files[name] = norm(path.read_text(encoding="utf-8")) if keep else None
        stdout = [
            line
            for line in norm(self.stdout).splitlines()
            if not line.startswith(("== ", "finished: "))
        ]
        return {
            "exit": self.rc,
            "events": [[norm(a) for a in e] for e in fake.events],
            "files": files,
            "stdout": stdout,
        }

    def test_runs_start_the_commands_the_shell_script_started(self):
        ran = 0
        for key in ("run", "run_failing", "run_noprof", "run_perffail"):
            for case in self.cases(key):
                with self.subTest(suite=case["suite"], env=bool(case["env"]), mode=key):
                    got, want = self.run_like_the_recording(case, key), case[key]
                    self.assertEqual(got["events"], want["events"])
                    self.assertEqual(got["exit"], want["exit"])
                    self.assertEqual(got["files"], want["files"])
                    self.assertEqual(got["stdout"], want["stdout"])
                    ran += 1
        self.assertGreaterEqual(ran, 3 * len(gs.suite_names()))

    def test_the_suites_are_data(self):
        for name, steps in gs.SUITES.items():
            self.assertIsInstance(steps, tuple, name)
            for step in steps:
                self.assertIn(type(step), gs.STEPS, name)
        names = [step.name for step in gs.SUITES["p2"] if isinstance(step, gs.Cmd)]
        self.assertEqual(len(names), len(set(names)))

    # Item 10 and review row 2 (amendment row 114): the close suite's three runs take seeds
    # 1, 2 and 3, with distinct output names; P2's equal-work runs once, with seed 1; the
    # analytics comparison against the pinned DuckDB only; the half-load run without extra
    # arguments is unchanged.
    def dry(self, suite):
        self.stdout = ""
        self.step(gs.run_suite, gs.Vm(dry=True, out="/tmp/dry", env={}), suite)
        return self.stdout.splitlines()

    def test_the_close_suite(self):
        dry = self.dry("p3-close")
        exe = "/opt/nexdb/target/release/rizzdb-experiment"
        for seed in (1, 2, 3):
            for name in ("eshop-nvme", "eshop-half-nvme", "wa-lsm-100"):
                found = [
                    line
                    for line in dry
                    if re.match(rf"{name}-s{seed}: .* --seed {seed}( |$)", line)
                ]
                self.assertEqual(len(found), 1, (name, seed))
        names = [line.split(":")[0] for line in dry]
        self.assertEqual(len(names), len(set(names)))
        work = "latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100"
        self.assertEqual(
            [line for line in dry if line.startswith("wa-eq")],
            [
                f"wa-eq-s1: {exe} {work} --seed 1",
                f"wa-eq-100-s1: {exe} {work} --commit-rate 100 --seed 1",
            ],
        )
        self.assertIn(f"wa-eq-100: {exe} {work} --commit-rate 100", self.dry("p2-wa"))
        self.assertTrue(any(line.startswith("duckdb: v1.1.3 ") for line in dry))
        self.assertTrue(any(line.startswith("crosscheck: ") for line in dry))
        self.assertFalse(any("current" in line for line in dry))
        self.assertEqual(len([line for line in dry if re.match(r"eshop.*--seconds 240", line)]), 6)
        p2 = self.dry("p2")
        self.assertFalse(any("current" in line for line in p2))
        self.assertIn(
            f"eshop-half-nvme: {exe} eshop --dir /mnt/nvme/eshop-half "
            "--rate <50 % of eshop-nvme ops/s>",
            p2,
        )


RUN_KEYS = ("run", "run_failing", "run_noprof", "run_perffail")


def record(suite):
    """Rewrites the fixture's cases of `suite` from the current program, as the tests replay
    them: its dry lines and its runs (the run modes its cases already have; a new suite gets
    `run` and `run_failing`, without and with the fixture's environment). Also the suite list."""
    if suite not in gs.SUITES:
        raise SystemExit(f"unknown suite {suite}")
    fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
    cases = [c for c in fixture["cases"] if c["suite"] == suite]
    if not cases:
        env = next(c["env"] for c in fixture["cases"] if c["env"])
        cases = [
            {"suite": suite, "env": {}, "run": None, "run_failing": None},
            {"suite": suite, "env": dict(env), "run": None, "run_failing": None},
        ]
        at = next(i for i, c in enumerate(fixture["cases"]) if c["suite"] == "list")
        fixture["cases"][at:at] = cases
    Suites.setUpClass()
    for case in cases:
        test = Suites("test_the_suite_names")
        test.setUp()
        try:
            test.stdout = ""
            test.step(gs.run_suite, gs.Vm(dry=True, out="/tmp/dry", env=dict(case["env"])), suite)
            case["dry"] = test.stdout.splitlines()
            for key in [k for k in RUN_KEYS if k in case]:
                case[key] = test.run_like_the_recording(case, key)
        finally:
            test.doCleanups()
    fixture["suites"] = gs.suite_names()
    for case in fixture["cases"]:
        if case["suite"] == "list":
            case["dry"] = gs.suite_names()
    FIXTURE.write_text(json.dumps(fixture, indent=1) + "\n", encoding="utf-8")
    print(f"recorded {len(cases)} case(s) of {suite} in {FIXTURE}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["record"] and len(sys.argv) == 3:
        record(sys.argv[2])
    else:
        unittest.main()
