# Experiments

Results documents (`issue-N-results.md`), host notes (`hosts/`) and the standing comparison
table ([comparison-table.md](comparison-table.md)) live here; the results of Phases 7–30b
(`phase-N-results.md`, `pN-findings.md`) are in [archive/experiments/](../archive/experiments/). Raw benchmark
output does not (Phase 28; the process document's "Measurements").

## Raw output

- **Where it is.** Every file a bench run produced is in the results bucket at
  `gs://jsedlacek-nexdb-bench-results/runs/<run>/<file>` ([bench-gcp.md](../bench-gcp.md)).
- **Old paths.** A path `docs/experiments/raw/<run>/<file>`, or a relative link `raw/…`, in any
  document written before Phase 28 names that object. Those links in the older results
  documents no longer resolve on GitHub; this is accepted, and the documents are not rewritten.
- **The last commit that contains `docs/experiments/raw/`** is
  `e6cafb53876f61f8a6ddd6226b78ccd61dc049a3`
  (`git show e6cafb53876f61f8a6ddd6226b78ccd61dc049a3:docs/experiments/raw/<run>/<file>`). Its
  1 126 files were verified byte-equal (SHA-256) to the bucket's copies before the deletion.
- **How to fetch.** `scripts/bench/fetch-run.py <run> [DEST]` downloads a run through the
  gateway (default `docs/experiments/raw/<run>/`, which git ignores); a session needs the
  `rizzdb` environment, whose proxy carries the gateway's key.
- **`local/`** holds the files that were in `raw/` but not in the bucket, so they could not be
  deleted: `local/p22-post-4/status` (129 bytes, written in the repository when the run was
  lost, never uploaded).

## Run manifest

[`runs.tsv`](runs.tsv) lists every file of every run the gateway lists, one line each:
`run<TAB>file<TAB>bytes<TAB>sha256`, sorted (no header). It is written by
`scripts/bench/manifest.py`, which downloads each file and writes nothing if any fetch fails.
The coordinator re-runs it after every launch, in the commit that adds the results document.
`scripts/bench/verify-raw.py` compares a local `raw/` tree with the bucket the same way.
