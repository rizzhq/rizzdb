#!/usr/bin/env python3
"""Unit tests of `scripts/bench/fetch-run.py` (and `benchgw.py`) against a local HTTP server:
200, 404 then retry, 401 `unauthorized`, other 401/403, failure after the retry, the key
header, a bad run or file name, `.part` cleanup and no DEST before the listing is read. Run by
`scripts/check-scripts.py`; alone: `python3 scripts/tests/fetch_run_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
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
sys.path.insert(0, str(Path(__file__).resolve().parent))

import benchgw
from fake_gateway import FakeGateway, run_listing

_SPEC = importlib.util.spec_from_file_location("fetch_run_cli", SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
_FETCH_RUN = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(_FETCH_RUN)


class FetchRun(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def cli(self, gw, *args, **env):
        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.dict(os.environ, gw.gateway_env(**env), clear=True),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            rc = _FETCH_RUN.main(list(args))
        return types.SimpleNamespace(returncode=rc, stdout=out.getvalue(), stderr=err.getvalue())

    def parts(self):
        return list(self.tmp.rglob("*.part"))

    def test_downloads_every_file(self):
        routes = dict([run_listing("r1", ["a.csv", "sub/b.txt"])])
        routes["/runs/r1/files/a.csv"] = (200, "x,y\n1,2\n")
        routes["/runs/r1/files/sub/b.txt"] = (200, "hello")
        with FakeGateway(routes) as gw:
            dest = self.tmp / "out"
            p = self.cli(gw, "r1", str(dest))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual((dest / "a.csv").read_text(), "x,y\n1,2\n")
        self.assertEqual((dest / "sub" / "b.txt").read_text(), "hello")
        self.assertEqual(p.stdout, f"fetch-run: r1: 2 files into {dest}\n")
        self.assertEqual(self.parts(), [])

    def test_runs_option_and_key_header(self):
        with FakeGateway({"/runs": (200, '{"runs": []}')}) as gw:
            out = self.tmp / "runs.json"
            p = self.cli(gw, "--runs", str(out), RIZZDB_BENCH_KEY="s3cret")
            self.assertEqual(gw.requests, [("/runs", "s3cret")])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(json.loads(out.read_text()), {"runs": []})

    def test_no_key_header_without_key(self):
        with FakeGateway({"/runs": (200, "{}")}) as gw:
            self.cli(gw, "--runs", str(self.tmp / "o"))
            self.assertEqual(gw.requests, [("/runs", None)])

    def test_404_then_retry_succeeds(self):
        sleeps = []
        with FakeGateway({"/x": [(404, "no"), (200, "yes")]}) as gw:
            out = self.tmp / "x"
            benchgw.get(gw.url + "/x", out, sleep=sleeps.append)
            self.assertEqual(len(gw.requests), 2)
        self.assertEqual(out.read_text(), "yes")
        self.assertEqual(sleeps, [2])
        self.assertEqual(self.parts(), [])

    def test_failure_after_one_retry_leaves_nothing(self):
        sleeps = []
        with FakeGateway({"/x": (404, "storage\x01error")}) as gw:
            out = self.tmp / "x"
            with self.assertRaises(benchgw.FetchError) as cm:
                benchgw.get(gw.url + "/x", out, sleep=sleeps.append)
            self.assertEqual(len(gw.requests), 2)
        msg = str(cm.exception)
        self.assertIn("failed after one retry (HTTP 404, body: storage error)", msg)
        self.assertEqual(sleeps, [2])
        self.assertFalse(out.exists())
        self.assertEqual(self.parts(), [])

    def test_failed_download_keeps_an_earlier_file(self):
        with FakeGateway({"/x": (500, "boom")}) as gw:
            out = self.tmp / "x"
            out.write_text("old")
            with self.assertRaises(benchgw.FetchError):
                benchgw.get(gw.url + "/x", out, sleep=lambda s: None)
        self.assertEqual(out.read_text(), "old")

    def test_gateway_refused_the_key(self):
        body = json.dumps({"error": "unauthorized"})
        with FakeGateway({"/runs": (401, body)}) as gw:
            p = self.cli(gw, "--runs", str(self.tmp / "o"))
            self.assertEqual(len(gw.requests), 1)  # not retried
        self.assertEqual(p.returncode, 1)
        self.assertIn("the gateway refused the key (HTTP 401, body: ", p.stderr)
        self.assertIn("run on the 'rizzdb' environment", p.stderr)
        self.assertFalse((self.tmp / "o").exists())

    def test_other_401_and_403(self):
        for status, body in ((401, "nope"), (403, "forbidden")):
            with self.subTest(status=status), FakeGateway({"/runs": (status, body)}) as gw:
                p = self.cli(gw, "--runs", str(self.tmp / "o"))
                self.assertEqual(len(gw.requests), 1)
            self.assertEqual(p.returncode, 1)
            self.assertIn(
                f"refused after the connection was made, so not by the egress proxy "
                f"(HTTP {status}, body: {body})",
                p.stderr,
            )

    def test_proxy_refusing_connect(self):
        # A "proxy" that answers every CONNECT with 403.
        import socket
        import threading

        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(5)
        seen = []

        def serve():
            while True:
                try:
                    c, _ = srv.accept()
                except OSError:
                    return
                seen.append(c.recv(4096))
                c.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                c.close()

        threading.Thread(target=serve, daemon=True).start()
        try:
            env = {
                "HTTPS_PROXY": f"http://127.0.0.1:{srv.getsockname()[1]}",
                "RIZZDB_BENCH_GW": "https://gateway.invalid",
            }
            p = subprocess.run(
                [sys.executable, "-I", str(SCRIPT), "--runs", str(self.tmp / "o")],
                capture_output=True,
                text=True,
                timeout=60,
                env={
                    k: v
                    for k, v in os.environ.items()
                    if k.upper() not in ("HTTPS_PROXY", "NO_PROXY")
                }
                | env,
                check=False,
            )
        finally:
            srv.close()
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertEqual(len(seen), 1)  # not retried
        self.assertIn(
            "the egress proxy refused the connection (CONNECT answered HTTP 403)", p.stderr
        )

    def test_bad_run_name(self):
        with FakeGateway({}) as gw:
            for run in ("", "UPPER", "-lead", "a/b", "x" * 41, "a b"):
                with self.subTest(run=run):
                    p = self.cli(gw, run)
                    self.assertEqual(p.returncode, 2)
                    self.assertIn("usage: scripts/bench/fetch-run.py RUN [DEST]", p.stderr)
            self.assertEqual(gw.requests, [])
            p = self.cli(gw, "--runs")
            self.assertEqual(
                (p.returncode, p.stderr), (2, "usage: scripts/bench/fetch-run.py --runs OUT\n")
            )

    def test_bad_file_name_downloads_nothing(self):
        for name in ("../escape", "a b", "a\nb", "x" * 201, ""):
            with (
                self.subTest(name=name),
                FakeGateway(dict([run_listing("r1", ["ok", name])])) as gw,
            ):
                dest = self.tmp / "out"
                p = self.cli(gw, "r1", str(dest))
                self.assertEqual(p.returncode, 1)
                self.assertIn("lists an unexpected file name", p.stderr)
                self.assertEqual([r for r, _ in gw.requests], ["/runs/r1"])
                self.assertFalse(dest.exists())

    def test_empty_and_malformed_listing(self):
        cases = {
            "empty": ('{"files": []}', "run r1 lists no files"),
            "no files key": ("{}", "the listing is not the gateway's JSON"),
            "not json": ("<html>", "the listing is not the gateway's JSON"),
        }
        for label, (body, msg) in cases.items():
            with self.subTest(label), FakeGateway({"/runs/r1": (200, body)}) as gw:
                dest = self.tmp / "out"
                p = self.cli(gw, "r1", str(dest))
                self.assertEqual(p.returncode, 1)
                self.assertIn(msg, p.stderr)
                self.assertFalse(dest.exists())

    def test_part_removed_when_a_listed_file_fails(self):
        routes = dict([run_listing("r1", ["a", "b"])])
        routes["/runs/r1/files/a"] = (200, "A")
        routes["/runs/r1/files/b"] = (404, "gone")
        with FakeGateway(routes) as gw:
            dest = self.tmp / "out"
            # Patched sleep: run in-process so the retry does not take 2 s.
            with (
                self.assertRaises(benchgw.FetchError),
                mock.patch.object(benchgw.time, "sleep", lambda s: None),
            ):
                benchgw.fetch_run("r1", dest, gw=gw.url)
        self.assertEqual((dest / "a").read_text(), "A")
        self.assertFalse((dest / "b").exists())
        self.assertEqual(self.parts(), [])


if __name__ == "__main__":
    unittest.main()
