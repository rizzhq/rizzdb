# Measurement host on Google Cloud

The decision-grade measurement host of P2 ([plan](p2-plan.md#measurement-environment),
decision D1): a one-shot VM per run that builds a given commit, measures, uploads the results
and deletes itself.

## Project

- **Project:** `jsedlacek-nexdb-bench`, separate from the user's other projects. Its billing
  account is linked by the user.
- **APIs:** Compute, Storage, Logging, Secret Manager.
- **Region:** `us-central1`, the cheapest; the data is synthetic.
- **Results bucket:** `gs://jsedlacek-nexdb-bench-results`. Uniform access and public access
  prevention are on. Each run's results are under `runs/<run-id>/`:
  - `host.txt`: machine, CPU, kernel, disks, build time;
  - `fio-*.json`: the raw fdatasync rate per disk;
  - the suite's outputs;
  - `run.log`;
  - `status`.
- **Service account:** the project's default Compute Engine account, which has Editor on this
  project only. The VM gets the `cloud-platform` scope, which lets it delete itself.
- **Secret `github-nexdb-read`:** a fine-grained GitHub token, read-only for `Contents` on
  `jsedlacek/nexdb` only, created by the user. The default account has `secretAccessor` on this
  secret alone.
- **Tooling:** the agent drives the project through the gcloud MCP tool. That tool cannot create
  service accounts, change IAM, link billing or create keys, so those steps are the user's.

## Machine

- **Regular runs:** `c3-standard-4-lssd` as a Spot VM: 4 vCPU, 16 GB, one 375 GB Titanium local
  NVMe SSD. It costs about $0.08–0.09/h, so a run is about $0.10–0.30.
- **Comparison disk:** a 100 GB `pd-balanced` volume (device name `nexdb-pd`), deleted with the
  VM. It stands for network block storage.
- **Safety net:** `--max-run-duration=4h` with `--instance-termination-action=DELETE`. A lost
  run cannot leave a VM running.
- **Larger machines** (scaling tests in Phases 20 and 27) are discussed with the user before any
  run. ARM is not needed (2026-11-14).

## Gateway: how sessions run measurements

Sessions reach GCP only through the gateway, so neither gcloud nor its MCP tool is needed and
nothing has to be approved.

- **Service:** `https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app`, the Cloud Run service
  `nexdb-bench-gw`. Its source is `scripts/bench/gateway/`; it is deployed with Cloud Build from
  `cloudbuild.yaml.tmpl`.
- **Key:** each request carries the header `X-Bench-Key`. The key is held in two places: the
  secret `bench-gw-key`, which the gateway reads, and the network secret of the Claude
  environment **`nexdb`**, which its proxy injects into every request to the host. Sessions
  never see the key. Run sessions on the `nexdb` environment; the Default environment has no
  key.
- **Limits enforced by the gateway:**
  - machines from `BENCH_MACHINES` only (`c3-standard-4-lssd`);
  - at most 1 VM at a time;
  - at most 12 launches a day;
  - at most 4 h per run;
  - one project and one bucket;
  - no deletes.
- **Endpoints:**

  | Request | Does |
  | --- | --- |
  | `GET /runs` | Lists active VMs, the run ids so far and the limits |
  | `POST /runs` with `{"run", "commit" (40 hex, pushed to GitHub), "suite"}` | Launches a VM; returns 202 |
  | `GET /runs/<run>` | Returns the VM state, `status` (`ok`, `failed` or missing while running) and the file list |
  | `GET /runs/<run>/files/<name>` | Returns one result file |
  | `GET /runs/<run>/serial` | Returns the serial console while the VM runs |

- **What the VM runs:** it clones the commit and runs that commit's own
  `scripts/bench/gce-startup.sh`. A new suite therefore only needs a commit that adds it to the
  script.

```bash
G=https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app
curl -s -X POST -H 'Content-Type: application/json' \
  -d "{\"run\":\"p18-baseline-1\",\"commit\":\"$(git rev-parse HEAD)\",\"suite\":\"smoke\"}" $G/runs
curl -s $G/runs/p18-baseline-1
```

- **Changing a limit** (for example a larger machine after the discussion with the user) means
  redeploying with a changed environment variable.

## Raw output and the run manifest

Raw output stays in the bucket (Phase 28); the repository holds the results documents and
`docs/experiments/runs.tsv` ([docs/experiments/README.md](experiments/README.md)). Three
scripts reach it through the gateway, with sequential requests and one retry:

- `scripts/bench/fetch-run.sh RUN [DEST]`: downloads one run's files (default
  `docs/experiments/raw/<run>/`, ignored by git).
- `scripts/bench/manifest.sh`: rewrites `docs/experiments/runs.tsv`, one line per file of every
  run the gateway lists (`run`, `file`, bytes, SHA-256); it writes nothing if a fetch fails.
  Re-run after every launch, in the commit that adds the results document.
- `scripts/bench/verify-raw.sh [LIST]`: compares every file under `docs/experiments/raw/` with
  the bucket's copy by SHA-256 and prints `compared`, `equal`, `different`, `absent`.

## Launch through gcloud (fallback)

The MCP tool asks for approval on every call; use this path only when the gateway is down.

`scripts/bench/gce-startup.sh` is the startup script. The job is in the instance metadata:

- `nexdb-commit`
- `nexdb-suite` (`smoke`: fio plus `commit-disk` on both disks; `commit`, Phase 20: `commit-disk`
  with and without `--preallocate` on both disks, then the e-shop closed and paced runs)
- `nexdb-run`
- `nexdb-bucket`

```bash
gcloud compute instances create nexdb-run-<run-id> --project=jsedlacek-nexdb-bench \
  --zone=us-central1-a --machine-type=c3-standard-4-lssd \
  --provisioning-model=SPOT --instance-termination-action=DELETE --max-run-duration=4h \
  --image-family=debian-12 --image-project=debian-cloud --boot-disk-size=50GB \
  --create-disk=name=nexdb-run-<run-id>-pd,device-name=nexdb-pd,size=100GB,type=pd-balanced,auto-delete=yes \
  --scopes=cloud-platform --labels=purpose=nexdb-bench \
  --metadata=nexdb-commit=<sha>,nexdb-suite=smoke,nexdb-run=<run-id>,nexdb-bucket=jsedlacek-nexdb-bench-results \
  --metadata-from-file=startup-script=scripts/bench/gce-startup.sh --async
```

Read the results with `gcloud storage cat gs://jsedlacek-nexdb-bench-results/runs/<run-id>/…`.
Spot preemption deletes the VM: the run has no `status` file and is repeated.
