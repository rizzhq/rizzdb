#!/usr/bin/env python3
"""Self-test of the bench gateway's outbound side, `scripts/bench/gateway/main.py` (Phase 30b
item 11, spec "Harness and protocol", "Gateway"): one HTTP session per thread, a timeout on
every outbound request, no token in the bootstrap's command-line arguments, and the build
image pinned by digest.

`flask` and `google-auth` are replaced by small fakes (neither is needed, nothing is sent
anywhere): the fake session records each request and the thread that made it. Run by
`scripts/check-scripts.sh`; alone: `python3 scripts/tests/gateway_test.py [-v]`.
"""

from __future__ import annotations

import base64
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from typing import ClassVar

ROOT = Path(__file__).resolve().parents[2]
GATEWAY = ROOT / "scripts" / "bench" / "gateway"


class FakeResponse:
    def __init__(self, status, body):
        self.status_code = status
        self._body = body
        self.content = b"ok"

    def json(self):
        return self._body

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")


class FakeSession:
    """Stands in for `AuthorizedSession`: records (thread, session, method, url, kwargs)."""

    calls: ClassVar[list] = []
    created: ClassVar[list] = []
    lock = threading.Lock()

    def __init__(self, creds, **kwargs):
        self.kwargs = kwargs
        with FakeSession.lock:
            FakeSession.created.append(self)

    def _record(self, method, url, kwargs):
        with FakeSession.lock:
            FakeSession.calls.append((threading.get_ident(), id(self), method, url, kwargs))
        if "secretmanager" in url:
            data = base64.b64encode(b"the-key").decode()
            return FakeResponse(200, {"payload": {"data": data}})
        if url.endswith("/serialPort"):
            return FakeResponse(200, {"next": "1", "contents": "boot"})
        if "alt" in (kwargs.get("params") or {}):
            return FakeResponse(404, {})
        return FakeResponse(200, {"items": [], "prefixes": []})

    def request(self, method, url, **kwargs):
        return self._record(method, url, kwargs)

    def get(self, url, **kwargs):
        return self._record("GET", url, kwargs)

    def post(self, url, **kwargs):
        return self._record("POST", url, kwargs)


class FakeRequest:
    def __init__(self):
        self.path = "/runs"
        self.headers = {}
        self.args = {}
        self.body = {}

    def get_json(self, force=False, silent=False):
        return self.body


class FakeFlask:
    def __init__(self, name):
        self.name = name

    def _route(self, *args, **kwargs):
        return lambda f: f

    get = post = _route

    def before_request(self, f):
        return f


def load_gateway():
    """Imports main.py with the fakes in sys.modules; returns (module, fake request)."""
    fake_request = FakeRequest()
    flask = types.ModuleType("flask")
    flask.Flask = FakeFlask
    flask.Response = lambda data, mimetype=None: ("response", data)
    flask.jsonify = lambda **kw: kw
    flask.request = fake_request
    google = types.ModuleType("google")
    auth = types.ModuleType("google.auth")
    auth.default = lambda scopes=None: (object(), "project")
    transport = types.ModuleType("google.auth.transport")
    requests_mod = types.ModuleType("google.auth.transport.requests")
    requests_mod.AuthorizedSession = FakeSession
    google.auth = auth
    auth.transport = transport
    transport.requests = requests_mod
    sys.modules.update({
        "flask": flask,
        "google": google,
        "google.auth": auth,
        "google.auth.transport": transport,
        "google.auth.transport.requests": requests_mod,
    })
    os.environ.setdefault("BENCH_PROJECT", "test-project")
    os.environ.setdefault("BENCH_BUCKET", "test-bucket")
    spec = importlib.util.spec_from_file_location("gateway_main", GATEWAY / "main.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module, fake_request


class Gateway(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.gw, cls.request = load_gateway()

    def setUp(self):
        FakeSession.calls.clear()

    def exercise(self):
        """Every handler and helper that sends a request, as one thread would."""
        gw, req = self.gw, self.request
        req.headers = {"X-Bench-Key": "the-key"}
        req.path = "/runs"
        self.assertIsNone(gw.authorize())
        gw.list_runs()
        req.body = {"run": "t1", "commit": "a" * 40, "suite": "smoke"}
        gw.create_run()
        gw.get_run("t1")
        gw.get_file("t1", "run.log")
        req.args = {"start": "0"}
        gw.serial("t1")

    def test_no_session_is_shared_across_threads(self):
        threads = [threading.Thread(target=self.exercise) for _ in range(3)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.exercise()
        by_thread = {}
        for thread, session, *_ in FakeSession.calls:
            by_thread.setdefault(thread, set()).add(session)
        self.assertEqual(len(by_thread), 4, by_thread)
        for thread, sessions in by_thread.items():
            self.assertEqual(len(sessions), 1, f"thread {thread} used {sessions}")
        owners = [next(iter(s)) for s in by_thread.values()]
        self.assertEqual(len(set(owners)), 4, f"a session served two threads: {by_thread}")

    def test_every_outbound_request_has_a_timeout(self):
        self.exercise()
        self.assertGreaterEqual(len(FakeSession.calls), 8)
        for _, _, method, url, kwargs in FakeSession.calls:
            timeout = kwargs.get("timeout")
            self.assertIsNotNone(timeout, f"{method} {url} has no timeout")
            parts = timeout if isinstance(timeout, tuple) else (timeout,)
            self.assertTrue(all(0 < p <= 120 for p in parts), f"{method} {url}: {timeout}")
        # The token refresh a session makes on its own is bounded too.
        for s in FakeSession.created:
            self.assertTrue(0 < s.kwargs.get("refresh_timeout", 0) <= 120, s.kwargs)

    def test_the_bootstrap_passes_no_token_in_arguments(self):
        boot = self.gw.BOOTSTRAP
        self.assertNotIn("@github.com", boot)
        self.assertNotIn('-H "Authorization: Bearer', boot)
        for line in boot.splitlines():
            if "git clone" in line:
                self.assertNotIn("$GH", line)
        self.assertIn("GIT_CONFIG_VALUE_0=", boot)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bootstrap.sh"
            path.write_text(boot, encoding="utf-8")
            subprocess.run(["bash", "-n", str(path)], check=True)
            if shutil.which("shellcheck"):
                p = subprocess.run(["shellcheck", str(path)], capture_output=True, text=True,
                                   check=False)
                self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_the_build_image_is_pinned_by_digest(self):
        text = (GATEWAY / "cloudbuild.yaml.tmpl").read_text(encoding="utf-8")
        images = re.findall(r"^\s*-?\s*name:\s*(\S+)", text, re.MULTILINE)
        self.assertTrue(images, text)
        for image in images:
            self.assertRegex(image, r"@sha256:[0-9a-f]{64}$")


if __name__ == "__main__":
    unittest.main()
