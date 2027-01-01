# Demo E-Shop Deployment

`rizzdb-demo-shop` is an e-commerce web application (catalog search, faceted filtering, checkout,
order analytics, SQL workbench, and live monitoring) showcasing RizzDB under a realistic mixed
OLTP + analytics + search workload over the PostgreSQL wire protocol.

**Live demo:** <https://demo.rizzdb.com>

## Running Locally

Seed a local data directory, start `rizzdb-server`, and point the stateless web app at it via
`DATABASE_URL` (or use Docker Compose in [`deploy/compose/`](../../../deploy/compose/docker-compose.yml)):

```bash
# 1. Seed a dataset (tiny=100, small=1k, medium=10k, large=50k, xl/1m=1M, xxl/2.5m=2.5M, 10m=10M products)
cargo run --release -p rizzdb-demo-shop -- \
  --seed-only --dir /tmp/rizzdb-demo-db --scale medium

# 2. Start standalone rizzdb-server (with a dedicated read-only principal for /api/sql)
export RIZZDB_PASSWORD="demo-password"
export RIZZDB_READONLY_PASSWORD="demo-readonly-password"
cargo run --release --bin rizzdb-server -- \
  --data /tmp/rizzdb-demo-db --listen 127.0.0.1:5432 \
  --user rizzdb --readonly-user rizz_ro --metrics-listen 127.0.0.1:9100

# 3. Build frontend assets and run the stateless web tier
(cd demo/web && npm ci && npm run build)
DATABASE_URL="postgres://rizzdb:demo-password@127.0.0.1:5432/rizzdb?sslmode=disable" \
READONLY_DATABASE_URL="postgres://rizz_ro:demo-readonly-password@127.0.0.1:5432/rizzdb?sslmode=disable" \
RIZZDB_METRICS_URL="http://127.0.0.1:9100/metrics" \
cargo run --release -p rizzdb-demo-shop -- --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080
```

## Decoupled Deployment Architecture

The live demo (`demo.rizzdb.com`) runs as two decoupled tiers connected strictly over the
PostgreSQL v3.0 wire protocol:

- **Database tier:** Standalone `rizzdb-server` with TLS + `SCRAM-SHA-256` authentication
  (primary read-write user plus an engine-enforced `--readonly-user` principal), Prometheus metrics
  on port `9100`, and persistent disk storage.
- **Web tier:** Stateless container serving the Preact UI and REST API, configured via
  `DATABASE_URL` (storefront OLTP), `READONLY_DATABASE_URL` (public `/api/sql` workbench), and
  `RIZZDB_METRICS_URL`.

Generic Docker Compose and Kubernetes templates live under [`deploy/`](../../../deploy/).

## Building the Container Image

```bash
docker build -f demo/shop/Dockerfile -t rizzdb-demo-shop:latest .
docker run --rm -p 8080:8080 \
  -e DATABASE_URL="postgres://..." \
  -e READONLY_DATABASE_URL="postgres://..." \
  rizzdb-demo-shop:latest
```
