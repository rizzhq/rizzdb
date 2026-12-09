#!/usr/bin/env python3
"""Self-test of the measurement VM's startup program, `scripts/bench/gce_startup.py`, and of
its shim `scripts/bench/gce-startup.sh` (Phase 30b item 12, spec "Test plan": "a dry run of
the startup script's failure paths with stubbed tools"; the review of items 9-12, rows 2-5,
8-11).

The program starts every external command through its `run` function; here a fake stands in
for it (`Fake`): it records each argv and environment and plays `gcloud`, `curl`, `git`,
`fio`, `sync`, `time`, the DuckDB CLI and `rizzdb-experiment`. Only `python3` (the result
comparison), `sha256sum` and `unzip` really run, on files in a temporary directory; any other
command fails the test, so nothing leaves the machine. Each case points the program's paths
(`Vm`) into the temporary directory, runs one step and checks the exit code, `status`,
`failures.txt` and that the VM delete was called.

`fixtures/gce_startup_suites.json` holds what the bash script this program replaced printed
and ran for every suite (its `_about` says how it was recorded): `Suites` runs the program
the same way and compares, so the port provably runs the same commands in the same order.

Run by `scripts/check-scripts.py`; alone: `python3 scripts/tests/gce_startup_test.py [-v]`.
"""

from __future__ import annotations

import ast
import base64
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from typing import ClassVar
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
PROGRAM = ROOT / "scripts" / "bench" / "gce_startup.py"
SHIM = ROOT / "scripts" / "bench" / "gce-startup.sh"
FIXTURE = Path(__file__).resolve().parent / "fixtures" / "gce_startup_suites.json"
# The oldest Python the program must run on: Debian 12's (the VM's image family).
VM_PYTHON = (3, 11)


def load_program():
    spec = importlib.util.spec_from_file_location("gce_startup", PROGRAM)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


gs = load_program()
PINNED = (gs.DUCKDB_SHA256, gs.DUCKDB_CURRENT_SHA256)


def duckdb_zip():
    """A zip holding a file named duckdb, mode 0755 (the fake plays the CLI itself)."""
    info = zipfile.ZipInfo("duckdb")
    info.external_attr = 0o755 << 16
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w") as z:
        z.writestr(info, "#!/bin/sh\nexit 99\n")
    return data.getvalue()


ZIP = duckdb_zip()
ZIP_SHA = hashlib.sha256(ZIP).hexdigest()
TIMER_LINE = b"Run Time (s): real 0.010 user 0.010 sys 0.000\n"


COMPARE_RESULTS = ROOT / "scripts" / "bench" / "compare-results.py"


def _load_compare_results():
    spec = importlib.util.spec_from_file_location("gce_startup_compare_results", COMPARE_RESULTS)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_COMPARE_RESULTS = _load_compare_results()


class Fake:
    """Stands in for `gce_startup.run`. `flags` switch the failures on (the names of the
    shell self-test's flag files)."""

    def __init__(self, tmp):
        self.tmp = Path(tmp)
        self.flags = {}
        self.calls = []  # (argv, env)
        self.log = []  # "tool arg ..." and "sleep N"
        self.headers = []
        self.urls = []
        self.git_env = []
        self.console = b""
        self.uploads = 0

    def __call__(self, argv, *, stdin=None, input=None, stdout=None, stderr=None, env=None):
        argv = [str(a) for a in argv]
        self.calls.append((argv, env))
        data = input if input is not None else (stdin.read() if stdin is not None else b"")
        rc, out, err = self.dispatch(argv, data, env)
        return self.deliver(argv, rc, out, err, stdout, stderr)

    def deliver(self, argv, rc, out, err, stdout, stderr):
        if stderr == subprocess.STDOUT:
            out, err, stderr = out + err, b"", subprocess.DEVNULL
        result = []
        for data, target in ((out, stdout), (err, stderr)):
            if target == subprocess.PIPE:
                result.append(data)
                continue
            result.append(None)
            if target is None:
                self.console += data
            elif target != subprocess.DEVNULL:
                target.write(data)
        return subprocess.CompletedProcess(argv, rc, result[0], result[1])

    def dispatch(self, argv, data, env):
        tool = os.path.basename(argv[0])
        self.log.append(" ".join([tool, *argv[1:]]))
        handler = getattr(self, "tool_" + tool.replace("-", "_").replace(".", "_"), None)
        if handler is None:
            raise AssertionError(f"the program started an unexpected command: {argv}")
        return handler(argv, data, env)

    def tool_sha256sum(self, argv, data, env):
        if argv[1:] == ["-c", "-"]:
            out_lines = []
            rc = 0
            for raw_line in data.decode().splitlines():
                if not raw_line.strip():
                    continue
                expected, path = raw_line.split("  ", 1)
                try:
                    actual = hashlib.sha256(Path(path).read_bytes()).hexdigest()
                except OSError as exc:
                    return 1, b"", f"sha256sum: {path}: {exc}\n".encode()
                if actual == expected:
                    out_lines.append(f"{path}: OK\n")
                else:
                    out_lines.append(f"{path}: FAILED\n")
                    rc = 1
            return rc, "".join(out_lines).encode(), b""
        out_lines = []
        for path in argv[1:]:
            actual = hashlib.sha256(Path(path).read_bytes()).hexdigest()
            out_lines.append(f"{actual}  {path}\n")
        return 0, "".join(out_lines).encode(), b""

    def tool_unzip(self, argv, data, env):
        args = [a for a in argv[1:] if a not in ("-o", "-q")]
        d_idx = args.index("-d")
        dest = Path(args[d_idx + 1])
        archive = args[0]
        dest.mkdir(parents=True, exist_ok=True)
        try:
            with zipfile.ZipFile(archive) as zf:
                for info in zf.infolist():
                    out_path = Path(zf.extract(info, dest))
                    mode = info.external_attr >> 16
                    if mode:
                        os.chmod(out_path, mode)
        except (OSError, zipfile.BadZipFile) as exc:
            return 9, b"", f"unzip: {exc}\n".encode()
        return 0, b"", b""

    def tool_python3(self, argv, data, env):
        if len(argv) >= 2 and Path(argv[1]).resolve() == COMPARE_RESULTS.resolve():
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = _COMPARE_RESULTS.main(argv[2:])
            return rc, out.getvalue().encode(), err.getvalue().encode()
        p = subprocess.run(argv, input=data, capture_output=True, check=False)
        return p.returncode, p.stdout, p.stderr

    def logged(self, prefix):
        return [line for line in self.log if line.startswith(prefix)]

    # gcloud: `storage cp` fails with upload-fails, or its first N times with upload-fails-n.
    def tool_gcloud(self, argv, data, env):
        if argv[1:3] == ["storage", "cp"]:
            self.uploads += 1
            if self.flags.get("upload-fails"):
                return 1, b"", b"ERROR: (gcloud.storage.cp) stubbed failure\n"
            if self.uploads <= self.flags.get("upload-fails-n", 0):
                return 1, b"", b"ERROR: (gcloud.storage.cp) stubbed failure\n"
        return 0, b"", b""

    # curl: the metadata server's answers (a token, the boot image, a name for anything
    # else), Secret Manager's (the GitHub token, only for a Bearer header read from standard
    # input, `-H @-`), else it "downloads" the zip to the -o file. Fails with curl-fails.
    def tool_curl(self, argv, data, env):
        if self.flags.get("curl-fails"):
            return 22, b"", b"curl: (22) stubbed 404\n"
        out = url = header = None
        args = iter(argv[1:])
        for a in args:
            if a == "-o":
                out = next(args)
            elif a == "-H":
                value = next(args)
                if value == "@-":
                    header = data.decode()
                    self.headers.append(header)
            elif a.startswith("http"):
                url = a
        if "/computeMetadata/v1/" in url and url.rsplit("/", 1)[-1] in self.flags.get("md-missing", ()):
            return 22, b"", b""
        if url.endswith("/instance/service-accounts/default/token"):
            return 0, b'{"access_token": "tok-SEKRET-1"}\n', b""
        if url.endswith("/instance/image"):
            return 0, b"projects/debian-cloud/global/images/debian-12-bookworm-v20261120\n", b""
        if "/computeMetadata/v1/" in url:
            return 0, self.flags.get("md", {}).get(
                url.split("/computeMetadata/v1/")[1],
                "md-" + url.rsplit("/", 1)[-1]).encode() + b"\n", b""
        if url.startswith("https://secretmanager.googleapis.com/"):
            if header != "Authorization: Bearer tok-SEKRET-1\n":
                return 22, b"", b"curl: (22) 401\n"
            secret = base64.b64encode(b"gh-SEKRET-2\n").decode()
            return 0, json.dumps({"payload": {"data": secret}}).encode() + b"\n", b""
        if url == "https://sh.rustup.rs":
            return 0, b"# rustup's installer\n", b""
        self.urls.append(url)
        Path(out).write_bytes(ZIP)
        return 0, b"", b""

    # fio: a JSON with a p50, or exit 1 (fio-fails), or no p50 (fio-no-p50).
    def tool_fio(self, argv, data, env):
        if self.flags.get("fio-fails"):
            return 1, b"", b"fio: stubbed failure\n"
        if self.flags.get("fio-no-p50"):
            return 0, b'{"jobs": [{"sync": {}}]}\n', b""
        return 0, b'{"jobs": [{"sync": {"lat_ns": {"percentile": {"50.000000": 812000}}}}]}\n', b""

    def tool_sync(self, argv, data, env):
        return 0, b"", b""

    # time -v [-o FILE] CMD...: plays CMD; with -o, writes a resource line to FILE.
    def tool_time(self, argv, data, env):
        rest = argv[1:]
        target = None
        if rest[0] == "-v":
            rest = rest[1:]
        if rest[0] == "-o":
            target, rest = rest[1], rest[2:]
        result = self.dispatch(rest, data, env)
        if target:
            Path(target).write_text("Maximum resident set size (kbytes): 1\n", encoding="utf-8")
        return result

    # git: records the GIT_CONFIG_* it got; `clone URL DIR` creates DIR/.git.
    def tool_git(self, argv, data, env):
        env = env or {}
        self.git_env.append("|".join(env.get(k, "") for k in (
            "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0")))
        if argv[1] == "clone":
            os.makedirs(os.path.join(argv[-1], ".git"))
        return 0, b"", b""

    # The DuckDB CLI: prints a timer line per query; fails on the load (duck-fails-load), on
    # a query whose text has the word in duck-fails-query, on a step of as many SELECTs as
    # duck-fails-rounds holds, or on the export (duck-fails-results); prints an error but
    # exits 0 for a step of as many SELECTs as duck-error-rounds holds (0: the load and the
    # export); prints nothing for a step of as many as duck-empty-rounds holds; writes each
    # `COPY (...) TO 'F'` from duckdb-results/<basename F>, or, for a tagged name
    # (q1.duckdb-current.csv) that is not there, from the untagged one.
    def tool_duckdb(self, argv, data, env):
        text = data.decode()
        n = sum("SELECT" in line for line in text.splitlines())
        flags = self.flags
        if "CREATE TABLE" in text:
            if flags.get("duck-fails-load"):
                return 1, b"IO Error: stubbed load failure\n", b""
            if flags.get("duck-error-rounds") == 0:
                return 0, b"IO Error: stubbed load error, exit 0\n", b""
            return 0, b"loaded\n", b""
        if re.search(r"^COPY", text, re.MULTILINE):
            if flags.get("duck-fails-results"):
                return 1, b"IO Error: stubbed export failure\n", b""
            if flags.get("duck-error-rounds") == 0:
                return 0, b"IO Error: stubbed export error, exit 0\n", b""
            for target in re.findall(r"TO '([^']+)'", text):
                source = self.tmp / "duckdb-results" / os.path.basename(target)
                if not source.exists():
                    source = source.with_name(
                        re.sub(r"\.duckdb-[^.]*\.csv$", ".duckdb.csv", source.name))
                shutil.copy(source, target)
            return 0, b"", b""
        if flags.get("duck-fails-query") and flags["duck-fails-query"] in text:
            return 1, b"Binder Error: stubbed query failure\n", b""
        if flags.get("duck-fails-rounds") == n:
            return 1, TIMER_LINE + b"Out of Memory Error: stubbed\n", b""
        if flags.get("duck-empty-rounds") == n:
            return 0, b"", b""
        out = TIMER_LINE * n
        if flags.get("duck-error-rounds") == n:
            out += b"Binder Error: stubbed, exit 0\n"
        return 0, out, b""

    # The measurement binary: `eshop-analytics` prints its report's cache line (false with
    # analytics-no-drop) and exits with analytics-exit (default 0); anything else prints its
    # arguments and exits with cmd-exit (default 0).
    def tool_rizzdb_experiment(self, argv, data, env):
        if argv[1] == "eshop-analytics":
            dropped = b"false" if self.flags.get("analytics-no-drop") else b"true"
            return self.flags.get("analytics-exit", 0), b"    caches_dropped: " + dropped + b",\n", b""
        return self.flags.get("cmd-exit", 0), f"ran: {' '.join(argv[1:])}\n".encode(), b""

    def tool_du(self, argv, data, env):
        return 0, f"4096\t{argv[-1]}\n".encode(), b""


class Case(unittest.TestCase):
    """A temporary directory with the analytics inputs and RizzDB's results, a `Vm` whose
    paths are all in it, and the fake runner in place."""

    fake_class = Fake

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.out = self.tmp / "out"
        for d in ("out/analytics-results", "mnt/nvme/analytics", "mnt/pd", "opt",
                  "duckdb-results"):
            (self.tmp / d).mkdir(parents=True)
        (self.tmp / "drop_caches").write_text("", encoding="utf-8")
        analytics = self.tmp / "mnt/nvme/analytics"
        (analytics / "duckdb-load.sql").write_text(
            "CREATE TABLE order_lines AS SELECT 1;\nCHECKPOINT;\n", encoding="utf-8")
        (analytics / "duckdb-queries.sql").write_text(
            "SELECT 1 AS q1;\nSELECT 2 AS q2;\nSELECT 3 AS q3;\n", encoding="utf-8")
        results = self.out / "analytics-results"
        (analytics / "duckdb-results.sql").write_text("".join(
            f"COPY (SELECT {q}) TO '{results}/q{q}.duckdb.csv' (HEADER, DELIMITER ',');\n"
            for q in (1, 2, 3)), encoding="utf-8")
        self.rizzdb = {q: results / f"q{q}.rizzdb.csv" for q in (1, 2, 3)}
        self.duckdb = {q: self.tmp / "duckdb-results" / f"q{q}.duckdb.csv" for q in (1, 2, 3)}
        self.rizzdb[1].write_text("sum\n42\n", encoding="utf-8")
        self.rizzdb[2].write_text("category,sum\n1,10\n2,20\n", encoding="utf-8")
        self.rizzdb[3].write_text("category,sum\n2,5\n", encoding="utf-8")
        self.duckdb[1].write_text("sum\n42\n", encoding="utf-8")
        # DuckDB's group order differs; the comparison sorts (the queries have no ORDER BY).
        self.duckdb[2].write_text("category,sum\n2,20\n1,10\n", encoding="utf-8")
        self.duckdb[3].write_text("category,sum\n2,5\n", encoding="utf-8")
        self.fake = self.fake_class(self.tmp)
        self.flags = self.fake.flags
        self.vm = gs.Vm(
            repo=f"{self.tmp}/repo", mnt=f"{self.tmp}/mnt", out=str(self.out),
            duckdb_dir=f"{self.tmp}/opt", drop_caches=f"{self.tmp}/drop_caches",
            timer=f"{self.tmp}/stubs/time", bin=f"{self.tmp}/bin", vbin=f"{self.tmp}/vbin",
            compare=str(ROOT / "scripts/bench/compare-results.py"),
            bucket="test-bucket", run="test-run", name="test-vm", zone="test-zone",
            project="test-project", commit="test-commit", suite="test-suite", env={},
            sleep=lambda seconds: self.fake.log.append(f"sleep {seconds}"))
        self.patch(gs, "run", self.fake)
        self.patch(gs, "DUCKDB_SHA256", ZIP_SHA)
        self.patch(gs, "DUCKDB_CURRENT_SHA256", ZIP_SHA)
        self.stdout = ""
        self.rc = None

    def patch(self, target, name, value):
        patcher = mock.patch.object(target, name, value)
        patcher.start()
        self.addCleanup(patcher.stop)

    def step(self, function, *args, **kwargs):
        """Runs one function of the program; sets rc (the exit code of a die, else 0) and
        stdout (what the program itself printed)."""
        printed = io.StringIO()
        self.rc = 0
        with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(printed):
            try:
                self.result = function(*args, **kwargs)
            except SystemExit as e:
                self.rc = e.code
        self.stdout += printed.getvalue()

    def text(self, name):
        return (self.out / name).read_text(encoding="utf-8")

    def lines(self, name):
        return self.text(name).splitlines()

    def expect_fatal(self, needle):
        """The step failed the run: exit 1, status `failed`, `needle` in failures.txt, the
        status uploaded and the VM deleted, last."""
        self.assertEqual(self.rc, 1, self.stdout)
        self.assertEqual(self.text("status"), "failed\n")
        self.assertIn(needle, self.text("failures.txt"))
        self.assertEqual(
            self.fake.log[-1],
            "gcloud compute instances delete test-vm --zone=test-zone --project=test-project --quiet")
        final = self.fake.log[-2]
        self.assertTrue(final.startswith("gcloud storage cp -r "), final)
        self.assertIn(f"{self.out}/status", final.split())
        self.assertTrue(final.endswith(" gs://test-bucket/runs/test-run/"), final)

    def expect_ok(self):
        """The step passed: exit 0, no status, no failures.txt, no VM delete."""
        self.assertEqual(self.rc, 0, self.stdout)
        self.assertFalse((self.out / "status").exists())
        self.assertFalse((self.out / "failures.txt").exists(), self.stdout)
        self.assertEqual(self.fake.logged("gcloud compute"), [])


class Fio(Case):
    def test_fio_ok(self):
        self.step(gs.step_fio, self.vm, gs.Fio("nvme"))
        self.assertEqual(self.rc, 0)
        self.assertFalse((self.out / "status").exists())
        self.assertIn("nvme fio fdatasync p50 ns: 812000", self.lines("fio-gate.txt"))
        self.assertEqual(gs.fio_p50_us(self.vm, "nvme"), "812")
        self.assertIn(f"--directory={self.tmp}/mnt/nvme", self.fake.logged("fio ")[0].split())

    def test_fio_fails(self):
        self.flags["fio-fails"] = True
        self.step(gs.step_fio, self.vm, gs.Fio("pd"))
        self.expect_fatal("fio-pd exit 1")

    def test_fio_no_p50(self):
        self.flags["fio-no-p50"] = True
        self.step(gs.step_fio, self.vm, gs.Fio("nvme", overwrite=True))
        self.expect_fatal("fio-nvme-overwrite: no fdatasync p50")

    def test_fio_output_is_not_json(self):
        self.patch(self.fake, "tool_fio", lambda argv, data, env: (0, b"fio: warning\n", b""))
        self.step(gs.step_fio, self.vm, gs.Fio("nvme"))
        self.expect_fatal("fio-nvme: no fdatasync p50")


class Upload(Case):
    def test_upload_fails(self):
        """Review row 9: five attempts, with 5, 10, 20 and 40 s between them, then the run
        fails."""
        self.flags["upload-fails"] = True
        self.step(gs.upload, self.vm)
        self.expect_fatal("upload: gcloud storage cp failed 5 times: ERROR: (gcloud.storage.cp)")
        self.assertEqual(len(self.fake.logged("gcloud storage cp")), 6)
        self.assertEqual(self.fake.logged("sleep"), ["sleep 5", "sleep 10", "sleep 20", "sleep 40"])
        self.assertIn("final upload failed", self.stdout)
        self.assertIn("upload attempt 5 failed: ERROR: (gcloud.storage.cp) stubbed failure",
                      self.stdout)

    def test_upload_recovers(self):
        self.flags["upload-fails-n"] = 2
        self.step(gs.upload, self.vm)
        self.expect_ok()
        self.assertEqual(len(self.fake.logged("gcloud storage cp")), 3)
        self.assertEqual(self.fake.logged("sleep"), ["sleep 5", "sleep 10"])

    def test_upload_names_the_run_directory_and_the_bucket(self):
        (self.out / "a.txt").write_text("a", encoding="utf-8")
        self.step(gs.upload, self.vm)
        self.assertEqual(self.fake.log, [
            (f"gcloud storage cp -r {self.out}/a.txt {self.out}/analytics-results "
             "gs://test-bucket/runs/test-run/")])


class DuckDb(Case):
    def side(self, *args):
        self.step(gs.duckdb_side, self.vm, *args)

    def test_download_fails(self):
        self.flags["curl-fails"] = True
        self.side()
        self.expect_fatal("duckdb-install: download, SHA-256 check")

    def test_sha_mismatch(self):
        self.patch(gs, "DUCKDB_SHA256", "0" * 64)
        self.side()
        self.expect_fatal("duckdb-install: download, SHA-256 check (expected 0000")
        self.assertFalse((self.tmp / "opt/duckdb").exists())

    def test_load_fails(self):
        self.flags["duck-fails-load"] = True
        self.side()
        self.expect_fatal("duckdb: load exit 1")

    def test_query_fails(self):
        self.flags["duck-fails-query"] = "AS q2"
        self.side()
        self.expect_fatal("duckdb: cold q2 threads=4 exit 1")

    def test_no_drop(self):
        (self.tmp / "drop_caches").unlink()
        (self.tmp / "drop_caches").mkdir()
        self.side()
        self.expect_fatal("cannot drop the page cache")

    def test_duckdb_ok(self):
        self.side()
        self.expect_ok()
        self.assertIn(f"{self.tmp}/opt/duckdb.zip: OK", self.lines("duckdb-install.txt"))
        log = self.lines("duckdb.txt")
        self.assertIn("q1: 0.0100 (5 rounds)", log)
        self.assertEqual(log[0], "== duckdb v1.1.3 (duckdb-install.txt)")
        # Item 9: each cold query in its own process after its own drop (2 thread counts x 3
        # queries), and all three results equal.
        self.assertEqual([line for line in log if re.fullmatch(r"== cold threads=[41] q[123]", line)],
                         [f"== cold threads={t} q{q}" for t in (4, 1) for q in (1, 2, 3)])
        self.assertEqual(len(self.fake.logged("sync")), 6)
        self.assertEqual((self.tmp / "drop_caches").read_text(encoding="utf-8"), "3\n")
        check = self.lines("crosscheck.txt")
        self.assertEqual(check[0], "duckdb v1.1.3: compare-results.py --min-rows 1")
        self.assertEqual(len([line for line in check if re.match(r"q[123]: equal: ", line)]), 3)
        self.assertGreater((self.out / "analytics-results/q2.duckdb.csv").stat().st_size, 0)
        # Review row 4: every DuckDB process runs with -bail (load, 6 cold, 2 warm, extra,
        # export), on the same database.
        duck = [argv for argv, _ in self.fake.calls if os.path.basename(argv[0]) == "duckdb"]
        timed = [argv for argv, _ in self.fake.calls if argv[0] == self.vm.timer]
        self.assertEqual(len(duck), 10)
        self.assertEqual(timed, [[self.vm.timer, "-v", f"{self.tmp}/opt/duckdb", "-bail",
                                  f"{self.tmp}/mnt/nvme/duck.db"]])
        for argv in duck:
            self.assertEqual(argv, timed[0][2:])
        self.assertEqual(self.fake.urls, [
            "https://github.com/duckdb/duckdb/releases/download/v1.1.3/duckdb_cli-linux-amd64.zip"])
        # The steps' scratch files are gone, and the results were uploaded.
        self.assertEqual(sorted(p.name for p in self.out.iterdir()), [
            "analytics-results", "crosscheck.txt", "duckdb-install.txt", "duckdb.txt"])
        self.assertTrue(self.fake.log[-1].startswith("gcloud storage cp -r "))

    def test_each_step_gets_its_sql(self):
        """The SQL each DuckDB process read: the load file; one query a cold step; all three
        queries three times a warm step and five times the extra one; the export."""
        seen = []
        real = self.fake.tool_duckdb
        self.patch(self.fake, "tool_duckdb",
                   lambda argv, data, env: (seen.append(data.decode()), real(argv, data, env))[1])
        self.side()
        self.expect_ok()
        queries = ["SELECT 1 AS q1;\n", "SELECT 2 AS q2;\n", "SELECT 3 AS q3;\n"]
        expected = ["CREATE TABLE order_lines AS SELECT 1;\nCHECKPOINT;\n"]
        for threads in (4, 1):
            head = f"SET threads = {threads};\n.timer on\n"
            expected += [head + q for q in queries]
            expected.append(head + "".join(queries) * 3)
        expected.append("SET threads = 1;\n.timer on\n" + "".join(queries) * 5)
        expected.append((self.tmp / "mnt/nvme/analytics/duckdb-results.sql").read_text("utf-8"))
        self.assertEqual(seen, expected)

    # Review row 4: the warm and extra warm steps fail the run; a step whose output lacks a
    # query's timer line, or that prints an error but exits 0, fails it too.
    def test_warm_fails(self):
        self.flags["duck-fails-rounds"] = 9
        self.side()
        self.expect_fatal("duckdb: warm threads=4 exit 1")

    def test_extra_fails(self):
        self.flags["duck-fails-rounds"] = 15
        self.side()
        self.expect_fatal("duckdb: extra warm exit 1")

    def test_cold_empty(self):
        self.flags["duck-empty-rounds"] = 1
        self.side()
        self.expect_fatal("duckdb: cold q1 threads=4: 0 Run Time lines, expected 1")

    def test_warm_empty(self):
        self.flags["duck-empty-rounds"] = 9
        self.side()
        self.expect_fatal("duckdb: warm threads=4: 0 Run Time lines, expected 9")

    def test_extra_empty(self):
        self.flags["duck-empty-rounds"] = 15
        self.side()
        self.expect_fatal("duckdb: extra warm: 0 Run Time lines, expected 15")

    def test_cold_error_exit_0(self):
        self.flags["duck-error-rounds"] = 1
        self.side()
        self.expect_fatal("duckdb: cold q1 threads=4 printed an error")

    def test_warm_error_exit_0(self):
        self.flags["duck-error-rounds"] = 9
        self.side()
        self.expect_fatal("duckdb: warm threads=4 printed an error")

    def test_extra_error_exit_0(self):
        self.flags["duck-error-rounds"] = 15
        self.side()
        self.expect_fatal("duckdb: extra warm printed an error")

    def test_load_error_exit_0(self):
        self.flags["duck-error-rounds"] = 0
        self.side()
        self.expect_fatal("duckdb: load printed an error")

    def test_results_differ(self):
        self.duckdb[2].write_text("category,sum\n1,10\n2,21\n", encoding="utf-8")
        self.side()
        self.expect_fatal("crosscheck: q2 differs from DuckDB's or is missing (exit 1")
        self.assertIn("only right: 2,21", self.text("crosscheck.txt"))

    def test_row_missing(self):
        self.duckdb[2].write_text("category,sum\n1,10\n", encoding="utf-8")
        self.side()
        self.expect_fatal("crosscheck: q2 differs")

    def test_both_empty(self):
        """Review row 6: two header-only results fail the cross-check (--min-rows 1)."""
        self.rizzdb[1].write_text("sum\n", encoding="utf-8")
        self.duckdb[1].write_text("sum\n", encoding="utf-8")
        self.side()
        self.expect_fatal("crosscheck: q1 differs")
        self.assertIn("too few rows: 0 and 0 (at least 1)", self.text("crosscheck.txt"))

    def test_rizzdb_missing(self):
        self.rizzdb[3].unlink()
        self.side()
        self.expect_fatal("crosscheck: q3 differs from DuckDB's or is missing (exit 2")

    def test_export_fails(self):
        self.flags["duck-fails-results"] = True
        self.side()
        self.expect_fatal("duckdb: results export exit 1")

    def test_current_ok(self):
        """Review row 2: the current DuckDB release beside the pinned one, with its own
        files, its own install directory and database, and its own cross-check."""
        self.side("", "v9.9.9", ZIP_SHA, "-current")
        self.expect_ok()
        self.assertEqual(self.fake.urls, [
            "https://github.com/duckdb/duckdb/releases/download/v9.9.9/duckdb_cli-linux-amd64.zip"])
        self.assertIn(f"{self.tmp}/opt/duckdb-current.zip: OK",
                      self.lines("duckdb-install-current.txt"))
        self.assertTrue(os.access(self.tmp / "opt/duckdb-current.d/duckdb", os.X_OK))
        self.assertFalse((self.tmp / "opt/duckdb").exists())
        self.assertEqual(self.lines("duckdb-current.txt")[0],
                         "== duckdb v9.9.9 (duckdb-install-current.txt)")
        equal = [line for line in self.lines("crosscheck-current.txt")
                 if re.fullmatch(r"q[123]: equal: .*q[123]\.duckdb-current\.csv\)", line)]
        self.assertEqual(len(equal), 3)
        self.assertFalse((self.out / "duckdb.txt").exists())
        self.assertFalse((self.out / "analytics-results/q1.duckdb.csv").exists())
        self.assertIn(f"duckdb -bail {self.tmp}/mnt/nvme/duck-current.db", self.fake.log)

    def test_current_differs(self):
        (self.tmp / "duckdb-results/q2.duckdb-current.csv").write_text(
            "category,sum\n1,10\n2,21\n", encoding="utf-8")
        self.side("", "v9.9.9", ZIP_SHA, "-current")
        self.expect_fatal("crosscheck-current: q2 differs")

    def test_current_sha(self):
        self.patch(gs, "DUCKDB_CURRENT_SHA256", "1" * 64)
        self.side("", gs.DUCKDB_CURRENT_VERSION, gs.DUCKDB_CURRENT_SHA256, "-current")
        self.expect_fatal("duckdb-install-current: download, SHA-256 check (expected 1111")

    def test_the_pinned_versions(self):
        self.assertEqual((gs.DUCKDB_VERSION, gs.DUCKDB_CURRENT_VERSION), ("v1.1.3", "v1.5.6"))
        self.assertEqual(PINNED, (
            "efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43",
            "6e89deac1ebbc36eed0291caf8b567b030c7b86ac35998f71854e22b3c5d5e2f"))


class Commands(Case):
    def test_no_hard_coded_paths(self):
        """Review row 11: the program's paths are fields of `Vm`: /mnt and /usr/bin/time are
        named once, as their defaults, so no case here can write to this machine's."""
        tree = ast.parse(PROGRAM.read_text(encoding="utf-8"))
        docstrings = {id(node.body[0].value) for node in ast.walk(tree)
                      if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef))
                      and node.body and isinstance(node.body[0], ast.Expr)}
        found = sorted(node.value for node in ast.walk(tree)
                       if isinstance(node, ast.Constant) and isinstance(node.value, str)
                       and id(node) not in docstrings
                       and re.search(r"/mnt\b|/usr/bin/time", node.value))
        self.assertEqual(found, ["/mnt", "/usr/bin/time"])
        self.assertEqual((gs.Vm().mnt, gs.Vm().timer), ("/mnt", "/usr/bin/time"))

    def test_cmd_ok(self):
        """Review row 11: run_cmd works in the Vm's directories, records the exit code and
        goes on."""
        exe = f"{self.tmp}/bin/rizzdb-experiment"
        self.step(gs.run_cmd, self.vm, "probe", [exe, "probe", "--x", 1])
        self.expect_ok()
        self.assertEqual(self.vm.last_rc, 0)
        self.assertEqual(self.text("probe.txt"), "ran: probe --x 1\n")
        time_file = self.lines("probe.time")
        self.assertEqual(time_file[0], "Maximum resident set size (kbytes): 1")
        self.assertRegex(time_file[1], r"^wall_seconds: \d+$")
        self.assertTrue((self.tmp / "mnt/nvme/analytics").is_dir())
        self.assertFalse((self.tmp / "mnt/nvme/commit-disk").exists())
        self.assertEqual(self.fake.log[0],
                         f"time -v -o {self.out}/probe.time {exe} probe --x 1")
        self.assertTrue(self.fake.log[-1].startswith("gcloud storage cp -r "))
        self.assertRegex(self.stdout, r"^== probe: \S+/rizzdb-experiment probe --x 1 "
                                      r"\(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d[+-]\d\d:\d\d\)\n$")

    def test_cmd_fails(self):
        self.flags["cmd-exit"] = 3
        self.step(gs.run_cmd, self.vm, "probe", [f"{self.tmp}/bin/rizzdb-experiment", "probe"])
        self.assertEqual(self.rc, 0)
        self.assertEqual(self.vm.last_rc, 3)
        self.assertFalse((self.out / "status").exists())
        self.assertEqual(self.text("failures.txt"), "probe exit 3\n")

    def test_cmd_frees_the_disk(self):
        nvme, pd = self.tmp / "mnt/nvme", self.tmp / "mnt/pd"
        for d in (nvme / "eshop-half", nvme / "backup-dest", nvme / "ltm", nvme / "perf",
                  pd / "eshop", nvme / "scan-costs"):
            d.mkdir()
        (nvme / "lines.csv").write_text("x", encoding="utf-8")
        self.step(gs.run_cmd, self.vm, "probe", [f"{self.tmp}/bin/rizzdb-experiment", "probe"])
        self.assertEqual(sorted(p.name for p in nvme.iterdir()),
                         ["analytics", "lines.csv", "perf", "scan-costs"])
        self.assertEqual(list(pd.iterdir()), [])

    # Review row 5: a crashed eshop-analytics is reported as such; a run without the
    # page-cache drop fails; with both, the DuckDB side runs (and with RIZZDB_DUCKDB_CURRENT,
    # twice).
    def test_analytics_crash(self):
        self.flags["analytics-exit"] = 101
        self.step(gs.run_suite, self.vm, "analytics")
        self.expect_fatal("eshop-analytics exit 101 (eshop-analytics.txt)")
        self.assertNotIn("page cache", self.text("failures.txt"))

    def test_analytics_no_drop(self):
        self.flags["analytics-no-drop"] = True
        self.step(gs.run_suite, self.vm, "analytics")
        self.expect_fatal("eshop-analytics: the page cache was not dropped before the cold queries")

    def test_analytics_ok(self):
        self.step(gs.run_suite, self.vm, "analytics")
        self.expect_ok()
        equal = [line for line in self.lines("crosscheck.txt") if re.match(r"q[123]: equal: ", line)]
        self.assertEqual(len(equal), 3)
        self.assertFalse((self.out / "crosscheck-current.txt").exists())
        self.assertEqual(self.text("analytics-du.txt"), f"4096\t{self.tmp}/mnt/nvme/analytics\n")

    def test_analytics_both(self):
        self.vm.env["RIZZDB_DUCKDB_CURRENT"] = "1"
        self.step(gs.run_suite, self.vm, "analytics")
        self.expect_ok()
        for name in ("crosscheck.txt", "crosscheck-current.txt"):
            equal = [line for line in self.lines(name) if re.match(r"q[123]: equal: ", line)]
            self.assertEqual(len(equal), 3, name)
        self.assertEqual([url.split("/")[-2] for url in self.fake.urls], ["v1.1.3", "v1.5.6"])

    def test_half_rate(self):
        for text, rate in (("1234.5 ops/s", "617"), ("x 4 ops/s y\n9 ops/s", "2"),
                           ("2 ops/s", "1"), ("1.9 ops/s", None), ("no figure", None),
                           (". ops/s", None)):
            (self.out / "eshop-nvme.txt").write_text(text, encoding="utf-8")
            self.assertEqual(gs.half_rate(self.vm, "eshop-nvme"), rate, text)
        self.assertIsNone(gs.half_rate(self.vm, "missing"))


class Setup(Case):
    def test_clone(self):
        """Review row 8: the fallback clone: neither token (nor the header made of the GitHub
        one) is ever a command-line argument; curl got the Bearer header on its standard
        input (`-H @-`), git the Basic header in its environment; the secret's trailing
        newline is dropped, as the shell's command substitution did."""
        gh_basic = base64.b64encode(b"x-access-token:gh-SEKRET-2").decode()
        self.step(gs.clone_repo, self.vm)
        self.assertEqual(self.rc, 0)
        self.assertTrue((self.tmp / "repo/.git").is_dir())
        tools = [os.path.basename(argv[0]) for argv, _ in self.fake.calls]
        self.assertEqual(tools, ["curl", "curl", "git", "git"])
        for argv, _ in self.fake.calls:
            for arg in argv:
                self.assertNotIn("SEKRET", arg)
                self.assertNotIn(gh_basic, arg)
        self.assertNotIn("SEKRET", self.stdout)
        self.assertEqual(self.fake.headers, ["Authorization: Bearer tok-SEKRET-1\n"])
        self.assertEqual(self.fake.calls[1][0], [
            "curl", "-sf", "-H", "@-",
            ("https://secretmanager.googleapis.com/v1/projects/test-project/secrets/"
             "github-nexdb-read/versions/latest:access")])
        self.assertEqual(self.fake.git_env[0],
                         f"1|http.https://github.com/.extraheader|Authorization: Basic {gh_basic}")
        self.assertEqual(self.fake.log[2:], [
            f"git clone -q https://github.com/rizzhq/rizzdb.git {self.tmp}/repo",
            f"git -C {self.tmp}/repo checkout -q test-commit"])
        # The checkout needs no token and gets none.
        self.assertEqual(self.fake.git_env[1], "||")

    def test_clone_fails_without_a_token_in_the_message(self):
        self.patch(self.fake, "tool_curl",
                   lambda argv, data, env: (0, b'{"access_token": "tok-SEKRET-1"} trailing', b""))
        with self.assertRaises(gs.SetupError) as raised:
            gs.clone_repo(self.vm)
        self.assertNotIn("SEKRET", str(raised.exception))
        self.assertIsNone(raised.exception.__cause__)

    def host_tools(self):
        lscpu = (b"Architecture: x86_64\nCPU(s): 4\nOn-line CPU(s) list: 0-3\n"
                 b"Model name: Fake CPU\nNUMA node0 CPU(s): 0-3\n")
        self.fake.tool_lscpu = lambda argv, data, env: (0, lscpu, b"")
        self.fake.tool_free = lambda argv, data, env: (0, b"head\nMem: 15\nSwap: 0\n", b"")
        self.fake.tool_lsblk = lambda argv, data, env: (0, b"NAME MODEL\nnvme0n1 x\n", b"")
        self.fake.tool_mount = lambda argv, data, env: (
            0, f"/dev/sda1 on / type ext4\n/dev/nvme0n1 on {self.tmp}/mnt/nvme type ext4\n".encode(),
            b"")

    def test_host(self):
        """Review row 10: host.txt records the boot image the VM resolved (not pinned)."""
        self.host_tools()
        self.patch(gs, "open_files_limit", lambda: "1048576")
        self.step(gs.host_info, self.vm)
        self.assertEqual(self.rc, 0)
        self.assertEqual(self.lines("host.txt"), [
            "commit: test-commit", "suite: test-suite", "machine: md-machine-type",
            "image: projects/debian-cloud/global/images/debian-12-bookworm-v20261120",
            "zone: test-zone", f"kernel: {os.uname().release}", "ulimit_n: 1048576",
            "CPU(s): 4", "Model name: Fake CPU", "head", "Mem: 15", "NAME MODEL", "nvme0n1 x",
            f"/dev/nvme0n1 on {self.tmp}/mnt/nvme type ext4"])
        self.assertIn("lsblk -o NAME,MODEL,SIZE,ROTA,MOUNTPOINT", self.fake.log)

    def test_host_without_an_image(self):
        self.host_tools()
        self.flags["md-missing"] = ("image", "machine-type")
        self.step(gs.host_info, self.vm)
        self.assertIn("image: unknown", self.lines("host.txt"))
        self.assertIn("machine: ", self.lines("host.txt"))

    def test_toolchain(self):
        self.assertRegex(gs.toolchain(ROOT / "rust-toolchain.toml"), r"^[0-9a-z.-]+$")
        path = self.tmp / "t.toml"
        path.write_text('[toolchain]\nchannel = "1.99.0"\ncomponents = ["x"]\n', encoding="utf-8")
        self.assertEqual(gs.toolchain(path), "1.99.0")


class VmRun(Case):
    """The whole run (`vm_main`): the job from metadata, the setup's commands in order, the
    suite, and the status and VM delete on every way out."""

    METADATA: ClassVar[dict] = {
        "instance/attributes/nexdb-commit": "c0ffee", "instance/attributes/nexdb-suite": "smoke",
        "instance/attributes/nexdb-run": "run-7", "instance/attributes/nexdb-bucket": "bkt",
        "project/project-id": "proj", "instance/zone": "projects/1/zones/zone-b",
        "instance/name": "vm-7",
    }
    DELETE = "gcloud compute instances delete vm-7 --zone=zone-b --project=proj --quiet"

    def setUp(self):
        super().setUp()
        self.flags["md"] = dict(self.METADATA)
        self.install_tools()
        home = self.tmp / "home"
        (home / ".cargo").mkdir(parents=True)
        (home / ".cargo/env").write_text("", encoding="utf-8")
        (self.tmp / "repo/.git").mkdir(parents=True)
        shutil.copy(ROOT / "rust-toolchain.toml", self.tmp / "repo")
        self.channel = gs.toolchain(ROOT / "rust-toolchain.toml")
        self.redirected = []
        self.patch(gs, "redirect_output", self.redirected.append)
        self.patch(gs, "raise_open_files", lambda: None)
        patcher = mock.patch.dict(os.environ, {"HOME": str(home), "PATH": os.environ["PATH"]})
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(os.chdir, os.getcwd())
        self.vm.commit = self.vm.suite = self.vm.run = self.vm.bucket = ""
        self.vm.project = self.vm.zone = self.vm.name = ""
        self.seen_env = {}

    def install_tools(self, failing=None):
        """The setup's tools: each succeeds, except the one whose command line starts with
        `failing`."""
        self.fail_tool = failing
        Setup.host_tools(self)
        host = {name: getattr(self.fake, "tool_" + name) for name in ("lscpu", "free", "lsblk", "mount")}

        def host_tool(argv, data, env):
            rc, out, err = self.tool(argv, data, env)
            return (rc, out, err) if rc or "-o" in argv[:2] else host[argv[0]](argv, data, env)

        for name in host:
            setattr(self.fake, "tool_" + name, host_tool)
        for name in ("apt_get", "mkfs_ext4", "sh", "rustup", "cargo"):
            setattr(self.fake, "tool_" + name, self.tool)

    def tool(self, argv, data, env):
        line = " ".join([os.path.basename(argv[0]), *argv[1:]])
        self.seen_env[line] = (env, data, os.getcwd(), os.environ["PATH"])
        if self.fail_tool and line.startswith(self.fail_tool):
            return 1, b"", b"stubbed failure\n"
        return 0, b"", b""

    def main(self):
        self.step(gs.vm_main, self.vm)
        if self.rc == 0:
            self.rc = self.result

    def setup_log(self):
        """The commands up to the suite's first, without the metadata requests."""
        log = [line for line in self.fake.log if "/computeMetadata/v1/" not in line]
        return log[:log.index(next(line for line in log if line.startswith("fio ")))]

    def test_ok(self):
        self.main()
        self.assertEqual(self.rc, 0, self.stdout)
        vm = self.vm
        self.assertEqual((vm.commit, vm.suite, vm.run, vm.bucket, vm.project, vm.zone, vm.name),
                         ("c0ffee", "smoke", "run-7", "bkt", "proj", "zone-b", "vm-7"))
        self.assertEqual(self.redirected, [f"{self.out}/run.log"])
        self.assertRegex(self.stdout.splitlines()[0],
                         r"^run=run-7 commit=c0ffee suite=smoke start=\d{4}-\d\d-\d\dT")
        nvme, pd = f"{self.tmp}/mnt/nvme", f"{self.tmp}/mnt/pd"
        self.assertEqual(self.setup_log(), [
            "apt-get update -qq",
            "apt-get install -y -qq build-essential git fio jq pkg-config python3 time unzip",
            "mkfs.ext4 -q -F /dev/disk/by-id/google-local-nvme-ssd-0",
            f"mount -o noatime /dev/disk/by-id/google-local-nvme-ssd-0 {nvme}",
            "mkfs.ext4 -q -F /dev/disk/by-id/google-nexdb-pd",
            f"mount -o noatime /dev/disk/by-id/google-nexdb-pd {pd}",
            "lscpu", "free -g", "lsblk -o NAME,MODEL,SIZE,ROTA,MOUNTPOINT", "mount",
            "curl -sSf https://sh.rustup.rs",
            "sh -s -- -y --profile minimal --default-toolchain none",
            f"rustup toolchain install {self.channel} --profile minimal",
            "cargo build --release -q -p rizzdb-bench",
            "cargo build --release -q -p rizzdb-bench --features verify",
            (f"gcloud storage cp -r {self.out}/analytics-results {self.out}/host.txt "
             "gs://bkt/runs/run-7/"),
        ])
        metadata = [line.split("/computeMetadata/v1/")[1] for line in self.fake.log
                    if "/computeMetadata/v1/" in line]
        self.assertEqual(metadata[:7], list(self.METADATA))
        self.assertEqual(self.fake.calls[0][0], [
            "curl", "-sf", "-H", "Metadata-Flavor: Google",
            "http://metadata.google.internal/computeMetadata/v1/instance/attributes/nexdb-commit"])
        # The installer read rustup's script; cargo ran in the repository with ~/.cargo/bin
        # first on PATH; only the second build has its own target directory.
        home = os.environ["HOME"]
        env, data, cwd, path = self.seen_env["sh -s -- -y --profile minimal --default-toolchain none"]
        self.assertEqual(data, b"# rustup's installer\n")
        env, _, cwd, path = self.seen_env["cargo build --release -q -p rizzdb-bench"]
        self.assertEqual((env, os.path.realpath(cwd)), (None, os.path.realpath(self.tmp / "repo")))
        self.assertEqual(path.split(":")[0], f"{home}/.cargo/bin")
        env = self.seen_env["cargo build --release -q -p rizzdb-bench --features verify"][0]
        self.assertEqual(env["CARGO_TARGET_DIR"], "target/verify")
        host = self.lines("host.txt")
        self.assertEqual(host[:2], ["commit: c0ffee", "suite: smoke"])
        self.assertRegex(host[-1], r"^build_seconds: \d+$")
        # The suite ran; status ok; the last upload holds the status; then the delete.
        self.assertEqual(self.text("status"), "ok\n")
        self.assertEqual(len(self.fake.logged("time -v -o ")), 2)
        self.assertIn(f"{self.out}/status", self.fake.log[-2].split())
        self.assertEqual(self.fake.log[-1], self.DELETE)
        self.assertEqual(self.fake.log.count(self.DELETE), 1)
        self.assertRegex(self.stdout.splitlines()[-1], r"^finished: \S+ status=ok$")

    def expect_failed(self, last_tool=None):
        self.assertEqual(self.rc, 1, self.stdout)
        self.assertEqual(self.text("status"), "failed\n")
        self.assertIn(f"{self.out}/status", self.fake.log[-2].split())
        self.assertEqual(self.fake.log[-1], self.DELETE)
        self.assertEqual(self.fake.log.count(self.DELETE), 1)
        if last_tool:
            self.assertTrue(self.fake.log[-3].startswith(last_tool), self.fake.log[-3])

    def test_partial(self):
        self.flags["cmd-exit"] = 3
        self.main()
        self.assertEqual(self.rc, 0)
        self.assertEqual(self.text("status"), "partial\n")
        self.assertEqual(self.text("failures.txt"),
                         "commit-disk-nvme exit 3\ncommit-disk-pd exit 3\n")
        self.assertEqual(self.fake.log[-1], self.DELETE)

    def test_the_exit_code_is_the_deletes(self):
        real = self.fake.tool_gcloud
        self.patch(self.fake, "tool_gcloud", lambda argv, data, env: (
            (7, b"", b"") if argv[1] == "compute" else real(argv, data, env)))
        self.main()
        self.assertEqual(self.rc, 7)
        self.assertEqual(self.text("status"), "ok\n")

    def test_every_setup_step_that_fails_ends_the_run(self):
        for tool in ("apt-get update", "apt-get install", "mkfs.ext4", "mount -o", "lscpu",
                     "free", "lsblk", "sh -s", "rustup", "cargo build --release -q -p rizzdb-bench",
                     "cargo build --release -q -p rizzdb-bench --features"):
            with self.subTest(tool=tool):
                self.reset()
                self.install_tools(failing=tool)
                self.main()
                self.expect_failed(tool)
                self.assertIn("setup failed: ", self.stdout)
                self.assertEqual(self.fake.logged("fio "), [])
                self.assertFalse((self.out / "failures.txt").exists())

    def reset(self):
        """An empty log and run directory for the next subtest."""
        self.fake.log.clear()
        self.fake.calls.clear()
        self.stdout = ""
        self.vm.finished = False
        for p in self.out.iterdir():
            if p.is_file():
                p.unlink()

    def test_unknown_suite(self):
        self.flags["md"]["instance/attributes/nexdb-suite"] = "nope"
        self.main()
        self.expect_failed()
        self.assertIn("setup failed: unknown suite nope", self.stdout)
        self.assertEqual(self.fake.logged("apt-get"), [])

    def test_no_suite_is_smoke(self):
        self.flags["md-missing"] = ("nexdb-suite",)
        self.main()
        self.assertEqual((self.rc, self.vm.suite, self.text("status")), (0, "smoke", "ok\n"))

    def test_the_first_upload_fails(self):
        self.flags["upload-fails"] = True
        self.main()
        self.expect_failed()
        self.assertIn("upload: gcloud storage cp failed 5 times", self.text("failures.txt"))
        self.assertEqual(self.fake.logged("fio "), [])

    def test_a_fatal_step_of_the_suite(self):
        self.flags["fio-fails"] = True
        self.main()
        self.expect_failed()
        self.assertEqual(self.text("failures.txt"), "fio-nvme exit 1 (fio-nvme.json)\n")

    def test_an_error_of_the_program_still_deletes_the_vm(self):
        for where in ("setup", "run_suite"):
            with self.subTest(where=where):
                self.reset()
                with mock.patch.object(gs, where, side_effect=RuntimeError("boom")):
                    self.main()
                self.expect_failed()
                self.assertEqual(self.text("failures.txt"), "internal error: RuntimeError: boom\n")
                (self.out / "failures.txt").unlink()

    def test_the_vm_is_deleted_without_a_run_directory(self):
        """Nothing before the delete can stop it: here the status cannot be written."""
        shutil.rmtree(self.out)
        self.out.write_text("not a directory", encoding="utf-8")
        self.main()
        self.assertEqual(self.rc, 1)
        self.assertEqual(self.fake.log[-1], self.DELETE)

    def test_clone_when_the_bootstrap_did_not(self):
        shutil.rmtree(self.tmp / "repo")
        real = self.fake.tool_git

        def git(argv, data, env):
            result = real(argv, data, env)
            if argv[1] == "clone":
                shutil.copy(ROOT / "rust-toolchain.toml", argv[-1])
            return result

        self.patch(self.fake, "tool_git", git)
        self.main()
        self.assertEqual(self.rc, 0, self.stdout)
        self.assertEqual(self.fake.logged("git "), [
            f"git clone -q https://github.com/rizzhq/rizzdb.git {self.tmp}/repo",
            f"git -C {self.tmp}/repo checkout -q c0ffee"])


class TraceFake(Fake):
    """The tools as the fixture's recording had them (its `_about`): the measured command is
    not run, every call is an event."""

    def __init__(self, tmp):
        super().__init__(tmp)
        self.events = []
        self.mode = "ok"

    def tools_ok(self):
        return 0 if self.mode in ("ok", "noprof") else 1

    def tool_time(self, argv, data, env):
        name = os.path.basename(argv[3])[:-len(".time")]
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


class Suites(Case):
    """The suites against the bash script's (the fixture)."""

    fake_class = TraceFake
    FILES_WITH_TEXT = ("fio-gate.txt", "failures.txt", "status", "q3-profile-summary.txt",
                       "perf-install.txt")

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
        fake.mode = {"run": "ok", "run_failing": "failing", "run_noprof": "noprof",
                     "run_perffail": "perffail"}[key]
        vm = gs.Vm(repo=f"{root}/repo", mnt=f"{root}/mnt", out=str(out), duckdb_dir=f"{root}/opt",
                   drop_caches=f"{root}/drop_caches", timer=f"{root}/time", bin=f"{root}/bin",
                   vbin=f"{root}/vbin", bucket="test-bucket", run="test-run", name="test-vm",
                   zone="test-zone", project="test-project", commit="test-commit",
                   suite=case["suite"], env=dict(case["env"]))
        if fake.mode in ("ok", "perffail"):
            Path(vm.prof).parent.mkdir(parents=True)
            Path(vm.prof).write_text("#!/bin/sh\n", encoding="utf-8")
            Path(vm.prof).chmod(0o755)

        def side(vm, sfx="", version="", sha="", tag=""):
            fake.events.append(["duckdb_side", sfx, version, sha, tag])

        self.stdout = ""
        with mock.patch.object(gs, "run", fake), mock.patch.object(gs, "duckdb_side", side), \
                mock.patch.object(gs, "DUCKDB_CURRENT_SHA256", PINNED[1]):
            self.step(gs.run_suite, vm, case["suite"])
        if self.rc == 0:
            fake.events.append(["returned", "0"])

        def norm(text):
            return text.replace(str(root), "{root}")

        files = {}
        for path in sorted(out.rglob("*")):
            if path.is_file():
                name = str(path.relative_to(out))
                keep = (name in self.FILES_WITH_TEXT or name.endswith(("-rate.txt", ".err"))
                        or name.startswith("analytics-du"))
                files[name] = norm(path.read_text(encoding="utf-8")) if keep else None
        stdout = [line for line in norm(self.stdout).splitlines()
                  if not line.startswith(("== ", "finished: "))]
        return {"exit": self.rc, "events": [[norm(a) for a in e] for e in fake.events],
                "files": files, "stdout": stdout}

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
                found = [line for line in dry
                         if re.match(rf"{name}-s{seed}: .* --seed {seed}( |$)", line)]
                self.assertEqual(len(found), 1, (name, seed))
        names = [line.split(":")[0] for line in dry]
        self.assertEqual(len(names), len(set(names)))
        work = "latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100"
        self.assertEqual([line for line in dry if line.startswith("wa-eq")], [
            f"wa-eq-s1: {exe} {work} --seed 1",
            f"wa-eq-100-s1: {exe} {work} --commit-rate 100 --seed 1"])
        self.assertIn(f"wa-eq-100: {exe} {work} --commit-rate 100", self.dry("p2-wa"))
        self.assertTrue(any(line.startswith("duckdb: v1.1.3 ") for line in dry))
        self.assertTrue(any(line.startswith("crosscheck: ") for line in dry))
        self.assertFalse(any("current" in line for line in dry))
        self.assertEqual(len([line for line in dry if re.match(r"eshop.*--seconds 240", line)]), 6)
        p2 = self.dry("p2")
        self.assertFalse(any("current" in line for line in p2))
        self.assertIn(f"eshop-half-nvme: {exe} eshop --dir /mnt/nvme/eshop-half "
                      "--rate <50 % of eshop-nvme ops/s>", p2)


class Program(unittest.TestCase):
    """The program and its shim as the VM starts them, and the real runner."""

    def test_the_program_parses_as_the_vms_python(self):
        ast.parse(PROGRAM.read_text(encoding="utf-8"), feature_version=VM_PYTHON)

    def test_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "out"
            with open(path, "wb", buffering=0) as f:
                p = gs.run(["sh", "-c", "cat; echo err >&2; exit 3"], input=b"in\n", stdout=f,
                           stderr=subprocess.STDOUT)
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
            vm = gs.Vm(repo=f"{tmp}/repo", mnt=f"{tmp}/mnt", out=f"{tmp}/out",
                       timer=f"{tmp}/time", bucket="b", run="r", env={})
            env = {"PATH": f"{tmp}:{os.environ['PATH']}", "LOG": f"{tmp}/log"}
            with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()):
                gs.run_cmd(vm, "probe", [tmp / "probe", "a", "b"])
                output = gs.duck_step(vm, gs.Duck("duckdb", f"{tmp}/duckdb", "the.db"), "cold q1",
                                      1, b"SELECT 1;\n", timed=True)
            self.assertEqual(vm.last_rc, 4)
            self.assertEqual((tmp / "out/probe.txt").read_text(), "out a b\nerr\n")
            self.assertRegex((tmp / "out/probe.time").read_text(),
                             r"^Maximum resident: 1\nwall_seconds: \d+\n$")
            self.assertEqual((tmp / "out/failures.txt").read_text(), "probe exit 4\n")
            self.assertIn(f"gcloud storage cp -r {tmp}/out/failures.txt {tmp}/out/probe.time "
                          f"{tmp}/out/probe.txt gs://b/runs/r/", (tmp / "log").read_text())
            expected = b"args -bail the.db\nSELECT 1;\nRun Time (s): real 0.5 user 0 sys 0\n"
            self.assertEqual(output, expected)
            self.assertEqual((tmp / "out/duckdb.txt").read_bytes(), expected)

    def test_redirect_output(self):
        """run.log gets what the program and its commands print, and so does the console."""
        code = ("import sys, subprocess; sys.path.insert(0, sys.argv[1]); import gce_startup as g\n"
                "print('before'); g.redirect_output(sys.argv[2]); g.say('said')\n"
                "g.run(['sh', '-c', 'echo out; echo err >&2'])\n"
                "print('late', file=sys.stderr)\n")
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            p = subprocess.run([sys.executable, "-c", code, str(PROGRAM.parent), str(log)],
                               capture_output=True, text=True, check=False, timeout=60)
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout, "before\nsaid\nout\nerr\nlate\n")
            self.assertEqual(log.read_text(encoding="utf-8"), "said\nout\nerr\nlate\n")

    def dry(self, argv, **env):
        env = {k: v for k, v in os.environ.items() if not k.startswith("RIZZDB_")} | env
        return subprocess.run(argv, capture_output=True, text=True, env=env, check=False,
                              timeout=60)

    def test_every_suites_dry_run_through_the_shim(self):
        """Every suite's dry run exits 0 (the dry run writes nothing): `list` and `smoke` go
        through the bash shim `scripts/bench/gce-startup.sh`, and every remaining suite is checked
        in-process against the same recorded fixture."""
        fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        p = self.dry(["bash", str(SHIM), "list"], RIZZDB_SUITE_DRY="1")
        suites = p.stdout.split()
        self.assertEqual((p.returncode, suites), (0, fixture["suites"]), p.stderr)
        self.assertGreaterEqual(len(suites), 10)
        for case in fixture["cases"]:
            if not case["env"]:
                if case["suite"] == "smoke":
                    p = self.dry(["bash", str(SHIM), case["suite"]], RIZZDB_SUITE_DRY="1")
                    self.assertEqual((p.returncode, p.stderr), (0, ""), case["suite"])
                    self.assertEqual(p.stdout.splitlines(), case["dry"], case["suite"])
                else:
                    out, err = io.StringIO(), io.StringIO()
                    env = {k: v for k, v in os.environ.items() if not k.startswith("RIZZDB_")}
                    env["RIZZDB_SUITE_DRY"] = "1"
                    with (
                        mock.patch.dict(os.environ, env, clear=True),
                        contextlib.redirect_stdout(out),
                        contextlib.redirect_stderr(err),
                    ):
                        rc = gs.main([case["suite"]])
                    self.assertEqual((rc, err.getvalue()), (0, ""), case["suite"])
                    self.assertEqual(out.getvalue().splitlines(), case["dry"], case["suite"])
        out, err = io.StringIO(), io.StringIO()
        env = {k: v for k, v in os.environ.items() if not k.startswith("RIZZDB_")}
        env["RIZZDB_SUITE_DRY"] = "1"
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
                "import sys\nprint('program ran', sys.argv[1:])\n", encoding="utf-8")
        scripts = {
            "curl": 'for a; do url=$a; done; echo "md-${url##*/}"\n',
            "gcloud": 'echo "gcloud $* <$( [ "$2" = cp ] && cat )>" >> "$LOG"\n',
            "apt-get": 'echo "apt-get $*" >> "$LOG"\n[ "$1" = update ] && exit 0\n'
                       + (f'ln -s {sys.executable} "$STUBS/python3"\n' if apt_installs
                          else "exit 100\n"),
        }
        for name, body in scripts.items():
            (stubs / name).write_text(f"#!{shutil.which('bash')}\n" + body, encoding="utf-8")
            (stubs / name).chmod(0o755)
        for tool in ("dirname", "awk", "cat", "ln"):
            (stubs / tool).symlink_to(shutil.which(tool))
        if python:
            (stubs / "python3").symlink_to(sys.executable)
        env = {"PATH": str(stubs), "LOG": str(tmp / "log"), "STUBS": str(stubs)}
        p = subprocess.run([shutil.which("bash"), str(bench / "gce-startup.sh"), "a", "b c"],
                           capture_output=True, text=True, env=env, check=False, timeout=60)
        log = (tmp / "log").read_text(encoding="utf-8") if (tmp / "log").exists() else ""
        return p, log

    def test_the_shim_starts_the_program(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=True, apt_installs=False)
            self.assertEqual((p.returncode, p.stdout, log), (0, "program ran ['a', 'b c']\n", ""),
                             p.stderr)

    def test_the_shim_installs_a_missing_python(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=False, apt_installs=True)
            self.assertEqual((p.returncode, p.stdout), (0, "program ran ['a', 'b c']\n"), p.stderr)
            self.assertEqual(log, "apt-get update -qq\napt-get install -y -qq python3\n")

    DELETED = ("gcloud storage cp - gs://md-nexdb-bucket/runs/md-nexdb-run/status <failed>\n"
               "gcloud compute instances delete md-name --quiet --zone=md-zone "
               "--project=md-project-id <>\n")

    def test_the_shim_without_python_reports_and_deletes_the_vm(self):
        with tempfile.TemporaryDirectory() as tmp:
            p, log = self.shim(tmp, python=False, apt_installs=False)
            self.assertEqual(p.returncode, 1)
            self.assertIn("python3 cannot be installed", p.stderr)
            self.assertEqual(log, "apt-get update -qq\napt-get install -y -qq python3\n"
                             + self.DELETED)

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
        self.assertEqual(PROGRAM.read_text(encoding="utf-8").splitlines()[0],
                         "#!/usr/bin/env python3")


if __name__ == "__main__":
    unittest.main()
