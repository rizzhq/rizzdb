---
id: IS-5f01
title: "Simplify GCP benchmarking (remove Cloud Run gateway) and migrate all GCP infrastructure to rizzdb project"
status: in-progress
priority: P2
depends: []
created: 2026-12-25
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
