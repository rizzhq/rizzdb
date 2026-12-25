#!/usr/bin/env python3
"""Launches one benchmark Spot VM directly on GCE and waits for it (.github/workflows/bench.yml;
docs/project/bench-gcp.md).

Environment:
  RUN, SUITE, COMMIT (40 hex); optional RIZZDB_PREBUILT (`1` or `0`),
  RIZZDB_BENCH_PROJECT (default `rizzdb`), RIZZDB_BENCH_ZONE (default `us-central1-a`),
  RIZZDB_BENCH_BUCKET (default `rizzdb-bench-results`), RIZZDB_BENCH_MACHINE
  (default `c3-standard-4-lssd`), RIZZDB_POLL_SECONDS (default `60`),
  RIZZDB_SERIAL_SECONDS (default `15`), RIZZDB_SERIAL (`all` keeps boot/kernel lines),
  GITHUB_STEP_SUMMARY (Markdown summary appended).

Pass `--cleanup` to delete `rizzdb-run-$RUN` if it still exists (called from `if: always()` in
`bench.yml` so a cancelled workflow does not wait for GCE's 4 h max-run-duration).
"""

from __future__ import annotations

import os
import re
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchgcs

GONE_POLLS = 3
MAX_ERRORS = 5
MAX_HOURS = 4

# Clones the public repository at COMMIT and execs that commit's gce_startup.py directly.
BOOTSTRAP = r"""#!/bin/bash
set -euo pipefail
export HOME=/root
MD=http://metadata.google.internal/computeMetadata/v1
md() { curl -sf -H 'Metadata-Flavor: Google' "$MD/$1"; }
PROJECT=$(md project/project-id); ZONE=$(md instance/zone | awk -F/ '{print $NF}')
NAME=$(md instance/name); COMMIT=$(md instance/attributes/rizzdb-commit)
RUN=$(md instance/attributes/rizzdb-run); BUCKET=$(md instance/attributes/rizzdb-bucket)
REPO=$(md instance/attributes/rizzdb-repo)
fail() {
  echo "bootstrap failed" | gcloud storage cp - "gs://$BUCKET/runs/$RUN/status" || true
  gcloud compute instances delete "$NAME" --zone="$ZONE" --project="$PROJECT" --quiet
}
trap fail ERR
apt-get update -qq && apt-get install -y -qq git >/dev/null
git clone -q "https://github.com/$REPO.git" /opt/rizzdb
cd /opt/rizzdb && git checkout -q "$COMMIT"
trap - ERR
exec python3 scripts/bench/gce_startup.py
"""


def summary(lines: list[str]) -> None:
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")


class Serial:
    """Streams the VM's serial console via `gcloud compute instances get-serial-port-output`."""

    MARK = "google_metadata_script_runner"
    NEXT_RE = re.compile(r"--start=(\d+)")

    def __init__(self, run: str, proj: str, zn: str):
        self.instance = f"{benchgcs.VM_PREFIX}{run}"
        self.proj, self.zn = proj, zn
        self.start, self.partial = 0, ""
        self.all = os.environ.get("RIZZDB_SERIAL") == "all"

    def read(self, flush: bool = False) -> None:
        proc = benchgcs.run_gcloud(
            [
                "compute",
                "instances",
                "get-serial-port-output",
                self.instance,
                f"--project={self.proj}",
                f"--zone={self.zn}",
                f"--start={self.start}",
            ],
            proj=self.proj,
            timeout=60,
        )
        if proc.returncode != 0:
            return
        m = self.NEXT_RE.search(proc.stderr or "")
        if m:
            self.start = int(m.group(1))
        lines = (self.partial + (proc.stdout or "")).split("\n")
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


def launch_vm(
    run: str,
    suite: str,
    commit: str,
    *,
    prebuilt: bool,
    proj: str,
    zn: str,
    bkt: str,
    machine: str,
) -> None:
    if not (
        benchgcs.RUN_RE.fullmatch(run)
        and benchgcs.SUITE_RE.fullmatch(suite)
        and benchgcs.COMMIT_RE.fullmatch(commit)
    ):
        raise RuntimeError("invalid RUN, SUITE, or COMMIT")

    active = [i for i in benchgcs.list_active_vms(proj=proj, zn=zn) if i["status"] != "TERMINATED"]
    if active:
        names = ", ".join(i["name"] for i in active)
        raise RuntimeError(f"bench VM already active: {names}")

    if benchgcs.list_run_files(run, bkt=bkt, proj=proj):
        raise RuntimeError(f"run id {run!r} already exists in gs://{bkt}/runs/")

    if prebuilt and not benchgcs.object_exists(f"gs://{bkt}/bins/{commit}/manifest.sha256", proj):
        raise RuntimeError(f"prebuilt binaries not staged at gs://{bkt}/bins/{commit}/")

    name = f"{benchgcs.VM_PREFIX}{run}"
    metadata = [
        f"rizzdb-commit={commit}",
        f"rizzdb-suite={suite}",
        f"rizzdb-run={run}",
        f"rizzdb-bucket={bkt}",
        f"rizzdb-repo={benchgcs.DEFAULT_REPO}",
    ]
    if prebuilt:
        metadata.append("rizzdb-prebuilt=1")

    with tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False, encoding="utf-8") as tmp:
        tmp.write(BOOTSTRAP)
        bootstrap_path = tmp.name
    try:
        proc = benchgcs.run_gcloud(
            [
                "compute",
                "instances",
                "create",
                name,
                f"--project={proj}",
                f"--zone={zn}",
                f"--machine-type={machine}",
                "--provisioning-model=SPOT",
                "--instance-termination-action=DELETE",
                f"--max-run-duration={MAX_HOURS}h",
                "--no-restart-on-failure",
                "--maintenance-policy=TERMINATE",
                "--image-family=debian-12",
                "--image-project=debian-cloud",
                "--boot-disk-size=50GB",
                "--boot-disk-type=pd-balanced",
                f"--create-disk=name={name}-pd,device-name=rizzdb-pd,size=100GB,type=pd-balanced,auto-delete=yes",
                f"--service-account={benchgcs.vm_service_account(proj)}",
                "--scopes=cloud-platform",
                f"--labels=purpose=rizzdb-bench,rizzdb-run={run}",
                f"--metadata={','.join(metadata)}",
                f"--metadata-from-file=startup-script={bootstrap_path}",
                "--async",
            ],
            proj=proj,
            timeout=120,
        )
    finally:
        Path(bootstrap_path).unlink(missing_ok=True)
    if proc.returncode != 0:
        raise RuntimeError(f"compute instances create failed: {proc.stderr.strip()}")
    print(f"launched {name} ({machine} Spot, max {MAX_HOURS}h) in {proj}/{zn}", flush=True)


def cleanup_main() -> int:
    run = os.environ.get("RUN", "")
    if not benchgcs.RUN_RE.fullmatch(run):
        return 0
    proj, zn = benchgcs.project(), benchgcs.zone()
    active = [
        i
        for i in benchgcs.list_active_vms(proj=proj, zn=zn)
        if i.get("run") == run and i.get("status") != "TERMINATED"
    ]
    if not active:
        return 0
    deleted = benchgcs.delete_vm(run, proj=proj, zn=zn)
    print(f"cleanup: {benchgcs.VM_PREFIX}{run}: {'deleted' if deleted else 'delete failed'}")
    return 0


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if args == ["--cleanup"]:
        return cleanup_main()

    run, suite, commit = os.environ["RUN"], os.environ["SUITE"], os.environ["COMMIT"]
    prebuilt = os.environ.get("RIZZDB_PREBUILT") == "1"
    proj, zn, bkt = benchgcs.project(), benchgcs.zone(), benchgcs.bucket()
    machine = os.environ.get("RIZZDB_BENCH_MACHINE") or benchgcs.DEFAULT_MACHINE
    poll = int(os.environ.get("RIZZDB_POLL_SECONDS", "60"))
    tick = min(poll, int(os.environ.get("RIZZDB_SERIAL_SECONDS", "15")))

    try:
        launch_vm(run, suite, commit, prebuilt=prebuilt, proj=proj, zn=zn, bkt=bkt, machine=machine)
    except (RuntimeError, benchgcs.FetchError) as exc:
        print(f"launch failed: {exc}", flush=True)
        summary([f"### Bench `{run}`: not launched", "", f"`{exc}`"])
        return 1

    start = last = time.monotonic()
    serial = Serial(run, proj, zn)
    gone = errors = 0
    seen = None
    files: list[str] = []
    status: str | None = None
    while True:
        time.sleep(tick)
        serial.read()
        if time.monotonic() - last < poll:
            continue
        last = time.monotonic()
        minutes = int((time.monotonic() - start) / 60)
        try:
            status = benchgcs.read_status(run, bkt=bkt, proj=proj)
            files = benchgcs.list_run_files(run, bkt=bkt, proj=proj)
            vms = [i for i in benchgcs.list_active_vms(proj=proj, zn=zn) if i.get("run") == run]
            instance = vms[0]["status"] if vms else None
        except benchgcs.FetchError as exc:
            errors += 1
            print(f"[{minutes} min: {exc} ({errors}/{MAX_ERRORS})]", flush=True)
            if errors >= MAX_ERRORS:
                summary([f"### Bench `{run}`: lost", "", f"`{exc}`"])
                return 1
            continue
        errors = 0
        state = (status, instance, len(files))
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
    minutes = int((time.monotonic() - start) / 60)
    build_mode = "ci-prebuilt" if prebuilt else "vm-cargo"
    summary(
        [
            f"### Bench `{run}`: {status}",
            "",
            f"- suite `{suite}`, commit `{commit}`, `{build_mode}`, {minutes} min",
            f"- {len(files)} files, artifact `bench-{run}`; bucket path `gs://{bkt}/runs/{run}/`",
        ]
    )
    print(f"run {run}: {status} after {minutes} min, {len(files)} files")
    return 0 if status == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
