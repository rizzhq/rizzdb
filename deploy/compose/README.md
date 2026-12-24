# Docker Compose Blueprint (`rizzdb-server` + stateless `demo-shop`)

Runs standalone `rizzdb-server` (non-root `UID 10001`, read-only rootfs, persistent `/data` and
`/backups` volumes, `/readyz` healthcheck, graceful `SIGTERM` drain) alongside a stateless
`demo-shop` web frontend connecting strictly over the PostgreSQL wire protocol (`pgwire`).

## Quick start

```bash
cd deploy/compose
cp .env.example .env
docker compose up --build
```

- Storefront UI & API: `http://127.0.0.1:8080`
- PostgreSQL wire protocol: `postgres://rizzdb:change-me-in-production@127.0.0.1:5432/rizzdb`
- Health / Readiness / Prometheus metrics: `http://127.0.0.1:9100/{healthz,readyz,metrics}`
