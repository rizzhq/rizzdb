# Demo E-Shop Deployment

`rizzdb-demo-shop` is a 1M-product e-commerce web application (catalog search, faceted filtering,
checkout, order analytics, SQL workbench, and live monitoring) showcasing RizzDB under a realistic
mixed OLTP + analytics + search workload.

**Live demo:** <https://demo.rizzdb.com>

## Running Locally

### Standalone embedded mode (single process)

```bash
cargo run --release -p rizzdb-demo-shop -- --dir /tmp/rizzdb-demo --scale medium --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080
```

### Decoupled mode (`rizzdb-demo-shop` over PostgreSQL wire to `rizzdb-server`)

Start `rizzdb-server` separately and point the web app at it via `DATABASE_URL` (or use Docker
Compose in `deploy/`):

```bash
export RIZZDB_PASSWORD="demo-password"
cargo run --release --bin rizzdb-server -- \
  --data /tmp/rizzdb-demo-db --listen 127.0.0.1:5432 --user rizzdb --metrics-listen 127.0.0.1:9100

DATABASE_URL="postgres://rizzdb:demo-password@127.0.0.1:5432/rizzdb" \
RIZZDB_METRICS_URL="http://127.0.0.1:9100/metrics" \
cargo run --release -p rizzdb-demo-shop -- --addr 127.0.0.1:8080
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
- **Observability:** Requests emit structured JSON logs correlated with OpenTelemetry traces
  exported asynchronously to Google Cloud Trace.

## Building the Container Image

```bash
docker build -f crates/rizzdb-demo-shop/Dockerfile -t rizzdb-demo-shop:latest .
docker run --rm -p 8080:8080 rizzdb-demo-shop:latest
```
