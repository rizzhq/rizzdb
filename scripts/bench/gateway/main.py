"""RizzDB bench gateway: a narrow HTTP front for measurement VMs (docs/project/bench-gcp.md).

The only way agent sessions reach GCP. A shared key (header X-Bench-Key, injected by the
session environment's proxy) authorizes; the gateway itself limits what can happen:
allowed machine types only, at most BENCH_MAX_ACTIVE VMs at once and BENCH_MAX_PER_DAY
launches a day, one project, one bucket. It deletes nothing (VMs delete themselves).

Phase 30b item 11: each gunicorn thread has its own authorized session (a `requests` session
is not safe to share across threads), every outbound request carries `TIMEOUT`, and the
VM's bootstrap passes no token as a command-line argument.
"""

import base64
import datetime
import hmac
import os
import re
import threading
import time
import urllib.parse

import google.auth
from flask import Flask, Response, jsonify, request
from google.auth.transport.requests import AuthorizedSession

PROJECT = os.environ["BENCH_PROJECT"]
ZONE = os.environ.get("BENCH_ZONE", "us-central1-a")
BUCKET = os.environ["BENCH_BUCKET"]
KEY_SECRET = os.environ.get("BENCH_KEY_SECRET", "bench-gw-key")
MACHINES = os.environ.get("BENCH_MACHINES", "c3-standard-4-lssd").split(",")
MAX_ACTIVE = int(os.environ.get("BENCH_MAX_ACTIVE", "1"))
MAX_PER_DAY = int(os.environ.get("BENCH_MAX_PER_DAY", "12"))
MAX_HOURS = int(os.environ.get("BENCH_MAX_HOURS", "4"))
REPO = os.environ.get("BENCH_REPO", "rizzhq/rizzdb")

COMPUTE = f"https://compute.googleapis.com/compute/v1/projects/{PROJECT}/zones/{ZONE}"
STORAGE = f"https://storage.googleapis.com/storage/v1/b/{BUCKET}/o"
RUN_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,39}$")
SUITE_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,31}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
FILE_RE = re.compile(r"^[A-Za-z0-9._/-]{1,200}$")

# Prebuilt benchmark binaries uploaded by GitHub Actions (docs/project/bench-gcp.md).
# Stored under `bins/<commit>/<name>` in the results bucket so runs on the same commit reuse
# CI builds without polluting `runs/` and each upload stays well below Cloud Run's 32 MiB limit.
MAX_BIN_BYTES = int(os.environ.get("BENCH_MAX_BIN_BYTES", str(24 * 1024 * 1024)))
ALLOWED_BINS = frozenset(
    {
        "manifest.sha256",
        "rizzdb-experiment.gz",
        "rizzdb-memory.gz",
        "rizzdb-sqlbench.gz",
        "rizzdb-server.gz",
        "rizzdb-demo-shop.gz",
        "verify-rizzdb-experiment.gz",
    }
)

# (connect, read) seconds for every outbound request; the session's own token refresh is
# bounded by the read part. Below gunicorn's 120 s worker timeout.
TIMEOUT = (10, 60)

app = Flask(__name__)
_key = {"value": None, "at": 0.0}
_key_lock = threading.Lock()
_launch_lock = threading.Lock()
_local = threading.local()


def session():
    """This thread's authorized session, made on its first request."""
    s = getattr(_local, "session", None)
    if s is None:
        creds, _ = google.auth.default(scopes=["https://www.googleapis.com/auth/cloud-platform"])
        s = AuthorizedSession(creds, refresh_timeout=TIMEOUT[1])
        _local.session = s
    return s


def call(method, url, **kwargs):
    """One outbound request on this thread's session, with `TIMEOUT`."""
    return session().request(method, url, timeout=TIMEOUT, **kwargs)


# The VM's startup script: clone the commit, then run that commit's own runner script.
BOOTSTRAP = r"""#!/bin/bash
set -euo pipefail
export HOME=/root
MD=http://metadata.google.internal/computeMetadata/v1
md() { curl -sf -H 'Metadata-Flavor: Google' "$MD/$1"; }
PROJECT=$(md project/project-id); ZONE=$(md instance/zone | awk -F/ '{print $NF}')
NAME=$(md instance/name); COMMIT=$(md instance/attributes/nexdb-commit)
RUN=$(md instance/attributes/nexdb-run); BUCKET=$(md instance/attributes/nexdb-bucket)
REPO=$(md instance/attributes/nexdb-repo)
fail() {
  echo "bootstrap failed" | gcloud storage cp - "gs://$BUCKET/runs/$RUN/status" || true
  gcloud compute instances delete "$NAME" --zone="$ZONE" --project="$PROJECT" --quiet
}
trap fail ERR
apt-get update -qq && apt-get install -y -qq git jq >/dev/null
# Neither token is a command-line argument (visible to every process): curl reads the header
# from a file descriptor, git from its environment (GIT_CONFIG_*).
TOKEN=$(md instance/service-accounts/default/token | jq -r .access_token)
GH=$(curl -sf -H @<(printf 'Authorization: Bearer %s\n' "$TOKEN") \
  "https://secretmanager.googleapis.com/v1/projects/$PROJECT/secrets/github-nexdb-read/versions/latest:access" \
  | jq -r .payload.data | base64 -d)
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.https://github.com/.extraheader \
  GIT_CONFIG_VALUE_0="Authorization: Basic $(printf 'x-access-token:%s' "$GH" | base64 -w0)" \
  git clone -q "https://github.com/$REPO.git" /opt/nexdb
unset GH TOKEN
cd /opt/nexdb && git checkout -q "$COMMIT"
trap - ERR
exec bash scripts/bench/gce-startup.sh
"""


def bench_key():
    with _key_lock:
        if _key["value"] is None or time.time() - _key["at"] > 300:
            r = call(
                "GET",
                f"https://secretmanager.googleapis.com/v1/projects/{PROJECT}/secrets/"
                f"{KEY_SECRET}/versions/latest:access",
            )
            if r.status_code != 200:
                return None
            _key["value"] = base64.b64decode(r.json()["payload"]["data"]).decode().strip()
            _key["at"] = time.time()
        return _key["value"]


@app.before_request
def authorize():
    if request.path == "/healthz":
        return None
    key = bench_key()
    given = request.headers.get("X-Bench-Key", "")
    if not key or not hmac.compare_digest(given.encode(), key.encode()):
        return jsonify(error="unauthorized"), 401
    return None


def bench_instances():
    r = call("GET", f"{COMPUTE}/instances", params={"filter": "labels.purpose=nexdb-bench"})
    r.raise_for_status()
    return r.json().get("items", [])


def objects(prefix, delimiter=None):
    params = {"prefix": prefix}
    if delimiter:
        params["delimiter"] = delimiter
    names, prefixes, token = [], [], None
    while True:
        if token:
            params["pageToken"] = token
        r = call("GET", STORAGE, params=params)
        r.raise_for_status()
        body = r.json()
        names += [o["name"] for o in body.get("items", [])]
        prefixes += body.get("prefixes", [])
        token = body.get("nextPageToken")
        if not token:
            return names, prefixes


def read_object(name):
    r = call("GET", f"{STORAGE}/{urllib.parse.quote(name, safe='')}", params={"alt": "media"})
    return r.status_code, r.content


def write_object(name, data, content_type="text/plain"):
    r = call(
        "POST",
        f"https://storage.googleapis.com/upload/storage/v1/b/{BUCKET}/o",
        params={"uploadType": "media", "name": name},
        data=data,
        headers={"Content-Type": content_type},
    )
    r.raise_for_status()


@app.get("/healthz")
def healthz():
    return "ok"


@app.get("/runs")
def list_runs():
    _, prefixes = objects("runs/", "/")
    return jsonify(
        active=[
            {"name": i["name"], "status": i["status"], "run": i.get("labels", {}).get("nexdb-run")}
            for i in bench_instances()
        ],
        runs=sorted(p.split("/")[1] for p in prefixes),
        limits={
            "machines": MACHINES,
            "max_active": MAX_ACTIVE,
            "max_per_day": MAX_PER_DAY,
            "max_hours": MAX_HOURS,
        },
    )


@app.post("/runs")
def create_run():
    body = request.get_json(force=True, silent=True) or {}
    run, suite = body.get("run", ""), body.get("suite", "smoke")
    commit, machine = body.get("commit", ""), body.get("machine", MACHINES[0])
    prebuilt = bool(body.get("prebuilt", False))
    hours = int(body.get("hours", MAX_HOURS))
    if not RUN_RE.match(run) or not SUITE_RE.match(suite) or not COMMIT_RE.match(commit):
        return jsonify(error="run [a-z0-9-]{1,40}, suite [a-z0-9-]{1,32}, commit = 40 hex"), 400
    if machine not in MACHINES:
        return jsonify(error=f"machine not allowed; allowed: {MACHINES}"), 403
    if not 1 <= hours <= MAX_HOURS:
        return jsonify(error=f"hours 1..{MAX_HOURS}"), 400
    with _launch_lock:
        active = [i for i in bench_instances() if i["status"] not in ("TERMINATED",)]
        if len(active) >= MAX_ACTIVE:
            return jsonify(error="too many active VMs", active=[i["name"] for i in active]), 409
        today = datetime.datetime.now(datetime.timezone.utc).date().isoformat()
        launched, _ = objects(f"gw/launches/{today}/")
        if len(launched) >= MAX_PER_DAY:
            return jsonify(error=f"daily launch limit {MAX_PER_DAY} reached"), 429
        existing, _ = objects(f"runs/{run}/")
        if existing:
            return jsonify(error="run id already used"), 409
        if prebuilt:
            code, _ = read_object(f"bins/{commit}/manifest.sha256")
            if code != 200:
                return jsonify(error=f"prebuilt binaries not staged for commit {commit}"), 400
        name = f"nexdb-run-{run}"
        disk = f"zones/{ZONE}/diskTypes/pd-balanced"
        metadata_items = [
            {"key": "startup-script", "value": BOOTSTRAP},
            {"key": "nexdb-commit", "value": commit},
            {"key": "nexdb-suite", "value": suite},
            {"key": "nexdb-run", "value": run},
            {"key": "nexdb-bucket", "value": BUCKET},
            {"key": "nexdb-repo", "value": REPO},
        ]
        if prebuilt:
            metadata_items.append({"key": "nexdb-prebuilt", "value": "1"})
        instance = {
            "name": name,
            "machineType": f"zones/{ZONE}/machineTypes/{machine}",
            "labels": {"purpose": "nexdb-bench", "nexdb-run": run},
            "scheduling": {
                "provisioningModel": "SPOT",
                "instanceTerminationAction": "DELETE",
                "maxRunDuration": {"seconds": str(hours * 3600)},
                "onHostMaintenance": "TERMINATE",
                "automaticRestart": False,
            },
            "disks": [
                {
                    "boot": True,
                    "autoDelete": True,
                    "initializeParams": {
                        "sourceImage": "projects/debian-cloud/global/images/family/debian-12",
                        "diskSizeGb": "50",
                        "diskType": disk,
                    },
                },
                {
                    "autoDelete": True,
                    "deviceName": "nexdb-pd",
                    "initializeParams": {
                        "diskName": f"{name}-pd",
                        "diskSizeGb": "100",
                        "diskType": disk,
                    },
                },
            ],
            "networkInterfaces": [
                {
                    "network": "global/networks/default",
                    "accessConfigs": [{"type": "ONE_TO_ONE_NAT", "name": "External NAT"}],
                }
            ],
            "serviceAccounts": [
                {"email": "default", "scopes": ["https://www.googleapis.com/auth/cloud-platform"]}
            ],
            "metadata": {"items": metadata_items},
        }
        r = call("POST", f"{COMPUTE}/instances", json=instance)
        if r.status_code >= 300:
            return jsonify(error="compute API", detail=r.json()), 502
        at = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None).isoformat()
        write_object(f"gw/launches/{today}/{run}", f"{commit} {suite} {machine} {at}Z")
    return jsonify(
        run=run, instance=name, machine=machine, suite=suite, commit=commit, prebuilt=prebuilt
    ), 202


@app.get("/runs/<run>")
def get_run(run):
    if not RUN_RE.match(run):
        return jsonify(error="bad run id"), 400
    names, _ = objects(f"runs/{run}/")
    code, status = read_object(f"runs/{run}/status")
    inst = [i for i in bench_instances() if i.get("labels", {}).get("nexdb-run") == run]
    return jsonify(
        run=run,
        instance=inst[0]["status"] if inst else None,
        status=status.decode().strip() if code == 200 else None,
        files=[n[len(f"runs/{run}/") :] for n in names],
    )


@app.get("/runs/<run>/files/<path:name>")
def get_file(run, name):
    if not RUN_RE.match(run) or not FILE_RE.match(name) or ".." in name:
        return jsonify(error="bad path"), 400
    code, data = read_object(f"runs/{run}/{name}")
    if code != 200:
        return jsonify(error="not found"), 404
    return Response(data, mimetype="text/plain")


@app.get("/runs/<run>/serial")
def serial(run):
    if not RUN_RE.match(run):
        return jsonify(error="bad run id"), 400
    r = call(
        "GET",
        f"{COMPUTE}/instances/nexdb-run-{run}/serialPort",
        params={"start": request.args.get("start", "0")},
    )
    if r.status_code != 200:
        return jsonify(error="no such running instance"), 404
    body = r.json()
    return jsonify(next=body.get("next"), contents=body.get("contents", "")[-200_000:])


@app.get("/bins/<commit>")
def list_bins(commit):
    if not COMMIT_RE.match(commit):
        return jsonify(error="commit = 40 hex"), 400
    prefix = f"bins/{commit}/"
    names, _ = objects(prefix)
    code, manifest = read_object(f"{prefix}manifest.sha256")
    return jsonify(
        commit=commit,
        files=sorted(n[len(prefix) :] for n in names),
        manifest=manifest.decode("utf-8", errors="replace") if code == 200 else None,
    )


@app.put("/bins/<commit>/<name>")
def put_bin(commit, name):
    if not COMMIT_RE.match(commit):
        return jsonify(error="commit = 40 hex"), 400
    if name not in ALLOWED_BINS:
        return jsonify(error=f"binary name not allowed; allowed: {sorted(ALLOWED_BINS)}"), 400
    data = request.get_data(cache=False)
    if not data:
        return jsonify(error="empty body"), 400
    if len(data) > MAX_BIN_BYTES:
        return jsonify(error=f"payload exceeds {MAX_BIN_BYTES} bytes"), 413
    content_type = "text/plain" if name.endswith(".sha256") else "application/gzip"
    write_object(f"bins/{commit}/{name}", data, content_type=content_type)
    return jsonify(commit=commit, name=name, bytes=len(data)), 200
