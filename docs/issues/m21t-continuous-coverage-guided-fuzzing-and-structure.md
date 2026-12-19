---
id: ISS-m21t
title: "Continuous coverage-guided fuzzing and structure-aware SQL fuzz target"
status: done
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-m21t — Continuous coverage-guided fuzzing and structure-aware SQL fuzz target

## Goal

`nightly.yml` runs `scripts/fuzz-smoke.py` for 5 s per target over 9 `cargo-fuzz` targets: a
regression smoke check, not fuzzing that finds new bugs. The corpus grows only by hand, there is
no coverage report, `sql_frontend` fuzzes raw bytes so few inputs get past the parser into binding,
planning, and execution, and post-`MS-0039`/`MS-0041` binary formats (`.blb` out-of-row blobs,
`rizzdb-exec` operator spill files, and `rizzdb-txn` chunked write-set spill) have no fuzz targets
while `manifest_decoder` seeds omit populated `index_segments` and `blobs` entries.

When this closes: new fuzz targets cover `.blb` blob files and operator/write-set spill formats,
`manifest_decoder` seeds include populated index segments and blobs, a structure-aware SQL target
generates valid statement ASTs via `arbitrary` and executes them against an in-memory engine
checking for panics, bound violations, and differential results, and a scheduled sharded GitHub
Actions fuzzing workflow runs coverage-guided campaigns with corpus minimization, coverage
reporting, and committed regression seeds for any new crash.

## Outcome

Expanded RizzDB's fuzzing surface from 9 to 12 `cargo-fuzz` targets, fixed a spill-chunk header
OOM defect caught while wiring `spill_decoder`, enriched `manifest_decoder` seeds, and added a
weekly sharded coverage-guided GitHub Actions workflow:

- **`.blb` blob decoder target (`blob_decoder`):** Added `fuzz_blob_bytes` and `seed_corpus_blob`
  in `crates/rizzdb-txn/src/testing/fuzz.rs`, `fuzz/fuzz_targets/blob_decoder.rs`, committed seeds
  under `fuzz/corpus/blob_decoder/`, and `fuzz_corpus_blob_decoder_replay_and_mutations` in
  `crates/rizzdb-txn/tests/fast/fuzz_corpus.rs` (testing both raw bytes and footer-CRC-recomputed
  copies across `BlobFooter::decode`, `validate_blob_file_unreferenced`, `verify_blob_file_full`,
  and `read_blob`).
- **Operator & write-set spill target (`spill_decoder`):** Added `fuzz_spill_bytes` /
  `seed_corpus_spill` (`crates/rizzdb-txn/src/txn/spill.rs` & `testing/fuzz.rs`),
  `fuzz/fuzz_targets/spill_decoder.rs`, committed seeds under `fuzz/corpus/spill_decoder/`, and
  `fuzz_corpus_spill_decoder_replay_and_mutations`. Fixed an OOM bomb in `SpillReader::next_row`
  where an untrusted `row_count` header field was passed directly to `VecDeque::reserve` before
  bounding against `payload.len() / 4`, with a committed `query_spill_row_count_bomb` regression
  seed.
- **Enriched `manifest_decoder` corpus:** Populated `seed_corpus_manifest()` with all three
  `IndexSegmentFamily` variants (`Bitmap`, `JsonBitmap`, `Fulltext`), `BlobEntry` records, and
  `ManifestEdit` ops (`EditOp::IndexSegments`, `EditOp::AddBlobs`), verified in
  `fuzz_corpus_manifest_decoder_replay_and_mutations`.
- **Structure-aware SQL target (`sql_structured`):** Added `StructuredSqlProgram` (`arbitrary`),
  `fuzz_sql_structured_bytes`, and `seed_corpus_sql_structured` in `crates/rizzdb/src/testing.rs`,
  `fuzz/fuzz_targets/sql_structured.rs`, committed seeds under `fuzz/corpus/sql_structured/`, and
  `fuzz_corpus_sql_structured_replay_and_mutations` in `crates/rizzdb/tests/suite/fuzz_corpus.rs`
  (differentially checking row-primary vs. column-primary + memory-capped execution and zero leaked
  query-memory reservations).
- **CI workflows & scripts:** Updated `scripts/fuzz-smoke.py` to cover all 12 targets (`check-scripts.py`
  passing) and added `.github/workflows/fuzz-weekly.yml` running a 12-shard weekly `cargo +nightly fuzz`
  matrix with corpus caching, `cargo fuzz cmin` minimization, `cargo fuzz coverage` + `llvm-cov`
  reports, and crash artifact upload.

