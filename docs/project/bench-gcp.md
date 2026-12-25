# Measurement host on Google Cloud

The decision-grade measurement host of P2 ([plan](../records/archive/p2-plan.md#measurement-environment),
decision D1): a one-shot VM per run that builds a given commit, measures, uploads the results
and deletes itself.

## Project

The GCP resources below were created before the project was renamed and keep the name
`nexdb` (project, bucket, service, secret, labels, metadata keys, VM paths).

- **Also hosts** the Demo E-shop (standalone `rizzdb-server` on GCE VM `rizzdb-demo-db` +
  stateless Cloud Run `rizzdb-demo-shop-pgwire` in `us-east1`, Artifact Registry `rizzdb-demo` in
  `europe-west1`, service accounts `rizzdb-demo-*`, WIF provider `rizzdb-demo`):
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
  - prebuilt binary staging: allowlisted `.gz` binary names and `manifest.sha256` only, at most
    24 MiB per upload (`BENCH_MAX_BIN_BYTES`).
- **Endpoints:**

  | Request | Does |
  | --- | --- |
  | `GET /runs` | Lists active VMs, the run ids so far and the limits |
  | `POST /runs` with `{"run", "commit" (40 hex, pushed to GitHub), "suite", "prebuilt"?}` | Launches a VM; returns 202 (when `prebuilt: true`, requires `bins/<commit>/manifest.sha256` in GCS and sets `nexdb-prebuilt=1`) |
  | `GET /runs/<run>` | Returns the VM state, `status` (`ok`, `partial`, `failed`, or missing while running; the first three are final) and the file list |
  | `GET /runs/<run>/files/<name>` | Returns one result file |
  | `GET /runs/<run>/serial` | Returns the serial console while the VM runs |
  | `GET /bins/<commit>` | Lists staged prebuilt binary objects under `bins/<commit>/` and returns `manifest.sha256` if present |
  | `PUT /bins/<commit>/<name>` | Uploads one allowlisted gzipped binary or `manifest.sha256` under `bins/<commit>/<name>` |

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

## Where benchmarks run and how binaries are built

- **Development session (local):** routine CPU, warm-cache, and algorithmic iteration runs locally
  in the dev environment (including [`scripts/bench/compare/compare.py`](../../scripts/bench/compare/compare.py)
  `gen` / `build` / `run`; `pip install duckdb chdb`,
  `RIZZDB_SQLBENCH=target/release/rizzdb-sqlbench`).
- **GCE Spot VM (`c3-standard-4-lssd`):** all decision-grade storage (`fdatasync` on local NVMe
  and `pd-balanced`), cold-cache (`drop_caches`), multi-core, and cross-engine comparison
  (`compare-write`, `ms46-*`, `engine-ab`) measurements run on the dedicated GCE VM. Cloud Run is
  not used for benchmarking.
- **CI compilation (`prebuilt: true`, default in `bench.yml`):** GitHub Actions compiles stripped
  release binaries inside a Debian 12 (`mirror.gcr.io/library/rust:slim-bookworm`, `glibc 2.36` —
  matching the `debian-12` GCE bench VM) container with warm Cargo cache.
  [`scripts/bench/stage-bins.py`](../../scripts/bench/stage-bins.py) determines the binaries
  needed by the suite (`plan`), gzips them deterministically with `manifest.sha256` (`pack`), and
  uploads each `.gz` followed by `manifest.sha256` last via `PUT /bins/<commit>/<name>` (`upload`).
  When the VM boots with `nexdb-prebuilt=1`, [`scripts/bench/gce_startup.py`](../../scripts/bench/gce_startup.py)
  downloads `gs://<bucket>/bins/<commit>/`, verifies every file with `sha256sum -c -`, unpacks
  into `target/release/` (and `target/verify/release/` when needed), records
  `build_source: ci-prebuilt` in `host.txt`, and skips installing `rustup` and compiling on the VM
  unless the suite itself runs `cargo` (e.g., A/B baseline worktrees or frame-pointer profiling
  builds). Passing `-f prebuilt=false` (or launching without `prebuilt: true`) falls back to
  compiling on the VM.

## Launch through GitHub Actions

The workflow `Bench` ([`.github/workflows/bench.yml`](../../.github/workflows/bench.yml), started by hand) builds the release
binaries (when `prebuilt=true`, the default), launches the VM, and waits for it, so a run needs
neither a session on the `rizzdb` environment nor `gcloud`:

```bash
gh workflow run bench.yml -f suite=smoke
gh workflow run bench.yml -f suite=smoke -f prebuilt=false   # fallback: compile on the VM
gh api -X POST repos/rizzhq/rizzdb/actions/workflows/bench.yml/dispatches -f ref=main -f 'inputs[suite]=smoke'
```

- **Inputs:** `suite` (required), `commit` (40 hex, pushed; empty means the head of `main`),
  `run` (empty means `<suite>-<date>-<commit7>-<attempt>`), `prebuilt` (boolean, default `true`).
- **What it does:** the `build` job compiles the suite's release binaries in a Debian 12 container
  and packs them with [`scripts/bench/stage-bins.py`](../../scripts/bench/stage-bins.py); the `run`
  job uploads them to `PUT /bins/<commit>/<name>` and runs
  [`scripts/bench/gh-run.py`](../../scripts/bench/gh-run.py) (`RIZZDB_PREBUILT=1`), which launches
  the VM (`POST /runs`) and polls `GET /runs/<run>` each minute until the VM writes `status`; the
  job fails unless it is `ok`, or if the VM is gone with no status. Meanwhile the job log streams
  the startup script's output from the VM's serial console (`GET /runs/<run>/serial?start=`, every
  15 s; boot and kernel lines left out, `RIZZDB_SERIAL=all` keeps them). Then `fetch-run.py`
  downloads the run's files, uploaded as the artifact `bench-<run>` (kept 90 days; the bucket
  keeps them too). The job summary names the run, the commit, the build mode, the duration and the
  file count. The `bench` concurrency group queues a second dispatch behind the first, as the
  gateway allows one VM.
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
  runs the current release (`DUCKDB_CURRENT_VERSION`, v2.0.1, pinned by SHA-256). The current
  release has its own archive and directory (`/opt/duckdb-current.tar.gz`, `/opt/duckdb-current.d/`),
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
