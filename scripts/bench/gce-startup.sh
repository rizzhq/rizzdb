#!/bin/bash
# Startup script of a one-shot NexDB measurement VM (docs/bench-gcp.md).
# Reads its job from instance metadata, measures, uploads to Cloud Storage, deletes itself.
set -uo pipefail
export HOME=/root
MD=http://metadata.google.internal/computeMetadata/v1
md() { curl -sf -H 'Metadata-Flavor: Google' "$MD/$1"; }
COMMIT=$(md instance/attributes/nexdb-commit)
SUITE=$(md instance/attributes/nexdb-suite || echo smoke)
RUN=$(md instance/attributes/nexdb-run)
BUCKET=$(md instance/attributes/nexdb-bucket)
PROJECT=$(md project/project-id)
ZONE=$(md instance/zone | awk -F/ '{print $NF}')
NAME=$(md instance/name)
OUT=/var/nexdb-run; mkdir -p "$OUT"
exec > >(tee -a "$OUT/run.log") 2>&1
upload() { gcloud storage cp -r "$OUT"/* "gs://$BUCKET/runs/$RUN/" || true; }
finish() {
  echo "finished: $(date -Is) status=$1"; echo "$1" > "$OUT/status"
  upload
  gcloud compute instances delete "$NAME" --zone="$ZONE" --project="$PROJECT" --quiet
}
trap 'finish failed; exit 1' ERR
set -eE
echo "run=$RUN commit=$COMMIT suite=$SUITE start=$(date -Is)"

# Disks: the local NVMe SSD and the pd-balanced comparison disk.
apt-get update -qq && apt-get install -y -qq build-essential git fio jq pkg-config >/dev/null
mount_disk() { mkfs.ext4 -q -F "$1"; mkdir -p "$2"; mount -o noatime "$1" "$2"; }
mount_disk /dev/disk/by-id/google-local-nvme-ssd-0 /mnt/nvme
mount_disk /dev/disk/by-id/google-nexdb-pd /mnt/pd

# Host metadata.
{ echo "commit: $COMMIT"; echo "machine: $(md instance/machine-type | awk -F/ '{print $NF}')"
  echo "zone: $ZONE"; echo "kernel: $(uname -r)"; lscpu | grep -E 'Model name|^CPU\(s\)'
  free -g | head -2; lsblk -o NAME,MODEL,SIZE,ROTA,MOUNTPOINT; mount | grep /mnt/
} > "$OUT/host.txt"

# Raw device fsync rate (4 KiB write + fdatasync, one job), 30 s per disk.
for d in nvme pd; do
  fio --name=fsync-$d --directory=/mnt/$d --rw=write --bs=4k --size=256m --fdatasync=1 \
      --ioengine=sync --runtime=30 --time_based --output-format=json > "$OUT/fio-$d.json"
  rm -f /mnt/$d/fsync-$d*
done

# Source: the gateway's bootstrap has already cloned the commit to /opt/nexdb; a VM started
# with this script directly clones it here, with a read-only token from Secret Manager.
if [ ! -d /opt/nexdb/.git ]; then
  TOKEN=$(md instance/service-accounts/default/token | jq -r .access_token)
  GH=$(curl -sf -H "Authorization: Bearer $TOKEN" \
    "https://secretmanager.googleapis.com/v1/projects/$PROJECT/secrets/github-nexdb-read/versions/latest:access" \
    | jq -r .payload.data | base64 -d)
  git clone -q "https://x-access-token:$GH@github.com/jsedlacek/nexdb.git" /opt/nexdb
  unset GH; git -C /opt/nexdb checkout -q "$COMMIT"
fi
cd /opt/nexdb
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none >/dev/null
. "$HOME/.cargo/env"
rustup toolchain install "$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)" --profile minimal >/dev/null
T0=$(date +%s); cargo build --release -q -p nexdb-bench; echo "build_seconds: $(( $(date +%s) - T0 ))" >> "$OUT/host.txt"
BIN=/opt/nexdb/target/release

case "$SUITE" in
  smoke)
    for d in nvme pd; do
      mkdir -p /mnt/$d/commit-disk
      "$BIN/nexdb-experiment" commit-disk --dir /mnt/$d/commit-disk > "$OUT/commit-disk-$d.txt"
      rm -rf /mnt/$d/commit-disk
    done ;;
  *) echo "unknown suite $SUITE"; false ;;
esac
trap - ERR
finish ok
