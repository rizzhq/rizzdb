# Demo E-Shop Deployment

`rizzdb-demo-shop` is an e-commerce web application (catalog search, faceted filtering, checkout,
order analytics, SQL workbench, and live monitoring) showcasing RizzDB under a realistic mixed
OLTP + analytics + search workload over the PostgreSQL wire protocol.

**Live demo:** <https://demo.rizzdb.com>

## Running Locally

Seed a local data directory, start `rizzdb-server`, and point the stateless web app at it via
`DATABASE_URL` (or use Docker Compose in [`deploy/compose/`](../../../deploy/compose/docker-compose.yml)):

```bash
# 1. Seed a dataset (small | medium | large | xl)
cargo run --release -p rizzdb-demo-shop -- \
  --seed-only --dir /tmp/rizzdb-demo-db --scale medium

# 2. Start standalone rizzdb-server
export RIZZDB_PASSWORD="demo-password"
cargo run --release --bin rizzdb-server -- \
  --data /tmp/rizzdb-demo-db --listen 127.0.0.1:5432 --user rizzdb --metrics-listen 127.0.0.1:9100

# 3. Build frontend assets and run the stateless web tier
(cd demo/web && npm ci && npm run build)
DATABASE_URL="postgres://rizzdb:demo-password@127.0.0.1:5432/rizzdb?sslmode=disable" \
RIZZDB_METRICS_URL="http://127.0.0.1:9100/metrics" \
cargo run --release -p rizzdb-demo-shop -- --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080
```

## Live Cloud Architecture (`demo.rizzdb.com`)

The production demo runs decoupled on Google Cloud (`us-east1`):

- **Database tier (`rizzdb-demo-db`):** Standalone `rizzdb-server` running on a GCE VM with TLS +
  SCRAM authentication, Prometheus metrics on port `9100`, and persistent disk storage.
- **Web tier (`rizzdb-demo-shop-pgwire`):** Stateless Cloud Run service serving the Preact UI and
  REST API, connecting to `rizzdb-demo-db` over Direct VPC Egress using the PostgreSQL v3.0 wire
  protocol.
- **Continuous deployment:** [`.github/workflows/deploy-demo.yml`](../../../.github/workflows/deploy-demo.yml)
  automatically builds, smoke-tests, and deploys the web tier after every passing `CI` run on
  `main`, preserving service-level `DATABASE_URL`, `RIZZDB_METRICS_URL`, and VPC configuration.

## Building the Container Image

```bash
docker build -f demo/shop/Dockerfile -t rizzdb-demo-shop:latest .
docker run --rm -p 8080:8080 -e DATABASE_URL="postgres://..." rizzdb-demo-shop:latest
```
