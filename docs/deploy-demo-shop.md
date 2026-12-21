# Deploying RizzDB Demo E-shop to Google Cloud Run (Scale-to-Zero)

[`crates/rizzdb-demo-shop`](../crates/rizzdb-demo-shop) is a self-contained Rust web app over embedded `rizzdb` + `rizzdb-events`
(1M products, 20k users, 50k orders, ~125k order items, ~155k behavioral events; ~399 MiB on disk).

**Live:** <https://demo.rizzdb.com> (also <https://rizzdb-demo-shop-nayc2yyo6a-ew.a.run.app>)

The multi-stage [Dockerfile](../crates/rizzdb-demo-shop/Dockerfile) pre-seeds the database during
image build (`--seed-only --scale 1m`), so:
- **Cost when idle:** \$0/month (`--min-instances=0`, no persistent disk); while in use, the
  instance is billed for its whole lifetime, including up to ~15 idle minutes before it scales to
  zero (instance-based billing, see [Observability](#observability))
- **Cold start:** ~4 s on Cloud Run gen2 (pre-seeded `.run`/`.idx`/`.fts` files open directly)
- **Single-writer safety:** `--max-instances=1` (embedded RizzDB opens the directory read-write)
- **Demo resets cleanly** whenever Cloud Run scales back to 0 after inactivity, and at every deploy.

## Local run

```bash
cargo run --release -p rizzdb-demo-shop -- --dir /tmp/rizzdb-demo --scale medium --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080
```

Or the image itself: `docker build -f crates/rizzdb-demo-shop/Dockerfile -t rizzdb-demo-shop .`
and `docker run --rm -p 8080:8080 rizzdb-demo-shop`.

## Continuous deployment (GitHub Actions)

The workflow `Deploy demo` ([`.github/workflows/deploy-demo.yml`](../.github/workflows/deploy-demo.yml))
deploys every commit of `main` that passed `CI`:

1. It is started by `workflow_run` when a `CI` run of a push to `main` succeeds (CI runs only on
   code changes, so a docs-only push does not deploy), or by hand:
   `gh workflow run deploy-demo.yml`. A commit that is no longer the head of `main` is skipped.
2. It compiles the two binaries on the runner (`rust-cache`, with the workspace crates: files
   unchanged since the cached build's commit are dated back, so only the crates that changed
   recompile), builds the image around them (`--build-arg BINS=prebuilt`; seeding and the web
   assets in the image, Docker layer cache in the GitHub Actions cache), runs it and checks
   `/api/health` and `/` before anything reaches GCP. The runtime image is Debian trixie, whose
   glibc is not older than the runner's.
3. It pushes `europe-west1-docker.pkg.dev/jsedlacek-nexdb-bench/rizzdb-demo/rizzdb-demo-shop:<commit>`
   and deploys it with `gcloud run deploy` (the revision is labelled with the commit), then checks
   `/api/health` on the live URL. The run shows the URL as the `demo` environment.

### Measuring the deployed demo ([MS-0006](milestones/0006-demo-fast-and-robust.md)'s protocol)

The same workflow started by hand with `measure` deploys nothing: it runs
`scripts/demo-measure.py run --target cloudrun` on the runner and measures the live service by
[MS-0006](milestones/0006-demo-fast-and-robust.md)'s protocol (each fresh start is a new revision; about an hour for E1–E5). It uses the
deploy's identity (which may update the service) and its concurrency group (no deploy replaces
the service meanwhile). The tables are in the run's summary; the readings are the artifact
`demo-measure-<run id>`:

```bash
gh api -X POST repos/rizzhq/rizzdb/actions/workflows/deploy-demo.yml/dispatches -f ref=main -F 'inputs[measure]=true'
gh api -X POST repos/rizzhq/rizzdb/actions/workflows/deploy-demo.yml/dispatches -f ref=main -F 'inputs[measure]=true' -f 'inputs[only]=E3,E4'
gh api 'repos/rizzhq/rizzdb/actions/artifacts?name=demo-measure-<run id>'   # then .../artifacts/<id>/zip
```

`scripts/demo-measure.py report demo-measure.json --before <earlier>.json` compares two runs.
The quick check of a change before it is pushed is the same protocol against a local build in
the session (`--target local --drop-caches --cpus 1`, a seeded `--dir`): a development signal,
not the criteria's figure.

### GCP resources

All in the project `jsedlacek-nexdb-bench` (shared with the [bench host](bench-gcp.md)), region
`europe-west1`:

| Resource | Purpose |
| --- | --- |
| Artifact Registry `rizzdb-demo` (Docker) | Images; cleanup keeps the 5 newest and deletes the rest after 7 days |
| Cloud Run service `rizzdb-demo-shop` | The demo; 1 vCPU, 512 MiB, 0–1 instances, gen2, instance-based billing, public (`allUsers` invoker) |
| Service account `rizzdb-demo-run` | Runtime identity of the service; holds only `telemetry.tracesWriter` on the project (span export, see [Observability](#observability)) |
| Service account `rizzdb-demo-deploy` | Used by the workflow: `artifactregistry.writer` on `rizzdb-demo`, `run.developer` on the service `rizzdb-demo-shop` only, `iam.serviceAccountUser` on `rizzdb-demo-run` only |
| WIF provider `rizzdb-demo` (pool `github`) | Admits only [`deploy-demo.yml`](../.github/workflows/deploy-demo.yml) on `refs/heads/main` of this repository (by id), started by `workflow_run` or `workflow_dispatch`; only that workflow may impersonate `rizzdb-demo-deploy`. No key is stored in GitHub |

### One-time setup (project owner)

The agent's gcloud tool cannot create service accounts or change IAM, so these steps are the
owner's (Cloud Shell, or a local gcloud logged in as the owner). The Artifact Registry repository
and the service (first deployed with a placeholder image) already exist.

```bash
P=jsedlacek-nexdb-bench
R=europe-west1
DEPLOY="rizzdb-demo-deploy@${P}.iam.gserviceaccount.com"
RUN="rizzdb-demo-run@${P}.iam.gserviceaccount.com"
WF="rizzhq/rizzdb/.github/workflows/deploy-demo.yml@refs/heads/main"

gcloud iam service-accounts create rizzdb-demo-run --project="$P" \
  --display-name="RizzDB demo shop runtime (no roles)"
gcloud iam service-accounts create rizzdb-demo-deploy --project="$P" \
  --display-name="RizzDB demo shop deploy (GitHub Actions)"

gcloud artifacts repositories add-iam-policy-binding rizzdb-demo --project="$P" --location="$R" \
  --member="serviceAccount:${DEPLOY}" --role=roles/artifactregistry.writer
gcloud run services add-iam-policy-binding rizzdb-demo-shop --project="$P" --region="$R" \
  --member="serviceAccount:${DEPLOY}" --role=roles/run.developer
gcloud iam service-accounts add-iam-policy-binding "$RUN" --project="$P" \
  --member="serviceAccount:${DEPLOY}" --role=roles/iam.serviceAccountUser

gcloud iam workload-identity-pools providers create-oidc rizzdb-demo --project="$P" \
  --location=global --workload-identity-pool=github \
  --issuer-uri=https://token.actions.githubusercontent.com \
  --attribute-mapping="google.subject=assertion.sub,attribute.repository=assertion.repository,attribute.repository_id=assertion.repository_id,attribute.workflow_ref=assertion.workflow_ref" \
  --attribute-condition="assertion.repository_id=='1441220809' && assertion.repository_owner_id=='351492939' && assertion.ref=='refs/heads/main' && assertion.workflow_ref=='${WF}' && assertion.event_name in ['workflow_run', 'workflow_dispatch']"
gcloud iam service-accounts add-iam-policy-binding "$DEPLOY" --project="$P" \
  --role=roles/iam.workloadIdentityUser \
  --member="principalSet://iam.googleapis.com/projects/835638806236/locations/global/workloadIdentityPools/github/attribute.workflow_ref/${WF}"

# Tracing: the runtime identity may write spans to the Telemetry API (nothing else).
gcloud projects add-iam-policy-binding "$P" \
  --member="serviceAccount:${RUN}" --role=roles/telemetry.tracesWriter --condition=None

# Public demo: anyone may call the service.
gcloud run services add-iam-policy-binding rizzdb-demo-shop --project="$P" --region="$R" \
  --member=allUsers --role=roles/run.invoker
```

Then start the first deploy: `gh workflow run deploy-demo.yml` (or Actions → Deploy demo → Run
workflow).

## Observability

The service traces every `/api/*` request with OpenTelemetry
([`otel.rs`](../crates/rizzdb-demo-shop/src/otel.rs)). It uses no OpenTelemetry SDK; it sends with
`ureq` (rustls) over a kept-alive connection. The root certificates are compiled in
(`webpki-roots`), so the runtime image installs no packages (no `ca-certificates`, no `curl`). The workflow sets the
configuration: `OTEL_SERVICE_NAME`, `OTEL_EXPORTER_OTLP_ENDPOINT=https://telemetry.googleapis.com`
and `GCP_PROJECT`.

- **Cloud Run itself** creates a span for each incoming request and passes the trace on in
  `traceparent` / `X-Cloud-Trace-Context`. The app continues that trace.
- **The app** sends a server span plus one child span per RizzDB operation (`rizzdb.sql`,
  `rizzdb.facets`, ...: statement, plan, rows, `rows_fetched`; start and duration as measured;
  the operation's profile as `db.rizzdb.count.<counter>` and
  `db.rizzdb.phase_ms.<phase>`, and for an operation of 50 ms or more a child span per phase of
  1 ms or more, `rizzdb.phase.<name>`, laid out one after another: where the time went, not
  when) as OTLP/HTTP JSON to the Telemetry
  API. The spans carry the resource attribute `gcp.project_id`. The token comes from the metadata
  server, for the service account `rizzdb-demo-run`, which needs `roles/telemetry.tracesWriter`. The
  APIs `telemetry.googleapis.com` and `cloudtrace.googleapis.com` must be enabled. Without Cloud
  Trace, the Telemetry API discards spans.
- **The export runs in the background, after the response.** Requests go into a bounded queue
  (1024; when full, spans are dropped rather than block a request), and one thread sends them in
  batches of up to 64 over a kept-alive connection. A request does not wait for it; the Telemetry
  API takes ~100 ms per call (almost all of it the API's response time).
- **That needs instance-based billing** (`--no-cpu-throttling`, set by the workflow). With
  request-based billing, Cloud Run throttles the CPU once a response is sent, so the exporter's
  connections time out. Instance-based billing bills the instance for
  its whole lifetime, also while it idles after the last request (up to ~15 minutes before it scales
  to zero); with `--min-instances=0` it still costs nothing while nobody uses the demo.
  Cloudflare Containers would avoid this trade-off (CPU stays available between requests, idle CPU
  is not billed); evaluated, not adopted.
- **Logs:** each API request writes one structured JSON line with `httpRequest`, the RizzDB
  queries, and `logging.googleapis.com/trace` / `spanId`, so Logs Explorer shows it under its trace.
  A failed export writes a `WARNING` line with `otel_export` (`error`: the transport error or the
  HTTP status and the API's error body; `token_ms`, `http_ms`, `retried`), at most once a minute
  with the number of failures since the last one.

Check the export:

```bash
gcloud logging read 'resource.type=cloud_run_revision AND resource.labels.service_name=rizzdb-demo-shop AND jsonPayload.otel_export:*' \
  --project=jsedlacek-nexdb-bench --limit=5 --freshness=1h --format='value(timestamp,jsonPayload.otel_export.error)'
```

Traces: Cloud Console → Trace explorer, filter `service.name = rizzdb-demo-shop`.

## Custom domain

`demo.rizzdb.com` is a Cloud Run domain mapping (`gcloud beta run domain-mappings`, region
`europe-west1`) of the service `rizzdb-demo-shop`:

- `rizzdb.com` is verified in Google Search Console for the owner's account (TXT
  `google-site-verification=…` at the apex in Cloudflare); only a verified owner may create or read
  the mapping, so the agent's gcloud tool cannot.
- Cloudflare DNS: `demo` CNAME `ghs.googlehosted.com`, **DNS only** (not proxied). Google issues
  and renews the certificate itself and must reach the service directly; proxying would break it.
- The certificate takes from minutes to hours after the mapping is created; until then HTTPS fails
  and the console reports the mapping as not ready.

## Manual deploy (fallback)

Without GitHub Actions, as the project owner, from the repository root:

```bash
P=jsedlacek-nexdb-bench
IMAGE="europe-west1-docker.pkg.dev/${P}/rizzdb-demo/rizzdb-demo-shop:manual-$(git rev-parse --short HEAD)"
gcloud builds submit --project="$P" --config=- . <<EOF
steps:
  - name: 'gcr.io/cloud-builders/docker'
    args: ['build', '-f', 'crates/rizzdb-demo-shop/Dockerfile', '-t', '${IMAGE}', '.']
images: ['${IMAGE}']
EOF
gcloud run deploy rizzdb-demo-shop --project="$P" --region=europe-west1 --image="$IMAGE" \
  --service-account="rizzdb-demo-run@${P}.iam.gserviceaccount.com" \
  --port=8080 --cpu=1 --memory=512Mi --min-instances=0 --max-instances=1 --concurrency=80 \
  --no-cpu-throttling --execution-environment=gen2
```
