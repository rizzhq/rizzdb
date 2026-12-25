#!/usr/bin/env python3
"""Launches one bench run through the gateway and waits for it (the bench workflow,
.github/workflows/bench.yml; docs/project/bench-gcp.md).

Environment: RUN, SUITE, COMMIT (40 hex); RIZZDB_BENCH_KEY (the gateway key);
RIZZDB_BENCH_GW (the gateway URL); optional GITHUB_STEP_SUMMARY (a Markdown summary is
appended), RIZZDB_POLL_SECONDS (default 60).

`POST /runs`, then `GET /runs/<run>` every poll until the run's `status` object is written
(`ok` or anything else, a failure). The run also fails if its VM is gone (or stopped) with no
status for three polls in a row: a Spot preemption or a bootstrap that died before writing it.
Meanwhile the VM's serial console is streamed (class Serial) every RIZZDB_SERIAL_SECONDS
(default 15). A request that fails is retried at the next poll; five failures in a row end the
wait. Exit 0 only for `ok`.
"""

import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

GONE_POLLS = 3
MAX_ERRORS = 5


def request(method, path, body=None):
    """(HTTP status, parsed JSON or text) of one gateway request; status 0 on a network error."""
    url = os.environ["RIZZDB_BENCH_GW"].rstrip("/") + path
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("X-Bench-Key", os.environ["RIZZDB_BENCH_KEY"])
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            code, raw = r.status, r.read()
    except urllib.error.HTTPError as e:
        code, raw = e.code, e.read()
    except (urllib.error.URLError, TimeoutError, OSError) as e:
        return 0, str(e)
    try:
        return code, json.loads(raw)
    except ValueError:
        return code, raw.decode(errors="replace")


def summary(lines):
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")


class Serial:
    """The VM's serial console, read from `next` on: prints the startup script's new lines
    (the `google_metadata_script_runner` ones, without their prefix; all lines with
    RIZZDB_SERIAL=all) and holds back an incomplete last line until the next read."""

    MARK = "google_metadata_script_runner"

    def __init__(self, run):
        self.run, self.start, self.partial = run, 0, ""
        self.all = os.environ.get("RIZZDB_SERIAL") == "all"

    def read(self, flush=False):
        code, body = request("GET", f"/runs/{self.run}/serial?start={self.start}")
        if code != 200 or not isinstance(body, dict):
            body = {}
        if body.get("next") is not None:
            self.start = int(body["next"])
        lines = (self.partial + (body.get("contents") or "")).split("\n")
        self.partial = "" if flush else lines.pop()
        for line in lines:
            line = line.rstrip("\r")
            if self.all:
                print(line)
            elif self.MARK in line:
                when = re.search(r"T(\d\d:\d\d:\d\d)", line)
                rest = line.split("]: ", 1)[-1].split('command("/bin/bash"): ', 1)[-1]
                print(when.group(1) if when else "--:--:--", rest)
        sys.stdout.flush()


def main():
    run, suite, commit = os.environ["RUN"], os.environ["SUITE"], os.environ["COMMIT"]
    prebuilt = os.environ.get("RIZZDB_PREBUILT") == "1"
    poll = int(os.environ.get("RIZZDB_POLL_SECONDS", "60"))
    tick = min(poll, int(os.environ.get("RIZZDB_SERIAL_SECONDS", "15")))
    payload = {"run": run, "suite": suite, "commit": commit}
    if prebuilt:
        payload["prebuilt"] = True
    code, body = request("POST", "/runs", payload)
    print(f"launch: HTTP {code}: {body}", flush=True)
    if code != 202:
        summary([f"### Bench `{run}`: not launched", "", f"HTTP {code}: `{body}`"])
        return 1
    start = last = time.monotonic()
    serial = Serial(run)
    gone = errors = 0
    seen = None
    while True:
        time.sleep(tick)
        serial.read()
        if time.monotonic() - last < poll:
            continue
        last = time.monotonic()
        code, body = request("GET", f"/runs/{run}")
        minutes = int((time.monotonic() - start) / 60)
        if code != 200 or not isinstance(body, dict):
            errors += 1
            print(f"[{minutes} min: HTTP {code}: {body} ({errors}/{MAX_ERRORS})]", flush=True)
            if errors >= MAX_ERRORS:
                summary([f"### Bench `{run}`: lost", "", f"HTTP {code}: `{body}`"])
                return 1
            continue
        errors = 0
        status, instance = body.get("status"), body.get("instance")
        state = (status, instance, len(body.get("files") or []))
        if state != seen:
            print(
                f"[{minutes} min: status={status} instance={instance} files={state[2]}]",
                flush=True,
            )
            seen = state
        if status is not None:
            break
        gone = gone + 1 if instance in (None, "TERMINATED") else 0
        if gone >= GONE_POLLS:
            status = "VM gone with no status"
            break
    serial.read(flush=True)
    files = body.get("files") or []
    minutes = int((time.monotonic() - start) / 60)
    build_mode = "ci-prebuilt" if prebuilt else "vm-cargo"
    summary(
        [
            f"### Bench `{run}`: {status}",
            "",
            f"- suite `{suite}`, commit `{commit}`, `{build_mode}`, {minutes} min",
            f"- {len(files)} files, artifact `bench-{run}`; bucket path `runs/{run}/`",
        ]
    )
    print(f"run {run}: {status} after {minutes} min, {len(files)} files")
    return 0 if status == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
