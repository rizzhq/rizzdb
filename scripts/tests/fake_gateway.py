"""A local stand-in for the bench gateway, for the unit tests of `fetch-run.py`, `manifest.py`
and `verify-raw.py` (importable helper, not a test).

`FakeGateway(routes)` serves `routes` on 127.0.0.1: `{path: (status, body)}`, or
`{path: [(status, body), ...]}` for answers given in turn (the last repeats). `requests` lists
`(path, X-Bench-Key header)` of every request. `gateway_env()` is the environment a script
needs to talk to it (no proxy for the loopback address).
"""

from __future__ import annotations

import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class FakeGateway:
    def __init__(self, routes):
        self.routes = {k: (list(v) if isinstance(v, list) else [v]) for k, v in routes.items()}
        self.requests = []
        gw = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                gw.requests.append((self.path, self.headers.get("X-Bench-Key")))
                answers = gw.routes.get(self.path)
                if answers is None:
                    status, body = 404, b"not found"
                else:
                    status, body = answers.pop(0) if len(answers) > 1 else answers[0]
                if isinstance(body, str):
                    body = body.encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(
            target=lambda: self.server.serve_forever(poll_interval=0.01), daemon=True
        )

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()

    def gateway_env(self, **extra):
        env = {
            k: v
            for k, v in os.environ.items()
            if k.upper() not in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "RIZZDB_BENCH_KEY")
        }
        env.update(RIZZDB_BENCH_GW=self.url, NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
        env.update(extra)
        return env


def run_listing(run, files):
    return f"/runs/{run}", (200, json.dumps({"files": files}))


def runs_body(runs, active=()):
    return json.dumps({"runs": list(runs), "active": list(active)})
