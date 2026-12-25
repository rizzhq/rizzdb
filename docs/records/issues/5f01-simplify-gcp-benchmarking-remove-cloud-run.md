---
id: IS-5f01
title: "Simplify GCP benchmarking (remove Cloud Run gateway) and migrate all GCP infrastructure to rizzdb project"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-5f01 — Simplify GCP benchmarking (remove Cloud Run gateway) and migrate all GCP infrastructure to rizzdb project

## Goal

Remove the Cloud Run bench gateway (`nexdb-bench-gw`), eliminate all legacy `nexdb` identifiers
and benchmark secrets, simplify `docs/project/bench-gcp.md`, and migrate all GCP infrastructure
(both benchmarking and the live Demo E-shop `demo.rizzdb.com`) from `jsedlacek-nexdb-bench` into
the `rizzdb` GCP project:

- **Direct Actions + GCE Spot VM + GCS benchmarking:** `.github/workflows/bench.yml` authenticates
  via Workload Identity Federation (`rizzdb-bench-ci@rizzdb.iam.gserviceaccount.com`), uploads
  CI-prebuilt binaries directly to `gs://rizzdb-bench-results/bins/<commit>/`, launches a
  `c3-standard-4-lssd` Spot VM (`rizzdb-run-<run>`, `--max-run-duration=4h`,
  `--instance-termination-action=DELETE`, `auto-delete=yes`), streams its serial console, and
  deletes it under `if: always()` on cancel/failure (conditional IAM restricted to
  `zones/us-central1-a/instances/rizzdb-run-*`). Zero Cloud Run gateway, zero secrets (`rizzhq/rizzdb`
  is public), and direct GCS reads in `fetch-run.py`, `manifest.py`, and `verify-raw.py`.
- **Demo E-shop migration:** `rizzdb-demo-db` (`e2-micro`, `us-east1-b`, Private Google Access,
  Secret Manager DB password), `rizzdb-demo-shop-pgwire` (`us-east1` Cloud Run, Direct VPC Egress,
  Secret Manager `DATABASE_URL`), Artifact Registry `us-east1/.../rizzdb-demo`, `gs://rizzdb-demo-backups`,
  and WIF `rizzdb-demo` in project `rizzdb`, followed by `demo.rizzdb.com` domain cutover and
  retirement of `jsedlacek-nexdb-bench`.
- **Spend & stuck-VM guardrails:** 4-layer VM lifetime protection + monthly budget alert
  (`350 CZK` at 50 % / 75 % / 100 %) on project `rizzdb`.

## References

- `n/a` (GCP infrastructure migration, CI workflows, and benchmark tooling simplification).

## Outcome

Removed the Cloud Run bench gateway (`nexdb-bench-gw`), renamed all live `nexdb` bench
identifiers to `rizzdb`, simplified [`docs/project/bench-gcp.md`](../../project/bench-gcp.md),
and migrated all GCP infrastructure (benchmarking + live Demo E-shop `demo.rizzdb.com`) from
`jsedlacek-nexdb-bench` into GCP project `rizzdb` (`835446429693`):

- **Direct Actions + GCE Spot VM + GCS benchmarking:**
  - Deleted `scripts/bench/gateway/`, `scripts/bench/benchgw.py`, `scripts/bench/gce-startup.sh`,
    `scripts/tests/gateway_test.py`, `scripts/tests/fake_gateway.py`, and
    `scripts/tests/gce_startup_shim_test.py` (net −1,275 lines).
  - Added [`scripts/bench/benchgcs.py`](../../../scripts/bench/benchgcs.py) and switched
    [`scripts/bench/stage-bins.py`](../../../scripts/bench/stage-bins.py),
    [`scripts/bench/gh-run.py`](../../../scripts/bench/gh-run.py),
    [`scripts/bench/fetch-run.py`](../../../scripts/bench/fetch-run.py),
    [`scripts/bench/manifest.py`](../../../scripts/bench/manifest.py), and
    [`scripts/bench/verify-raw.py`](../../../scripts/bench/verify-raw.py) to direct `gcloud`
    GCS/GCE calls against `gs://rizzdb-bench-results` (also resolving the cloud devbox HTTP 401
    issue logged in `docs/project/suggestions.md`).
  - Renamed all active VM/metadata/disk/path identifiers in `gce_startup.py` and test fixtures
    from `nexdb` to `rizzdb`, and simplified `clone_repo()` to direct public git clone (zero
    benchmark secrets).
  - Provisioned WIF `rizzdb-bench` -> `rizzdb-bench-ci@rizzdb.iam.gserviceaccount.com` (custom
    role `rizzdbBenchCi`, conditional `rizzdbBenchVmDeleter` restricted to `rizzdb-run-*`,
    conditional `bins/` objectAdmin) and `rizzdb-bench-vm@rizzdb.iam.gserviceaccount.com`
    (conditional `runs/` objectAdmin + conditional self-delete), plus `if: always()` VM cleanup in
    [`.github/workflows/bench.yml`](../../../.github/workflows/bench.yml) and a `350 CZK` monthly
    budget alert (50 % / 75 % / 100 %) on project `rizzdb`.
- **Demo E-shop migration & old project retirement:**
  - Provisioned `gs://rizzdb-demo-backups` (synced `166 MiB`), `gs://rizzdb-bench-results`
    (synced `111 MiB` / 122 historical runs), Artifact Registry `us-east1/.../rizzdb-demo`
    (same region as Cloud Run and VM), reserved static internal IP `10.142.0.2`, Secret Manager
    secrets (`rizzdb-demo-db-password`, `rizzdb-demo-database-url`), WIF `rizzdb-demo`,
    `rizzdb-demo-db` VM (`e2-micro`, `us-east1-b`), and `rizzdb-demo-shop-pgwire` Cloud Run.
  - Verified live end-to-end runs in `rizzdb`: `Deploy demo` (`51852614087`, 3m58s, 1M products
    over `pgwire` TLS+SCRAM) and `Bench` `smoke` (`51852617024`, `status: ok`, VM self-deleted).
  - Transferred `demo.rizzdb.com` domain mapping to `rizzdb`, verified live HTTPS serving, and
    deleted the retired `jsedlacek-nexdb-bench` project.
- **Verification:** `scripts/check-scripts.py` (all 30 Python test suites + `ruff` + YAML checks),
  `scripts/records.py check`, `scripts/bench/fetch-run.py --runs` live check, and both live GitHub
  Actions workflows passed.
