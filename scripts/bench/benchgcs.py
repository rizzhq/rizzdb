"""Direct GCS/GCE helper shared by bench scripts (`gh-run.py`, `fetch-run.py`,
`manifest.py`, `verify-raw.py`; see docs/project/bench-gcp.md).

Standard library only; shells out to `gcloud` (`--quiet`, bounded `--limit`, explicit
`--project` and `--billing-project` when token auth is active).
"""

from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_PROJECT = "rizzdb"
DEFAULT_ZONE = "us-central1-a"
DEFAULT_BUCKET = "rizzdb-bench-results"
DEFAULT_MACHINE = "c3-standard-4-lssd"
DEFAULT_REPO = "rizzhq/rizzdb"
VM_PREFIX = "rizzdb-run-"

RUN_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,39}$")
SUITE_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,31}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
FILE_RE = re.compile(r"^[A-Za-z0-9._/-]{1,200}$")
RUN_USAGE = "usage: scripts/bench/fetch-run.py RUN [DEST] (RUN matching [a-z0-9][a-z0-9-]{0,39})"


class FetchError(Exception):
    """Any GCS/GCE query or download failure, already formatted for stderr."""


def project(override: str | None = None) -> str:
    return override or os.environ.get("RIZZDB_BENCH_PROJECT") or DEFAULT_PROJECT


def zone(override: str | None = None) -> str:
    return override or os.environ.get("RIZZDB_BENCH_ZONE") or DEFAULT_ZONE


def bucket(override: str | None = None) -> str:
    return override or os.environ.get("RIZZDB_BENCH_BUCKET") or DEFAULT_BUCKET


def vm_service_account(proj: str | None = None) -> str:
    return f"rizzdb-bench-vm@{project(proj)}.iam.gserviceaccount.com"


def billing_args(proj: str | None = None) -> list[str]:
    if os.environ.get("CLOUDSDK_AUTH_ACCESS_TOKEN") or os.environ.get(
        "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE"
    ):
        return [f"--billing-project={project(proj)}"]
    return []


def run_gcloud(
    args: list[str],
    *,
    proj: str | None = None,
    timeout: int = 120,
    with_billing: bool = True,
) -> subprocess.CompletedProcess[str]:
    cmd = ["gcloud", *args]
    if with_billing:
        cmd.extend(billing_args(proj))
    cmd.append("--quiet")
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise FetchError(f"benchgcs: gcloud {' '.join(args[:3])} failed: {exc}") from None


def list_active_vms(proj: str | None = None, zn: str | None = None) -> list[dict]:
    """List GCE instances tagged `purpose=rizzdb-bench` in the bench zone."""
    p, z = project(proj), zone(zn)
    proc = run_gcloud(
        [
            "compute",
            "instances",
            "list",
            f"--project={p}",
            f"--zones={z}",
            "--filter=labels.purpose=rizzdb-bench",
            "--limit=50",
            "--format=json(name,status,labels)",
        ],
        proj=p,
    )
    if proc.returncode != 0:
        raise FetchError(f"benchgcs: list active VMs failed: {proc.stderr.strip()}")
    try:
        items = json.loads(proc.stdout or "[]")
    except ValueError:
        raise FetchError("benchgcs: invalid JSON from compute instances list") from None
    out = []
    for inst in items:
        labels = inst.get("labels") or {}
        out.append(
            {
                "name": inst.get("name", ""),
                "status": inst.get("status", ""),
                "run": labels.get("rizzdb-run"),
            }
        )
    return out


def list_runs(bkt: str | None = None, proj: str | None = None) -> list[str]:
    """Return sorted run IDs under `gs://<bucket>/runs/`."""
    b, p = bucket(bkt), project(proj)
    prefix = f"gs://{b}/runs/"
    proc = run_gcloud(["storage", "ls", prefix], proj=p)
    if proc.returncode != 0:
        err = proc.stderr.strip()
        if "matched no objects" in err.lower() or "one or more urls matched no" in err.lower():
            return []
        raise FetchError(f"benchgcs: listing {prefix} failed: {err}")
    runs = set()
    for raw in proc.stdout.splitlines():
        line = raw.strip()
        if not line.startswith(prefix):
            continue
        rest = line[len(prefix) :].strip("/")
        if rest and "/" not in rest:
            runs.add(rest)
    return sorted(runs)


def list_run_files(run: str, bkt: str | None = None, proj: str | None = None) -> list[str]:
    """Return sorted relative file paths under `gs://<bucket>/runs/<run>/`."""
    if not RUN_RE.fullmatch(run):
        raise FetchError(f"fetch-run: invalid run id {run!r}")
    b, p = bucket(bkt), project(proj)
    prefix = f"gs://{b}/runs/{run}/"
    proc = run_gcloud(["storage", "ls", "-r", prefix], proj=p)
    if proc.returncode != 0:
        err = proc.stderr.strip()
        if "matched no objects" in err.lower() or "one or more urls matched no" in err.lower():
            return []
        raise FetchError(f"fetch-run: listing {prefix} failed: {err}")
    files = []
    for raw in proc.stdout.splitlines():
        line = raw.strip()
        if not line or line.endswith((":", "/")):
            continue
        if not line.startswith(prefix):
            continue
        rel = line[len(prefix) :]
        if rel:
            files.append(rel)
    return sorted(files)


def fetch_runs(
    out: str | Path,
    *,
    bkt: str | None = None,
    proj: str | None = None,
    zn: str | None = None,
) -> dict:
    """Write `{"active": [...], "runs": [...]}` JSON to `out` and return it."""
    data = {
        "active": list_active_vms(proj=proj, zn=zn),
        "runs": list_runs(bkt=bkt, proj=proj),
    }
    Path(out).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    return data


def fetch_run(
    run: str,
    dest: str | Path,
    *,
    bkt: str | None = None,
    proj: str | None = None,
) -> list[str]:
    """Download every file of `run` from GCS into `dest`; returns relative file names."""
    if not RUN_RE.fullmatch(run):
        raise FetchError(RUN_USAGE)
    files = list_run_files(run, bkt=bkt, proj=proj)
    if not files:
        raise FetchError(f"fetch-run: run {run} lists no files")
    for name in files:
        if not FILE_RE.fullmatch(name) or ".." in name.split("/") or name.startswith("/"):
            raise FetchError(f"fetch-run: run {run}: lists an unexpected file name {name!r}")
    dest_path = Path(dest)
    dest_path.mkdir(parents=True, exist_ok=True)
    b, p = bucket(bkt), project(proj)
    src = f"gs://{b}/runs/{run}"
    proc = run_gcloud(["storage", "rsync", "-r", src, str(dest_path)], proj=p, timeout=600)
    if proc.returncode != 0:
        raise FetchError(f"fetch-run: syncing {src} failed: {proc.stderr.strip()}")
    return files


def read_status(run: str, bkt: str | None = None, proj: str | None = None) -> str | None:
    """Read `gs://<bucket>/runs/<run>/status`, or return None when absent."""
    b, p = bucket(bkt), project(proj)
    proc = run_gcloud(["storage", "cat", f"gs://{b}/runs/{run}/status"], proj=p, timeout=60)
    if proc.returncode != 0:
        return None
    text = proc.stdout.strip()
    return text or None


def object_exists(uri: str, proj: str | None = None) -> bool:
    """Return True iff the exact GCS object URI exists."""
    proc = run_gcloud(["storage", "ls", uri], proj=proj, timeout=60)
    return proc.returncode == 0 and bool(proc.stdout.strip())


def delete_vm(run: str, proj: str | None = None, zn: str | None = None) -> bool:
    """Delete `rizzdb-run-<run>` if it exists; returns True if deleted."""
    p, z = project(proj), zone(zn)
    proc = run_gcloud(
        [
            "compute",
            "instances",
            "delete",
            f"{VM_PREFIX}{run}",
            f"--project={p}",
            f"--zone={z}",
        ],
        proj=p,
        timeout=120,
    )
    return proc.returncode == 0
