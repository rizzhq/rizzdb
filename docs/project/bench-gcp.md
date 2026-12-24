# Measurement host on Google Cloud

The decision-grade measurement host of P2 ([plan](../records/archive/p2-plan.md#measurement-environment),
decision D1): a one-shot VM per run that builds a given commit, measures, uploads the results
and deletes itself.

## Project

The GCP resources below were created before the project was renamed and keep the name
`nexdb` (project, bucket, service, secret, labels, metadata keys, VM paths).

- **Also hosts** the Demo E-shop (Cloud Run `rizzdb-demo-shop` in `europe-west1`, Artifact
  Registry `rizzdb-demo`, service accounts `rizzdb-demo-*`, WIF provider `rizzdb-demo`):
  [Demo E-shop Deployment](../user/guides/demo-shop.md).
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
  `rizzhq/rizzdb` only, created by the user. The default account has `secretAccessor` on this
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
- **Larger machines** (scaling tests) are discussed with the user before any run; ARM is not used.

## Spend limits

- **Host:** GCE `c3-standard-4-lssd` Spot (4 vCPU, 16 GB, local NVMe, `pd-balanced`) through
  the gateway below, one VM at a time. Larger machines require explicit user approval.
- **Standing spend limits:** ≤ ≈ $5 per launch; stop and ask before passing 75 % of an active
  budget window (≈ $15 for the next wave of work).

## Gateway: how sessions run measurements

Sessions reach GCP only through the gateway, so neither gcloud nor its MCP tool is needed and
nothing has to be approved.

- **Service:** `https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app`, the Cloud Run service
  `nexdb-bench-gw`. Its source is [`scripts/bench/gateway/`](../../scripts/bench/gateway/); it is deployed with Cloud Build from
  `cloudbuild.yaml`, which reads the sources of a pushed commit from GitHub: `gcloud builds
  submit --no-source --config=cloudbuild.yaml --substitutions=_COMMIT=<40 hex>` (the one step
  that needs the gcloud MCP tool).
- **Key / launching from cloud sessions:** each direct HTTP request to the gateway carries the
  header `X-Bench-Key` (read from secret `bench-gw-key`). In cloud sessions where saved network
  secrets inject `Authorization: Bearer` instead of `X-Bench-Key` (causing HTTP 401 on direct
  `curl`), launch measurements via GitHub Actions instead:
  `gh workflow run bench.yml -f suite=<suite>` (authenticates via WIF and uploads all artifacts
  for `gh run download <id>`).
- **Limits enforced by the gateway:**
  - machines from `BENCH_MACHINES` only (`c3-standard-4-lssd`);
  - at most 1 VM at a time;
  - at most 16 launches a day (`BENCH_MAX_PER_DAY`);
  - at most 4 h per run;
  - one project and one bucket;
  - no deletes;
  - the Cloud Run job: at most 20 launches a day, 60 tasks, one execution at a time, sources
    of at most 256 KiB.
- **Endpoints:**

  | Request | Does |
  | --- | --- |
  | `GET /runs` | Lists active VMs, the run ids so far and the limits |
  | `POST /runs` with `{"run", "commit" (40 hex, pushed to GitHub), "suite"}` | Launches a VM; returns 202 |
  | `GET /runs/<run>` | Returns the VM state, `status` (`ok`, `partial`, `failed`, or missing while running; the first three are final) and the file list |
  | `GET /runs/<run>/files/<name>` | Returns one result file |
  | `GET /runs/<run>/serial` | Returns the serial console while the VM runs |
  | `POST /jobs` with `{"run", "commit", "src" (base64 tar.gz of the job's sources), "tasks"}` | Builds, deploys and executes the Cloud Run job (below); returns 202 |
  | `GET /jobs/<run>` | Returns the build status, the execution's task counts, `done` and the result lines |

- **What the VM runs:** it clones the commit and runs that commit's own
  [`scripts/bench/gce-startup.sh`](../../scripts/bench/gce-startup.sh), a shim that starts [`scripts/bench/gce_startup.py`](../../scripts/bench/gce_startup.py) (Python 3,
  standard library only; the `debian-12` image has `python3`). A new suite therefore only needs
  a commit that adds it to `SUITES` in that program (a tuple of steps) and its commands to
  [`scripts/tests/fixtures/gce_startup_suites.json`](../../scripts/tests/fixtures/gce_startup_suites.json), recorded with
  `python3 scripts/tests/gce_startup_suites_test.py record <suite>` (also after changing a
  suite). `RIZZDB_SUITE_DRY=1 python3 scripts/bench/gce_startup.py <suite>` prints a suite's
  commands (`list`: the suite names); without `RIZZDB_SUITE_DRY` the program refuses to run
  anywhere but a Compute Engine VM. The self-test is `python3 scripts/tests/gce_startup_test.py`.
- **Engine suites:** `engine-ab` runs [`scripts/bench-smoke.py`](../../scripts/bench-smoke.py) with this commit against itself
  (A/A), then against `ENGINE_BASE` (A/B), and judges each A/B metric past its own A/A delta
  (`--noise`; a metric whose A/A delta exceeds 10% is marked `NOISY`). `engine-profile` runs
  the same script once on the profiling build (frame pointers, line tables) under
  `perf record -e cpu-clock -g`, at the gate's scale, and writes `perf report` text sorted by
  command, library and symbol.

```bash
G=https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app
curl -s -X POST -H 'Content-Type: application/json' \
  -d "{\"run\":\"p18-baseline-1\",\"commit\":\"$(git rev-parse HEAD)\",\"suite\":\"smoke\"}" $G/runs
curl -s $G/runs/p18-baseline-1
```

- **Changing a limit** (for example a larger machine after the discussion with the user) means
  redeploying with a changed environment variable.

## Cloud Run job: first requests outside production

First requests on a fresh Cloud Run instance are measured by a job of its own, not on the
production demo ([process, "Measurements"](development-process.md#measurements)). Each task of
the job is a fresh instance (1 vCPU, 512 MiB, gen2, `europe-west1`, as the demo's service) and
runs one mode of [`scripts/bench/cloudrun-job/bench.py`](../../scripts/bench/cloudrun-job/bench.py):

- `rizz-*`: the demo server's first request (engine ms from the query profile, file reads);
- `duck-*`: the same query on DuckDB, over the same products exported at the image build;
- `probe-*`: read patterns on the image's run files (scattered small reads, the same bytes
  contiguous, a sequential stream).

The image is the demo's image of a commit (binary and `/data` unchanged) plus the DuckDB file.
A session launches the job through the gateway, with nothing to approve:

```bash
scripts/bench/cloudrun_job.py launch --run e2-1 --commit "$(git rev-parse HEAD)" --wait
scripts/bench/cloudrun_job.py results --run e2-1          # again later; --json for the lines
```

`launch` sends the job's sources ([`scripts/bench/cloudrun-job/`](../../scripts/bench/cloudrun-job/), as they are in the working
tree) and the commit; the commit's demo image must exist (a deploy of that commit, or an
earlier one whose engine is the one to measure). The gateway builds the job's image with Cloud
Build, deploys the job `rizzdb-bench-job` and executes it: 30 tasks by default (10 modes, 3
times each), one at a time, about 10 minutes and a few cents. Each task prints one JSON line
with its run id; `results` reads them from Cloud Logging and prints the median per mode.

**The engine comparison** runs as the same job with other sources (`--job compare`,
[`scripts/bench/compare/`](../../scripts/bench/compare/)): synthetic data (1M rows) and the databases of RizzDB (row-primary
and column-primary tables), DuckDB, SQLite and ClickHouse are built at image build; a task runs
one engine and one class of queries (`scan`, `serving`, `cold`) in a fresh instance, 45 tasks
(5 engines, 3 classes, 3 times each). The demo image of the commit must hold
`rizzdb-sqlbench` (every image since [IS-0085](../records/issues/0085-a-synthetic-benchmark-compares-rizzdb-with.md)).

```bash
scripts/bench/cloudrun_job.py launch --run cmp-1 --commit "$(git rev-parse HEAD)" --job compare --wait
scripts/bench/cloudrun_job.py results --run cmp-1 --lines > cmp-1.jsonl
scripts/bench/compare/compare.py report cmp-1.jsonl
```

In a session the same comparison runs with `compare.py gen`, `build` and `run` (its header;
`pip install duckdb chdb`, `RIZZDB_SQLBENCH=target/release/rizzdb-sqlbench`).

The writing classes (`write`, `mixed`) need a disk with a real sync: the job's file system is
memory and a session's disk answers a sync in 0.01 or 4 ms by the file's state. The VM suite
`compare-write` runs them on the local NVMe SSD and on the `pd-balanced` volume (and `scan`
and `serving` on the NVMe SSD), after `fio`'s fdatasync rate of each disk; its reports are
`compare-report-nvme.txt` and `compare-report-pd.txt`, the result lines `compare-nvme.jsonl`
and `compare-pd.jsonl`.

By hand, through the gcloud MCP tool (`--project=jsedlacek-nexdb-bench`, no `--billing-project`
for `builds submit`): `cloudrun_job.py render --demo-image REPO/rizzdb-demo-shop:SHA --tag
REPO/rizzdb-bench-job:TAG` prints a Cloud Build config for `gcloud builds submit --no-source
--region=europe-west1`, then `gcloud run jobs deploy` and `execute` as the gateway's build
does, and `gcloud logging read ... --format=json | cloudrun_job.py summary`.

The job costs nothing between executions.

## Launch through GitHub Actions

The workflow `Bench` ([`.github/workflows/bench.yml`](../../.github/workflows/bench.yml), started by hand) runs one measurement and
waits for it, so a run needs neither a session on the `rizzdb` environment nor gcloud:

```bash
gh workflow run bench.yml -f suite=smoke
gh api -X POST repos/rizzhq/rizzdb/actions/workflows/bench.yml/dispatches -f ref=main -f 'inputs[suite]=smoke'
```

- **Inputs:** `suite` (required), `commit` (40 hex, pushed; empty means the head of `main`),
  `run` (empty means `<suite>-<date>-<commit7>-<attempt>`).
- **What it does:** [`scripts/bench/gh-run.py`](../../scripts/bench/gh-run.py) launches the run (`POST /runs`) and polls
  `GET /runs/<run>` each minute until the VM writes `status`; the job fails unless it is `ok`,
  or if the VM is gone with no status. Meanwhile the job log streams the startup script's output from
  the VM's serial console (`GET /runs/<run>/serial?start=`, every 15 s; boot and kernel lines
  left out, `RIZZDB_SERIAL=all` keeps them). Then `fetch-run.py` downloads the run's files, uploaded
  as the artifact `bench-<run>` (kept 90 days; the bucket keeps them too). The job summary
  names the run, the commit, the duration and the file count. The `bench` concurrency group
  queues a second dispatch behind the first, as the gateway allows one VM.
- **Access to GCP:** Workload Identity Federation, no key in GitHub. Pool `github`, provider
  `rizzdb-bench` (project `jsedlacek-nexdb-bench`); its condition admits only a token of this
  repository (by id, so a re-created repository of the same name does not match), from
  [`.github/workflows/bench.yml`](../../.github/workflows/bench.yml) on `refs/heads/main`, started by `workflow_dispatch` (which
  only users with write access can start). That identity may read the secret `bench-gw-key`
  and nothing else; the workflow passes the key to the gateway, whose limits stay as they are.
- **Results:** as for any run, the results document and [`docs/experiments/runs.tsv`](../records/experiments/runs.tsv)
  (`manifest.py`) are written by a session afterwards; the artifact is a convenience copy.

## Raw output and the run manifest

Raw output stays in the bucket; the repository holds the results documents and
[`docs/experiments/runs.tsv`](../records/experiments/runs.tsv) ([Experiments & Benchmarks](../records/experiments/README.md)). Three
scripts reach it through the gateway, with sequential requests and one retry:

- `scripts/bench/fetch-run.py RUN [DEST]`: downloads one run's files (default
  `docs/experiments/raw/<run>/`, ignored by git).
- [`scripts/bench/manifest.py`](../../scripts/bench/manifest.py): rewrites [`docs/experiments/runs.tsv`](../records/experiments/runs.tsv), one line per file of every
  finished run the gateway lists (`run`, `file`, bytes, SHA-256); it skips and names a run that
  an active VM is writing, and writes nothing if a fetch fails or a VM starts writing a fetched
  run. Re-run after every launch, in the commit that adds the results document.
- `scripts/bench/verify-raw.py [LIST]`: compares every file under `docs/experiments/raw/` with
  the bucket's copy by SHA-256 and prints `compared`, `equal`, `different`, `absent`.

## Launch through gcloud (fallback)

The MCP tool asks for approval on every call; use this path only when the gateway is down.

[`scripts/bench/gce_startup.py`](../../scripts/bench/gce_startup.py) is the startup script (not the shim `gce-startup.sh`, which
needs the clone beside it: the program clones the commit itself when the gateway's bootstrap
has not). The job is in the instance metadata:

- `nexdb-commit`
- `nexdb-suite` (`smoke`: fio plus `commit-disk` on both disks; `commit`: `commit-disk`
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
  --metadata-from-file=startup-script=scripts/bench/gce_startup.py --async
```

Read the results with `gcloud storage cat gs://jsedlacek-nexdb-bench-results/runs/<run-id>/…`.
Spot preemption deletes the VM: the run has no `status` file and is repeated.

## Run status and failures

- **`status`:** `ok` (every command exited 0), `partial` (a measured command exited non-zero:
  it is recorded and the suite went on) or `failed` (a fatal step: the run stopped there, its
  files so far uploaded, the VM deleted). All three are final: the VM is gone. No `status`
  file: still running, preempted or lost.
- **`failures.txt`:** one line per problem. `NAME exit N` and `NAME skipped: …` make a run
  `partial`. A fatal line is the run's last: the DuckDB download, SHA-256 check or unzip
  (`duckdb-install…`), a DuckDB step (`duckdb…: load|cold qI threads=T|warm threads=T|extra
  warm|results export` with `exit N`, `printed an error` or `K Run Time lines, expected N`),
  a page-cache drop, `eshop-analytics… exit N` or a missed drop before its cold queries, a
  cross-check (`crosscheck…: qI differs from DuckDB's or is missing`), `fio-…` (an exit or no
  p50) and `upload: gcloud storage cp failed 5 times` (five attempts, 5, 10, 20 and 40 s
  apart).
  A failing setup step (tools, disks, clone, toolchain, build) writes no line here: run.log
  ends with `setup failed: …`. An error of the startup program itself writes `internal error:
  …`; both end in `failed`.
- **`host.txt`** also holds `image:`, the boot image the VM resolved from the `debian-12`
  family (metadata `instance/image`). The family is not pinned (security updates), so the
  image is recorded instead.

## The DuckDB side and its files

Every DuckDB CLI process runs with `-bail`. A step fails the run on a non-zero exit, on an
error line, or unless its output holds exactly one `Run Time` line per timed query.

- **`duckdb[SFX][-current].txt`:** the first line is `== duckdb VERSION
  (duckdb-install….txt)`. Then come `== load`, `== cold threads=T qI` (a fresh process after a
  page-cache drop, for T = 4, 1 and I = 1..3), `== warm threads=T (3 rounds)`, `== extra warm
  threads=1 (5 rounds, reported only)` with its means, and `== results`.
- **`crosscheck[SFX][-current].txt`:** the first line is `duckdb VERSION: compare-results.py
  --min-rows 1`. Then comes one block per query, each line prefixed `qI: `: `qI: equal: N
  rows (…)`, or `qI: different: …` and its differences.
- **`compare-results.py`:** two plain integer or decimal literals are equal only when their
  text is equal. A float form (exponent, `inf`, `nan`), or a column named in
  `--float-columns`, compares with a relative tolerance of 1e-9. `--min-rows N` fails on fewer
  rows. The script's docstring has the details.
- **Two DuckDB versions:** an `Analytics` step runs pinned v1.1.3 (`DUCKDB_VERSION`, files
  without a tag). With `RIZZDB_DUCKDB_CURRENT` set (the `p3-close` suite) it also
  runs the current release (`DUCKDB_CURRENT_VERSION`, v1.5.6, pinned by SHA-256). The current
  release has its own zip and directory (`/opt/duckdb-current.zip`, `/opt/duckdb-current.d/`),
  its own database (`duck-current.db`), its own result files (`qN.duckdb-current.csv`) and its
  own `-current` logs. Both cross-checks must pass.

## Suite `p3-close`

The suite runs these commands in order:

1. The four fio gates, once.
2. For each of seeds 1, 2 and 3: `commit-disk` on NVMe and pd, each with and without
   `--preallocate`; `eshop-nvme-sN`, then `eshop-half-nvme-sN` at half its rate (`--seed N
   --seconds 240`); `wa-lsm-100-sN` (600 s at 100 commits/s).
3. The analytics comparison at 10 M lines against pinned DuckDB v1.1.3.
4. Equal-work write-amplification pair, once, with seed 1: `wa-eq-s1`, then `wa-eq-100-s1`
   (600 000 commits each).

`wa-eq-100-s1` is the longest command (about 6 100 s), so it runs last.

**Planned time:** about 3 h 40 min of the gateway's 4 h. The configured durations sum to about
203 min:

| Commands | Time |
| --- | --- |
| fio | 2 min |
| `commit-disk` × 12, 170 s each | 34 min |
| e-shop × 6, 250 s each with the warm-up | 25 min |
| `wa-lsm-100` × 3 | 30 min |
| `wa-eq` at ≈ 977 commits/s | 10 min |
| `wa-eq-100` at 97.8 commits/s | 102 min |

Estimates add about 20 min: the loads (e-shop 6 × ≈ 30 s, latency 4 × ≈ 20 s), the analytics
comparison (≈ 5 min) and setup with the build (≈ 5–10 min).
