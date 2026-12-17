#!/usr/bin/env python3
"""Self-test of the bench gateway's outbound side, `scripts/bench/gateway/main.py` (Phase 30b
item 11, spec "Harness and protocol", "Gateway"): one HTTP session per thread, a timeout on
every outbound request, no token in the bootstrap's command-line arguments, and the build
image pinned by digest.

`flask` and `google-auth` are replaced by small fakes (neither is needed, nothing is sent
anywhere): the fake session records each request and the thread that made it. Run by
`scripts/check-scripts.py`; alone: `python3 scripts/tests/gateway_test.py [-v]`.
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


# Stubs for running the bootstrap (test_the_bootstrap_runs_with_no_token_in_any_argv). curl
# answers the metadata server's paths and Secret Manager (only for the Bearer header read from
# a file, `-H @FILE`, whose text goes to $STUB_DIR/headers); git records its environment and
# "clones" a repository whose startup script prints a line. Every argv goes to $ARGV_LOG.
BOOTSTRAP_STUBS = {
    "curl": r"""#!/usr/bin/env bash
echo "curl $*" >> "$ARGV_LOG"
url= hdr=
while [ $# -gt 0 ]; do
  case $1 in
    -H) case $2 in @*) hdr=$(cat "${2#@}"); echo "$hdr" >> "$STUB_DIR/headers" ;; esac; shift ;;
    http*) url=$1 ;;
  esac
  shift
done
case $url in
  */instance/service-accounts/default/token) echo '{"access_token": "tok-SEKRET-1"}' ;;
  */project/project-id) echo test-project ;;
  */instance/zone) echo projects/1/zones/test-zone ;;
  */instance/name) echo test-vm ;;
  */attributes/nexdb-commit) printf 'c%.0s' $(seq 40); echo ;;
  */attributes/nexdb-repo) echo o/r ;;
  */attributes/*) echo "md-${url##*/}" ;;
  https://secretmanager.googleapis.com/*)
    [ "$hdr" = "Authorization: Bearer tok-SEKRET-1" ] || { echo "401" >&2; exit 22; }
    printf '{"payload": {"data": "%s"}}\n' "$(printf gh-SEKRET-2 | base64 -w0)" ;;
  *) echo "curl stub: unexpected $url" >&2; exit 22 ;;
esac
""",
    "git": r"""#!/usr/bin/env bash
echo "git $*" >> "$ARGV_LOG"
echo "${GIT_CONFIG_COUNT:-}|${GIT_CONFIG_KEY_0:-}|${GIT_CONFIG_VALUE_0:-}" >> "$STUB_DIR/git-env"
if [ "$1" = clone ]; then
  d=${!#}; mkdir -p "$d/.git" "$d/scripts/bench"
  echo 'echo "startup script ran"' > "$d/scripts/bench/gce-startup.sh"
fi
exit 0
""",
    "gcloud": '#!/usr/bin/env bash\necho "gcloud $*" >> "$ARGV_LOG"\n',
    "apt-get": '#!/usr/bin/env bash\necho "apt-get $*" >> "$ARGV_LOG"\n',
}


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
    sys.modules.update(
        {
            "flask": flask,
            "google": google,
            "google.auth": auth,
            "google.auth.transport": transport,
            "google.auth.transport.requests": requests_mod,
        }
    )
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
        barrier = threading.Barrier(4)

        def run():
            self.exercise()
            barrier.wait(timeout=5)

        threads = [threading.Thread(target=run) for _ in range(3)]
        for t in threads:
            t.start()
        run()
        for t in threads:
            t.join()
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
                p = subprocess.run(
                    ["shellcheck", str(path)], capture_output=True, text=True, check=False
                )
                self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_the_bootstrap_runs_with_no_token_in_any_argv(self):
        """Review of items 9-12, row 8: the bootstrap itself, run with PATH holding only stubs
        (curl, git, gcloud, apt-get) and argv-logging wrappers of the real tools it and the
        stubs need (so any other command fails the run), never has either token, nor the Basic
        header made of the GitHub one, in a command-line argument; curl gets the Bearer header
        from a file, git the Basic header from its environment, and the clone's startup script
        runs. A command named by an absolute path would bypass PATH: none is."""
        gh_basic = base64.b64encode(b"x-access-token:gh-SEKRET-2").decode()
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            stubs, clone = tmp / "stubs", tmp / "clone"
            stubs.mkdir()
            for name, body in BOOTSTRAP_STUBS.items():
                (stubs / name).write_text(body, encoding="utf-8")
                (stubs / name).chmod(0o755)
            for tool in ("jq", "base64", "bash", "awk", "cat", "seq", "mkdir"):
                real = shutil.which(tool)
                self.assertIsNotNone(real, tool)
                (stubs / tool).write_text(
                    f'#!{shutil.which("bash")}\necho "{tool} $*" >> "$ARGV_LOG"\nexec {real} "$@"\n',
                    encoding="utf-8",
                )
                (stubs / tool).chmod(0o755)
            self.assertIn("/opt/nexdb", self.gw.BOOTSTRAP)
            boot = tmp / "bootstrap.sh"
            boot.write_text(self.gw.BOOTSTRAP.replace("/opt/nexdb", str(clone)), encoding="utf-8")
            absolute = re.search(
                r"(^|[|;&(`]|\$\()[ \t]*/(usr|bin|sbin)/", self.gw.BOOTSTRAP, re.MULTILINE
            )
            self.assertIsNone(absolute, "a command by absolute path bypasses the stubs")
            env = dict(os.environ, PATH=str(stubs), STUB_DIR=str(tmp), ARGV_LOG=str(tmp / "argv"))
            p = subprocess.run(
                [shutil.which("bash"), str(boot)],
                capture_output=True,
                text=True,
                env=env,
                check=False,
                timeout=60,
            )
            out = p.stdout + p.stderr
            self.assertEqual(p.returncode, 0, out)
            self.assertIn("startup script ran", out)
            argv = (tmp / "argv").read_text(encoding="utf-8")
            self.assertIn("git clone -q https://github.com/o/r.git", argv)
            self.assertIn("jq -r .access_token", argv)
            for secret in ("SEKRET", gh_basic):
                self.assertNotIn(secret, argv)
            self.assertEqual(
                (tmp / "headers").read_text(encoding="utf-8"),
                "Authorization: Bearer tok-SEKRET-1\n",
            )
            self.assertIn(
                f"1|http.https://github.com/.extraheader|Authorization: Basic {gh_basic}",
                (tmp / "git-env").read_text(encoding="utf-8").splitlines(),
            )
            self.assertIn(f"git checkout -q {'c' * 40}", argv)

    def test_the_build_image_is_pinned_by_digest(self):
        text = (GATEWAY / "cloudbuild.yaml").read_text(encoding="utf-8")
        images = re.findall(r"^\s*-?\s*name:\s*(\S+)", text, re.MULTILINE)
        self.assertTrue(images, text)
        for image in images:
            self.assertRegex(image, r"@sha256:[0-9a-f]{64}$")


class Jobs(unittest.TestCase):
    """The Cloud Run measurement job's launch (`POST /jobs`)."""

    @classmethod
    def setUpClass(cls):
        cls.gw, cls.request = load_gateway()

    def test_the_build_builds_pushes_deploys_and_executes(self):
        gw = self.gw
        build = gw.job_build("r1", "a" * 40, "QUJD", 30)
        docker, deploy = build["steps"]
        tag = f"{gw.JOB_REPO}/{gw.JOB_NAME}:r1"
        self.assertEqual(docker["env"], ["SRC=QUJD"])
        script = docker["args"][1]
        self.assertIn('echo "$$SRC" | base64 -d | tar xzf -', script)
        self.assertIn(f"DEMO_IMAGE={gw.JOB_REPO}/rizzdb-demo-shop:{'a' * 40} -t {tag} .", script)
        self.assertIn(f"docker push {tag}", script)
        self.assertRegex(deploy["name"], r"@sha256:[0-9a-f]{64}$")
        for flag in (
            f"--image={tag}",
            "--tasks=30",
            "--parallelism=1",
            "--max-retries=0",
            "--cpu=1",
            "--memory=512Mi",
            "--set-env-vars=BENCH_RUN=r1",
            "--execute-now",
        ):
            self.assertIn(flag, deploy["args"])

    def test_the_results_follow_the_log_pages_from_the_execution_start(self):
        gw = self.gw
        pages = [
            {"nextPageToken": "t1"},
            {
                "entries": [{"jsonPayload": {"run": "r1", "n": 1}}, {"textPayload": "x"}],
                "nextPageToken": "t2",
            },
            {"entries": [{"jsonPayload": {"run": "r1", "n": 2}}]},
        ]
        bodies = []

        def call(method, url, json=None):
            bodies.append(dict(json))
            return FakeResponse(200, pages[len(bodies) - 1])

        real, gw.call = gw.call, call
        try:
            lines = gw.job_results("r1", "2026-12-06T01:00:00Z")
        finally:
            gw.call = real
        self.assertEqual([line["n"] for line in lines], [1, 2])
        self.assertEqual([b.get("pageToken") for b in bodies], [None, "t1", "t2"])
        self.assertIn('timestamp>="2026-12-06T01:00:00Z"', bodies[0]["filter"])

    def test_a_launch_is_validated_before_anything_is_sent(self):
        gw, req = self.gw, self.request
        good = {"run": "r1", "commit": "a" * 40, "src": "QUJD", "tasks": 30}
        for change in (
            {"run": "Bad Run"},
            {"commit": "abc"},
            {"tasks": 0},
            {"tasks": gw.MAX_JOB_TASKS + 1},
            {"tasks": "many"},
            {"src": ""},
            {"src": "not base64!"},
            {"src": "A" * (gw.MAX_JOB_SRC + 4)},
        ):
            FakeSession.calls.clear()
            req.body = {**good, **change}
            answer = gw.create_job()
            self.assertEqual(answer[1], 400, change)
            self.assertEqual(FakeSession.calls, [], change)

    def test_a_launch_submits_one_build_and_records_it(self):
        gw, req = self.gw, self.request
        FakeSession.calls.clear()
        req.body = {"run": "r1", "commit": "a" * 40, "src": "QUJD", "tasks": 12}
        answer, status = gw.create_job()
        self.assertEqual((status, answer["run"], answer["tasks"]), (202, "r1", 12))
        posts = [(url, kw) for _, _, method, url, kw in FakeSession.calls if method == "POST"]
        builds = [kw["json"] for url, kw in posts if url == gw.CLOUDBUILD]
        self.assertEqual(builds, [gw.job_build("r1", "a" * 40, "QUJD", 12)])
        written = [kw["params"]["name"] for url, kw in posts if "upload/storage" in url]
        self.assertEqual(len(written), 2)
        self.assertEqual(written[0], "jobs/r1/launch")
        self.assertRegex(written[1], r"^gw/jobs/\d{4}-\d\d-\d\d/r1$")


if __name__ == "__main__":
    unittest.main()
