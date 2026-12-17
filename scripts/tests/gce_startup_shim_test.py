#!/usr/bin/env python3
"""Real-runner and bash-shim (`scripts/bench/gce-startup.sh`) tests for `scripts/bench/gce_startup.py`.

Run by `scripts/check-scripts.py`; alone: `python3 scripts/tests/gce_startup_shim_test.py [-v]`.
"""

from __future__ import annotations

import ast
import contextlib
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
PROGRAM = ROOT / "scripts" / "bench" / "gce_startup.py"
SHIM = ROOT / "scripts" / "bench" / "gce-startup.sh"
FIXTURE = Path(__file__).resolve().parent / "fixtures" / "gce_startup_suites.json"
VM_PYTHON = (3, 11)


def _load_program():
    spec = importlib.util.spec_from_file_location("gce_startup", PROGRAM)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


gs = _load_program()


class Program(unittest.TestCase):
    """The program and its shim as the VM starts them, and the real runner."""

    def test_the_program_parses_as_the_vms_python(self):
        ast.parse(PROGRAM.read_text(encoding="utf-8"), feature_version=VM_PYTHON)

    def test_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "out"
            with open(path, "wb", buffering=0) as f:
                p = gs.run(
                    ["sh", "-c", "cat; echo err >&2; exit 3"],
                    input=b"in\n",
                    stdout=f,
                    stderr=subprocess.STDOUT,
                )
            self.assertEqual((p.returncode, path.read_bytes()), (3, b"in\nerr\n"))
            self.assertEqual(gs.run(["sh", "-c", "kill -9 $$"]).returncode, 137)
            with open(path, "wb", buffering=0) as f:
                p = gs.run([f"{tmp}/missing", 1], stdout=f, stderr=subprocess.STDOUT)
            self.assertEqual(p.returncode, 127)
            self.assertIn(b"missing: No such file or directory", path.read_bytes())
            p = gs.run(["sh", "-c", "echo $X"], env={"X": "1"}, stdout=subprocess.PIPE)
            self.assertEqual(p.stdout, b"1\n")

    def test_a_measured_command_with_the_real_runner(self):
        """run_cmd and a DuckDB step through the real `run`, with scripts as the tools."""
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "out").mkdir()
            tools = {
                "time": '[ "$1" = -v ] && shift; o=; if [ "$1" = -o ]; then o=$2; shift 2; fi\n'
                '"$@"; rc=$?; [ -z "$o" ] || echo "Maximum resident: 1" > "$o"; exit $rc\n',
                "gcloud": 'echo "gcloud $*" >> "$LOG"\n',
                "probe": 'echo "out $*"; echo err >&2; exit 4\n',
                "duckdb": 'echo "args $*"; cat; echo "Run Time (s): real 0.5 user 0 sys 0"\n',
            }
            for name, body in tools.items():
                (tmp / name).write_text("#!/bin/bash\n" + body, encoding="utf-8")
                (tmp / name).chmod(0o755)
            vm = gs.Vm(
                repo=f"{tmp}/repo",
                mnt=f"{tmp}/mnt",
                out=f"{tmp}/out",
                timer=f"{tmp}/time",
                bucket="b",
                run="r",
                env={},
            )
            env = {"PATH": f"{tmp}:{os.environ['PATH']}", "LOG": f"{tmp}/log"}
            with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()):
                gs.run_cmd(vm, "probe", [tmp / "probe", "a", "b"])
                output = gs.duck_step(
                    vm,
                    gs.Duck("duckdb", f"{tmp}/duckdb", "the.db"),
                    "cold q1",
                    1,
                    b"SELECT 1;\n",
                    timed=True,
                )
            self.assertEqual(vm.last_rc, 4)
            self.assertEqual((tmp / "out/probe.txt").read_text(), "out a b\nerr\n")
            self.assertRegex(
                (tmp / "out/probe.time").read_text(), r"^Maximum resident: 1\nwall_seconds: \d+\n$"
            )
            self.assertEqual((tmp / "out/failures.txt").read_text(), "probe exit 4\n")
            self.assertIn(
                f"gcloud storage cp -r {tmp}/out/failures.txt {tmp}/out/probe.time "
                f"{tmp}/out/probe.txt gs://b/runs/r/",
                (tmp / "log").read_text(),
            )
            expected = b"args -bail the.db\nSELECT 1;\nRun Time (s): real 0.5 user 0 sys 0\n"
            self.assertEqual(output, expected)
            self.assertEqual((tmp / "out/duckdb.txt").read_bytes(), expected)

    def test_redirect_output(self):
        """run.log gets what the program and its commands print, and so does the console."""
        code = (
            "import sys, subprocess; sys.path.insert(0, sys.argv[1]); import gce_startup as g\n"
            "print('before'); g.redirect_output(sys.argv[2]); g.say('said')\n"
            "g.run(['sh', '-c', 'echo out; echo err >&2'])\n"
            "print('late', file=sys.stderr)\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            p = subprocess.run(
                [sys.executable, "-c", code, str(PROGRAM.parent), str(log)],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout, "before\nsaid\nout\nerr\nlate\n")
            self.assertEqual(log.read_text(encoding="utf-8"), "said\nout\nerr\nlate\n")

    def dry(self, argv, **env):
        env = {k: v for k, v in os.environ.items() if not k.startswith("RIZZDB_")} | env
        return subprocess.run(
            argv, capture_output=True, text=True, env=env, check=False, timeout=60
        )

    def test_every_suites_dry_run_through_the_shim(self):
        """Every suite's dry run exits 0 (the dry run writes nothing): `smoke` goes through the
        bash shim `scripts/bench/gce-startup.sh`, and `list` plus every remaining suite are
        checked in-process against the same recorded fixture."""
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        base_env = {k: v for k, v in os.environ.items() if not k.startswith("RIZZDB_")}
        base_env["RIZZDB_SUITE_DRY"] = "1"
        list_out, list_err = io.StringIO(), io.StringIO()
        with (
            mock.patch.dict(os.environ, base_env, clear=True),
            contextlib.redirect_stdout(list_out),
            contextlib.redirect_stderr(list_err),
        ):
            rc = gs.main(["list"])
        suites = list_out.getvalue().split()
        self.assertEqual((rc, suites), (0, fixture["suites"]), list_err.getvalue())
        self.assertGreaterEqual(len(suites), 10)
        for case in fixture["cases"]:
            if not case["env"]:
                if case["suite"] == "smoke":
                    p = self.dry(["bash", str(SHIM), case["suite"]], RIZZDB_SUITE_DRY="1")
                    self.assertEqual((p.returncode, p.stderr), (0, ""), case["suite"])
                    self.assertEqual(p.stdout.splitlines(), case["dry"], case["suite"])
                else:
                    out, err = io.StringIO(), io.StringIO()
                    with (
                        mock.patch.dict(os.environ, base_env, clear=True),
                        contextlib.redirect_stdout(out),
                        contextlib.redirect_stderr(err),
                    ):
                        rc = gs.main([case["suite"]])
                    self.assertEqual((rc, err.getvalue()), (0, ""), case["suite"])
                    self.assertEqual(out.getvalue().splitlines(), case["dry"], case["suite"])
        out, err = io.StringIO(), io.StringIO()
        env = base_env
        with (
            mock.patch.dict(os.environ, env, clear=True),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            self.assertEqual(gs.main([]), 0)
            self.assertEqual(
                out.getvalue().splitlines(),
                next(c["dry"] for c in fixture["cases"] if c["suite"] == "smoke"),
            )
        out2, err2 = io.StringIO(), io.StringIO()
        with (
            mock.patch.dict(os.environ, env, clear=True),
            contextlib.redirect_stdout(out2),
            contextlib.redirect_stderr(err2),
        ):
            rc = gs.main(["nope"])
        self.assertEqual((rc, out2.getvalue()), (127, ""))

    def test_refuses_to_run_outside_compute_engine(self):
        with tempfile.TemporaryDirectory() as tmp:
            dmi = Path(tmp) / "product_name"
            dmi.write_text("Standard PC (Q35 + ICH9, 2009)\n", encoding="utf-8")
            env = {k: v for k, v in os.environ.items() if k != "RIZZDB_SUITE_DRY"}
            err = io.StringIO()
            with (
                mock.patch.dict(os.environ, env, clear=True),
                mock.patch.object(gs, "DMI_PRODUCT", str(dmi)),
                mock.patch.object(gs, "vm_main", side_effect=AssertionError("vm_main ran")),
                contextlib.redirect_stderr(err),
            ):
                self.assertEqual(gs.main(["smoke"]), 2)
            self.assertIn("not a Compute Engine VM", err.getvalue())
            dmi.write_text("Google Compute Engine\n", encoding="utf-8")
            self.assertTrue(gs.on_compute_engine(str(dmi)))
            self.assertFalse(gs.on_compute_engine(str(Path(tmp) / "missing")))

    def shim(self, tmp, python, apt_installs, program=True):
        """Runs a copy of the shim with PATH holding only stubs (curl, gcloud, apt-get) and
        the tools it needs. Returns (CompletedProcess, the stubs' log)."""
        tmp = Path(tmp)
        stubs, bench = tmp / "stubs", tmp / "repo/scripts/bench"
        stubs.mkdir()
        bench.mkdir(parents=True)
        shutil.copy(SHIM, bench)
        if program:
            (bench / "gce_startup.py").write_text(
                "import sys\nprint('program ran', sys.argv[1:])\n", encoding="utf-8"
            )
        scripts = {
            "curl": 'for a; do url=$a; done; echo "md-${url##*/}"\n',
            "gcloud": 'echo "gcloud $* <$( [ "$2" = cp ] && cat )>" >> "$LOG"\n',
            "apt-get": 'echo "apt-get $*" >> "$LOG"\n[ "$1" = update ] && exit 0\n'
            + (f'ln -s {sys.executable} "$STUBS/python3"\n' if apt_installs else "exit 100\n"),
        }
        for name, body in scripts.items():
            (stubs / name).write_text(f"#!{shutil.which('bash')}\n" + body, encoding="utf-8")
            (stubs / name).chmod(0o755)
        for tool in ("dirname", "awk", "cat", "ln"):
            (stubs / tool).symlink_to(shutil.which(tool))
        if python:
            (stubs / "python3").symlink_to(sys.executable)
        env = {"PATH": str(stubs), "LOG": str(tmp / "log"), "STUBS": str(stubs)}
        p = subprocess.run(
            [shutil.which("bash"), str(bench / "gce-startup.sh"), "a", "b c"],
            capture_output=True,
            text=True,
            env=env,
            check=False,
            timeout=60,
        )
        log = (tmp / "log").read_text(encoding="utf-8") if (tmp / "log").exists() else ""
        return p, log

    def test_the_shim_starts_the_program(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=True, apt_installs=False)
            self.assertEqual(
                (p.returncode, p.stdout, log), (0, "program ran ['a', 'b c']\n", ""), p.stderr
            )

    def test_the_shim_installs_a_missing_python(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=False, apt_installs=True)
            self.assertEqual((p.returncode, p.stdout), (0, "program ran ['a', 'b c']\n"), p.stderr)
            self.assertEqual(log, "apt-get update -qq\napt-get install -y -qq python3\n")

    DELETED = (
        "gcloud storage cp - gs://md-nexdb-bucket/runs/md-nexdb-run/status <failed>\n"
        "gcloud compute instances delete md-name --quiet --zone=md-zone "
        "--project=md-project-id <>\n"
    )

    def test_the_shim_without_python_reports_and_deletes_the_vm(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=False, apt_installs=False)
            self.assertEqual(p.returncode, 1)
            self.assertIn("python3 cannot be installed", p.stderr)
            self.assertEqual(
                log, "apt-get update -qq\napt-get install -y -qq python3\n" + self.DELETED
            )

    def test_the_shim_without_the_program_reports_and_deletes_the_vm(self):
        """The shim alone, as an instance's startup-script, has no program beside it."""
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=True, apt_installs=False, program=False)
            self.assertEqual(p.returncode, 1)
            self.assertIn("gce_startup.py", p.stderr)
            self.assertEqual(log, self.DELETED)

    def test_the_shim_is_a_shim(self):
        text = SHIM.read_text(encoding="utf-8")
        code = [line for line in text.splitlines() if line.strip() and not line.startswith("#")]
        self.assertLessEqual(len(code), 20)
        self.assertEqual(code[0], "set -euo pipefail")
        self.assertEqual(code[-1], 'exec python3 "$program" "$@"')
        self.assertIn('program="$(dirname "$0")/gce_startup.py"', code)
        subprocess.run(["bash", "-n", str(SHIM)], check=True)
        self.assertTrue(os.access(PROGRAM, os.X_OK))
        self.assertEqual(
            PROGRAM.read_text(encoding="utf-8").splitlines()[0], "#!/usr/bin/env python3"
        )


if __name__ == "__main__":
    unittest.main()
