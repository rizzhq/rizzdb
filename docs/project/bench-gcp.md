# Measurement Host on Google Cloud

Decision-grade benchmarks run on a one-shot GCE Spot VM launched directly from GitHub Actions
([`.github/workflows/bench.yml`](../../.github/workflows/bench.yml)). The workflow compiles
release binaries in CI, uploads them to Cloud Storage, launches the VM, streams its serial console,
fetches the outputs as a workflow artifact, and guarantees the VM is deleted when done.

## GCP Project & Resources

- **Project:** `rizzdb` (also hosts the live Demo E-shop: `rizzdb-demo-db` VM,
  `rizzdb-demo-shop-pgwire` Cloud Run, Artifact Registry `us-east1/.../rizzdb-demo`, and
  `gs://rizzdb-demo-backups`; see [Demo E-Shop Deployment](../user/guides/demo-shop.md)).
- **Bench region / zone:** `us-central1` / `us-central1-a`.
- **Results bucket:** `gs://rizzdb-bench-results` (uniform bucket-level access, public access
  prevention).
  - `runs/<run-id>/`: `host.txt`, `fio-*.json`, suite outputs, `run.log`, `status`.
  - `bins/<commit>/`: CI-prebuilt `.gz` binaries and `manifest.sha256`.
- **Auth (Workload Identity Federation, zero stored keys or secrets):**
  - Pool `github`, provider `rizzdb-bench` — admits only [`.github/workflows/bench.yml`](../../.github/workflows/bench.yml)
    on `refs/heads/main` triggered by `workflow_dispatch`.
  - CI service account `rizzdb-bench-ci@rizzdb.iam.gserviceaccount.com`: custom role `rizzdbBenchCi`
    (create/read/list/serial on Compute Engine), conditional `rizzdbBenchVmDeleter` restricted to
    `zones/us-central1-a/instances/rizzdb-run-*`, `serviceAccountUser` on `rizzdb-bench-vm`,
    bucket `objectViewer` + conditional `objectAdmin` on `bins/` only.
  - VM service account `rizzdb-bench-vm@rizzdb.iam.gserviceaccount.com`: bucket `objectViewer` +
    conditional `objectAdmin` on `runs/` only, plus conditional `rizzdbBenchVmDeleter` on
    `rizzdb-run-*` so the VM can delete itself (never touches `rizzdb-demo-db`).

## Machine & Stuck-VM / Spend Guardrails

- **Host:** `c3-standard-4-lssd` Spot VM (4 vCPU, 16 GB RAM, 375 GB local NVMe SSD, ~\$0.08–0.09/h)
  plus an auto-deleted 100 GB `pd-balanced` comparison disk (`device-name=rizzdb-pd`). Larger
  machines require explicit user approval; ARM is not used.
- **Four layers against stuck VMs and runaway spend:**
  1. **GCE hard lifetime cap:** `--provisioning-model=SPOT --max-run-duration=4h
     --instance-termination-action=DELETE` with `auto-delete=yes` on both disks — GCP forcefully
     deletes the VM even if the guest kernel hangs or Actions crashes.
  2. **Immediate self-delete & CI cleanup:** `gce_startup.py` deletes the VM on every exit path,
     and `bench.yml` runs `gh-run.py --cleanup` under `if: always()` to delete `rizzdb-run-<run>`
     immediately on workflow cancel or timeout.
  3. **Single active VM:** `concurrency: group: bench` in `bench.yml` plus a pre-launch check for
     any active VM labeled `purpose=rizzdb-bench`.
  4. **Billing budget & standing limits:** monthly budget alert on project `rizzdb` (350 CZK ≈
     \$15/mo at 50 % / 75 % / 100 %). Standing rule: ≤ ≈ \$5 per launch; stop and ask before
     passing 75 % of an active budget window.

## Running a Measurement

- **Routine CPU / warm-cache iteration:** run locally (including
  [`scripts/bench/compare/compare.py`](../../scripts/bench/compare/compare.py)).
- **Decision-grade storage (`fdatasync`), cold-cache (`drop_caches`), multi-core, and cross-engine
  measurements:** launch via GitHub Actions:

```bash
gh workflow run bench.yml -f suite=smoke
gh workflow run bench.yml -f suite=smoke -f prebuilt=false   # fallback: compile on the VM
```

- **Inputs:** `suite` (required), `commit` (40 hex, pushed; default head of `main`), `run`
  (default `<suite>-<date>-<commit7>-<attempt>`), `prebuilt` (boolean, default `true`).
- **How `prebuilt=true` works:** the `build` job compiles stripped release binaries in a Debian 12
  (`mirror.gcr.io/library/rust:slim-bookworm`, `glibc 2.36` — matching `debian-12` on the VM)
  container with warm Cargo cache. [`scripts/bench/stage-bins.py`](../../scripts/bench/stage-bins.py)
  packs deterministic `.gz` files + `manifest.sha256` and uploads them straight to
  `gs://rizzdb-bench-results/bins/<commit>/`. The `run` job then runs
  [`scripts/bench/gh-run.py`](../../scripts/bench/gh-run.py), which launches `rizzdb-run-<run>`,
  streams its serial console every 15 s, polls `status` every 60 s, and archives `raw/<run>/` as
  artifact `bench-<run>` (90 days).
- On the VM, [`scripts/bench/gce_startup.py`](../../scripts/bench/gce_startup.py) downloads and
  SHA-256-verifies `bins/<commit>/`, unpacks into `target/release/`, logs
  `build_source: ci-prebuilt` in `host.txt`, and skips `rustup`/`cargo build` unless the suite
  itself runs `cargo`.

## Adding or Changing Suites

Suites live in `SUITES` inside [`scripts/bench/gce_startup.py`](../../scripts/bench/gce_startup.py)
(Python 3 standard library only). After adding or editing a suite, update its fixture and verify:

```bash
RIZZDB_SUITE_DRY=1 python3 scripts/bench/gce_startup.py list
RIZZDB_SUITE_DRY=1 python3 scripts/bench/gce_startup.py <suite>
python3 scripts/tests/gce_startup_suites_test.py record <suite>
python3 scripts/tests/gce_startup_test.py
```

- **Engine suites:** `engine-ab` runs [`scripts/bench-smoke.py`](../../scripts/bench-smoke.py) A/A
  then A/B against `ENGINE_BASE` (marking metrics with >10 % A/A drift `NOISY`); `engine-profile`
  records `perf record -e cpu-clock -g` on the profiling build.

## Raw Output & Run Manifest

Raw outputs stay in `gs://rizzdb-bench-results/runs/<run>/`; the repo tracks results documents and
[`docs/records/experiments/runs.tsv`](../records/experiments/runs.tsv). Three scripts read GCS
directly via `gcloud`:

- [`scripts/bench/fetch-run.py`](../../scripts/bench/fetch-run.py) `RUN [DEST]` — downloads a run
  (default `docs/records/experiments/raw/<run>/`, git-ignored).
- [`scripts/bench/manifest.py`](../../scripts/bench/manifest.py) — regenerates
  [`docs/records/experiments/runs.tsv`](../records/experiments/runs.tsv) (`run`, `file`, bytes,
  SHA-256), skipping active VMs. Re-run after every measurement in the commit adding the results
  doc.
- [`scripts/bench/verify-raw.py`](../../scripts/bench/verify-raw.py) `[LIST]` — verifies local
  downloads under `docs/records/experiments/raw/` against GCS by SHA-256.

## Run Status, Failures & DuckDB Cross-Check

- **`status`:** `ok` (all commands exit 0), `partial` (a measured command failed and is listed in
  `failures.txt`, suite continued), or `failed` (fatal setup, `fio`, DuckDB, cross-check, or
  upload error). Missing `status` after VM termination means Spot preemption or bootstrap loss.
- **`host.txt`:** records the resolved `debian-12` boot image (`instance/image`), CPU, memory,
  disks, `ulimit -n`, and `build_source`.
- **DuckDB cross-check:** DuckDB CLI runs with `-bail` (pinned `v1.1.3` and, when
  `RIZZDB_DUCKDB_CURRENT` is set, current `v2.0.1` verified by SHA-256). Output rows are compared
  against RizzDB by [`scripts/bench/compare-results.py`](../../scripts/bench/compare-results.py)
  (exact integer/decimal text; 1e-9 relative tolerance for floats); any mismatch is fatal.
