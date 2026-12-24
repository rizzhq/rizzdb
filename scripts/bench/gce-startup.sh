#!/bin/bash
# Shim: the measurement VM's startup program is scripts/bench/gce_startup.py. This file stays
# because the deployed gateway's bootstrap ends with `exec bash scripts/bench/gce-startup.sh`
# (docs/project/bench-gcp.md). It only makes sure python3 is there (the debian-12 image has it; the
# apt-get is a fallback) and starts the program. If it cannot, it reports status `failed` and
# deletes the VM, as the program does for every later failure.
set -euo pipefail

fail() {
  echo "gce-startup.sh: $1" >&2
  md() { curl -sf -H 'Metadata-Flavor: Google' "http://metadata.google.internal/computeMetadata/v1/$1"; }
  echo failed | gcloud storage cp - \
    "gs://$(md instance/attributes/nexdb-bucket)/runs/$(md instance/attributes/nexdb-run)/status" || true
  gcloud compute instances delete "$(md instance/name)" --quiet \
    --zone="$(md instance/zone | awk -F/ '{print $NF}')" --project="$(md project/project-id)"
  exit 1
}

program="$(dirname "$0")/gce_startup.py"
[ -f "$program" ] || fail "no $program (this shim runs from a clone of the repository)"
if ! command -v python3 > /dev/null; then
  { apt-get update -qq && apt-get install -y -qq python3 > /dev/null; } || fail "python3 cannot be installed"
fi
exec python3 "$program" "$@"
