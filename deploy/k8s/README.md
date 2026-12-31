# Kubernetes Blueprint (`rizzdb-server` StatefulSet + stateless `demo-shop`)

Zero-sidecar Kubernetes manifests grounded in CloudNativePG's hardened Pod/SecurityContext
conventions (`runAsNonRoot`, `UID 10001`, `readOnlyRootFilesystem: true`, `capabilities.drop: ["ALL"]`,
`seccompProfile: RuntimeDefault`).

Works identically on single-node `k3s` and managed Kubernetes (GKE, EKS, AKS).

## Components

- `rizzdb-statefulset.yaml` — `rizzdb-server` `StatefulSet` with `/data` + `/backups` PVCs,
  `/readyz` startup/readiness probes, `/healthz` liveness probe, Prometheus scrape annotations,
  and 60s `terminationGracePeriodSeconds` paired with `--shutdown-drain-secs 30`.
- `rizzdb-service.yaml` — `rizzdb-rw` ClusterIP service (`5432` pgwire + `9100` metrics) and
  `rizzdb-hl` headless service.
- `rizzdb-pdb.yaml` — `PodDisruptionBudget` (`minAvailable: 1`).
- `rizzdb-backup-cronjob.yaml` — scheduled `CronJob` triggering `BACKUP TO`, offline verify, and
  GCS/S3 upload (`suspend: true` until `BACKUP_URI` is configured).
- `demo-shop-deployment.yaml` & `demo-shop-service.yaml` — multi-replica stateless `demo-shop`
  `Deployment` connecting strictly to `rizzdb-rw` via `DATABASE_URL` (read-write OLTP) and
  `READONLY_DATABASE_URL` (read-only SQL workbench) over `pgwire` and scraping
  `RIZZDB_METRICS_URL`.

## Apply

```bash
kubectl apply -k deploy/k8s/
kubectl -n rizzdb rollout status statefulset/rizzdb
kubectl -n rizzdb rollout status deployment/demo-shop
```
