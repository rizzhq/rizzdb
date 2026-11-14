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

## Launch

`scripts/bench/gce-startup.sh` is the startup script. The job is in the instance metadata:

- `nexdb-commit`
- `nexdb-suite` (`smoke`: fio plus `commit-disk` on both disks)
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
