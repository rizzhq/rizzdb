---
id: ISS-c30j
title: "Deploy production hosted rizzdb-server and stateless demo-shop on GCP"
status: done
priority: P1
milestone: MS-0024
depends: [ISS-gax7, ISS-g798]
created: 2026-12-11
closed: 2026-12-24
---

# ISS-c30j — Deploy production hosted rizzdb-server and stateless demo-shop on GCP

## Goal

Deploy the decoupled e-shop demo onto GCP as RizzDB's live hosted-server reference blueprint
(subject to user approval of GCP spend and sizing per [development-process.md](../development-process.md)):

- **Live Always Free deployment (~$0/mo, user-approved architecture):** Stateless `demo-shop` on
  Cloud Run (`us-east1`, Direct VPC Egress `$0/mo`) talking strictly over `pgwire` (TLS +
  `SCRAM-SHA-256-PLUS`) to a standalone `rizzdb-server` running on an Always Free `e2-micro`
  Container-Optimized OS VM (`us-east1-b`, `30 GB pd-standard`, `--no-address` = zero public IPv4,
  Private Google Access for Artifact Registry pulls & GCS backup/bootstrap);
- **Managed Kubernetes portability check:** Deferred by user decision to `MS-0025` (where
  multi-node replication/HA makes live GKE StatefulSet/failover testing materially meaningful;
  single-node `deploy/k8s/` manifests remain validated and ready);
- **Live drills:** End-to-end verification under load (cold bootstrap from GCS, storefront
  search/facets, ACID `SELECT ... FOR UPDATE` checkout, admin HTAP dashboard, OTel `/metrics`
  scrape over internal VPC, and concurrent `pgwire` pool load).

## Outcome

Provisioned and verified the live decoupled hosted-server demo in GCP project
`jsedlacek-nexdb-bench` (`us-east1`, Always Free tier):

- **Artifact Registry images (built via Cloud Build, non-root UID 10001, digest-pinned `debian:trixie-slim`):**
  - `europe-west1-docker.pkg.dev/jsedlacek-nexdb-bench/rizzdb-demo/rizzdb-server:ms0024`
  - `europe-west1-docker.pkg.dev/jsedlacek-nexdb-bench/rizzdb-demo/rizzdb-demo-shop-pgwire:ms0024`
- **GCS backup/bootstrap bucket:** `gs://jsedlacek-nexdb-bench-rizzdb-backups` (`us-east1`, uniform
  bucket-level access), seeded with verified `demo-medium.tar.gz` (10,000 products, 40,000 orders,
  99,953 order items, `rizzdb-server verify` clean with `0` torn tail / `0` orphan files).
- **Standalone DB VM (`rizzdb-demo-db`, `us-east1-b`, `e2-micro`, `30 GB pd-standard`, `cos-stable`, `--no-address`):**
  - Zero public IPv4; Private Google Access enabled on `us-east1` `default` subnet; COS `iptables`
    permits `5432`/`9100` exclusively from internal VPC `10.128.0.0/9`.
  - Cold-bootstrapped from GCS on first boot (`0.8 s`), generated RSA-2048 SHA-256 TLS cert
    (RFC 5929 `SCRAM-SHA-256-PLUS` compatible), started `rizzdb-server` with `--read-only` rootfs,
    `--require-tls`, `--auth-method scram`, `--max-connections 64`, `--query-memory-limit-mb 256`,
    `--statement-timeout-secs 30`, `--shutdown-drain-secs 15` on `10.142.0.2:5432` (metrics `:9100`).
- **Stateless Cloud Run web service (`rizzdb-demo-shop-pgwire`, `us-east1`):**
  - URL: `https://rizzdb-demo-shop-pgwire-nayc2yyo6a-ue.a.run.app` (public invoker approved by user).
  - Connected via Direct VPC Egress (`--network=default --subnet=default --vpc-egress=private-ranges-only`)
    with `DATABASE_URL=postgres://rizzdb:***@10.142.0.2:5432/rizzdb?sslmode=require` and
    `RIZZDB_METRICS_URL=http://10.142.0.2:9100/metrics`.
- **Live end-to-end verification:**
  - `GET /readyz` (`200`), `GET /app.js` (135 KB), `GET /styles.css` (76 KB), `GET /api/health`
    (`mode: "pgwire"`), `GET /api/categories` (8), `GET /api/products?q=pro&limit=5` (total=1882),
    `GET /api/analytics` (HTAP SQL over 100k items in 155 ms), `GET /api/otel/summary` (`error_spans: 0`),
    `POST /api/sql` (`SELECT COUNT(*) FROM products` -> `10000` in 4.2 ms).
  - ACID checkout (`POST /api/checkout` -> `order_id=40001`, `status=paid`, stock decremented
    `62 -> 61`).
  - 16 concurrent `/api/products` requests over `pgwire` pool: 16/16 `200 OK` (`p50=613ms`, `p95=667ms`
    including cross-region HTTPS).
