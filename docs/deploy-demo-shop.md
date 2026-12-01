# Deploying RizzDB Demo E-shop to Google Cloud Run (Scale-to-Zero)

`crates/rizzdb-demo-shop` is a self-contained Rust web app over embedded `rizzdb` + `rizzdb-events`
(10k products, 10k users, 40k orders, ~100k order items, ~86k behavioral events; ~16 MiB on disk).

The multi-stage [Dockerfile](../crates/rizzdb-demo-shop/Dockerfile) pre-seeds the database during
image build (`--seed-only --scale medium`), so:
- **Cost when idle:** \$0/month (`--min-instances=0`, no persistent disk)
- **Cold start:** ~1–2 s
- **Single-writer safety:** `--max-instances=1` (embedded RizzDB opens the directory read-write)
- **Demo resets cleanly** whenever Cloud Run scales back to 0 after inactivity.

## Local run

```bash
cargo run --release -p rizzdb-demo-shop -- --dir /tmp/rizzdb-demo --scale medium --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080
```

## Deploy to Google Cloud Run

Pick your GCP project ID (e.g. existing `jsedlacek-nexdb-bench`, or a newly created
`jsedlacek-rizzdb` project):

```bash
export GCP_PROJECT="jsedlacek-nexdb-bench"   # or your new project ID
export GCP_REGION="europe-west1"
export SERVICE="rizzdb-demo-shop"
export IMAGE="gcr.io/${GCP_PROJECT}/${SERVICE}:latest"

# 1. Enable required APIs (once per project)
gcloud services enable run.googleapis.com cloudbuild.googleapis.com --project "${GCP_PROJECT}"

# 2. Build image remotely via Cloud Build (uses crates/rizzdb-demo-shop/Dockerfile)
gcloud builds submit \
  --project "${GCP_PROJECT}" \
  --config - \
  . <<EOF
steps:
  - name: 'gcr.io/cloud-builders/docker'
    args: ['build', '-f', 'crates/rizzdb-demo-shop/Dockerfile', '-t', '${IMAGE}', '.']
images: ['${IMAGE}']
EOF

# 3. Deploy to Cloud Run with scale-to-zero and single writer instance
gcloud run deploy "${SERVICE}" \
  --project "${GCP_PROJECT}" \
  --region "${GCP_REGION}" \
  --image "${IMAGE}" \
  --platform managed \
  --allow-unauthenticated \
  --port 8080 \
  --cpu 1 \
  --memory 512Mi \
  --min-instances 0 \
  --max-instances 1 \
  --concurrency 80
```

Cloud Run will output the public HTTPS URL (e.g. `https://rizzdb-demo-shop-xxxxx-ew.a.run.app`).
