---
id: ISS-mgj2
title: "Decoder and wire-protocol fuzzing, scheduled crash campaign, macOS socket CI, and benchmark integrity fixes"
status: done
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-09
closed: 2026-12-10
---

# ISS-mgj2 — Decoder and wire-protocol fuzzing, scheduled crash campaign, macOS socket CI, and benchmark integrity fixes

## Goal

Establish continuous fuzzing, scheduled crash campaigns, cross-OS socket verification, and clean
CI/benchmark gates as recommended by all three 2026-12-09 reviews
([Astra](../reviews/2026-12-09-astra.md), [Fable](../reviews/2026-12-09-fable.md),
[Carbon](../reviews/2026-12-09-carbon.md)):

1. **Decoder & wire-protocol fuzz targets + CI corpus replay:** Add fuzz harnesses (structured for
   both `cargo-fuzz`/libFuzzer and fast deterministic corpus replay in `tests/fast`) covering:
   - SQL lexer/parser/binder
   - `pgwire` packet framing & Extended Query state machine (`rizzdb-server`)
   - `rizzdb-http` request parsing
   - On-disk decoders: `.run` chunks (`Plain`, `FOR`, `RLE`, `Delta2`, `FloatXor`, `Dict`, `FSST`,
     `LZ4`, `JsonShredded`), `.fts`, `.jbm`, `.idx`, WAL frames, and `ManifestV2`.
2. **Production-grade CI cadence:**
   - Schedule `.github/workflows/crash-campaign.yml` (currently `workflow_dispatch`-only with 0
     CI runs) on a regular cadence and add a time-bounded fuzz smoke job in `nightly.yml`.
   - Include `pg-drivers.yml` and a targeted `macos-latest` socket/server smoke job in `nightly.yml`
     to prevent OS-monoculture regressions (e.g., BSD inherited `O_NONBLOCK`).
   - Update `docs/development-process.md` so closing a milestone explicitly requires a green full
     `nightly.yml` run on the closing commit.
3. **Benchmark integrity fixes (Astra #5 / Carbon §4.2):**
   - Add a post-workload cross-engine final-state fingerprint in `scripts/bench/eshop_crossdb.py`
     alongside the initial post-seed check.
   - Enforce `memory_mb` via `QueryMemoryPool` for RizzDB in `scripts/bench/compare/compare.py`
     and `crates/rizzdb-bench/src/bin/sqlbench.rs` (currently `None` while DuckDB/ClickHouse are
     capped at 300 MiB).

When this closes: all fuzz targets run deterministically on their committed seed corpora in
`tests/fast` (`< 1 s`) and under a time-bounded fuzz step in `nightly.yml`, `crash-campaign.yml`
runs on a schedule, macOS socket smoke passes in CI, and benchmark drivers verify post-workload
agreement and enforce equal memory caps.

## Behavior

1. **Decoder & wire-protocol fuzz targets and committed seed corpora (`fuzz/` + crate `tests/fast`):**
   - Add an excluded `cargo-fuzz` package (`fuzz/Cargo.toml`, `fuzz/fuzz_targets/*.rs`) and
     committed seed corpora under `fuzz/corpus/<target>/` sharing unified `fuzz_*_bytes(&[u8])`
     harnesses across 9 targets:
     - `sql_frontend` (`rizzdb-sql`): lexer, parser, `describe_stmt`, `rewrite_json_dot_paths`,
       `bind_select`, and `logical_plan` against a multi-table catalog.
     - `pgwire_protocol` (`rizzdb-server`): in-memory `ClientStream` (`Transport::Memory`) driving
       startup/SSL/Cancel framing, authentication, Simple Query, and Extended Query (`Parse`,
       `Bind` text/binary params, `Describe`, `Execute` partial portals, `Close`, `Flush`, `Sync`,
       `Terminate`) under a bounded `QueryMemoryPool`.
     - `http_request` (`rizzdb-http`): generic `Read + Write` keep-alive request parser exercising
       bounded line reading, header count/size caps, `Transfer-Encoding` (`501`) and duplicate
       `Content-Length` (`400`) smuggling guards, query percent-decoding, and bounded body reads.
     - `lsm_run` (`rizzdb-lsm` / `rizzdb-txn::testing`): dual raw + CRC32C-recomputed fuzzing across
       `ValueChunk` (`Plain`, `For`, `Float`, `Bool`, `Rle`, `Delta2`, `FloatXor`, `Dict`, `Fsst`,
       `DictFsst`, `JsonShredded`), `lz4` block decompression, `FsstTable`, `BloomFilter`, `Block`,
       `RunFooter`, `decode_directory`, and `RunHandle::open`.
     - `fts_decoder` (`rizzdb-index` / `rizzdb-txn::testing`): dual raw + CRC32C-recomputed `.fts`
       (`FtsIndex::decode_with_ts`) plus lazy `search` and `rank_scored` probing.
     - `jbm_decoder` (`rizzdb-index` / `rizzdb-txn::testing`): dual raw + CRC32C-recomputed `.jbm`
       (`JsonBitmapIndex::decode_with_ts`) plus `eval` and `facet_counts` probing.
     - `idx_decoder` (`rizzdb-index` / `rizzdb-txn::testing`): dual raw + `SmallFooter`
       CRC32C-recomputed `.idx` (`read_index_file` + `LoadedIndexWriter::from_file`, rules X1–X11).
     - `wal_decoder` (`rizzdb-log` / `rizzdb-txn::testing`): dual raw + header/frame
       CRC32C-recomputed WAL segments (`SegmentHeader::parse`, `read_wal`, `decode_record`).
     - `manifest_decoder` (`rizzdb-log` / `rizzdb-txn::testing`): dual raw + snapshot/edit-frame
       CRC32C-recomputed `ManifestV2` (`decode_outcome`, `decode_checked`, `ManifestEdit::decode`).
   - Deterministic fast-tier tests replay every committed seed file (asserting valid baseline seeds
     decode cleanly so every encoding/format stays live) plus seeded byte/structure mutations in
     `< 1 s`.
   - `scripts/fuzz-smoke.py` builds `--profile release-checked` and executes a time-bounded
     havoc/splice/CRC-aware fuzz campaign across all 9 targets (and verifies `fuzz/Cargo.toml`
     targets type-check).
2. **CI schedules, cross-OS socket smoke, and milestone gate:**
   - `.github/workflows/crash-campaign.yml`: add a daily off-the-hour `schedule` trigger advancing
     `FIRST_SEED` deterministically from `github.run_number` when `inputs.first_seed` is unset.
   - `.github/workflows/nightly.yml`: add `fuzz-smoke` (`scripts/fuzz-smoke.py`), `pg-drivers`
     (`scripts/test-pg-drivers.py`), and `macos-smoke` (`macos-latest` running `rizzdb-http`,
     `rizzdb-server`, and `rizzdb` fast/suite socket & VFS tests).
   - `docs/development-process.md`: explicitly require a green full `nightly.yml` run on the
     milestone-closing commit before closing a milestone.
3. **Benchmark integrity fixes:**
   - `scripts/bench/eshop_crossdb.py`: expand `compute_fingerprint` to cover workload-mutated
     tables (`shipments`, `order_events`, `inventory_movements`, `reviews`) and compute + compare
     both post-seed and post-workload fingerprints across engines (`post_fingerprint_sha256`).
   - `crates/rizzdb-bench/src/bin/sqlbench.rs` & `scripts/bench/compare/compare.py`: add
     `--memory-mb <MB>` to `rizzdb-sqlbench run`, wiring `DatabaseConfig::query_memory_limit`
     (`QueryMemoryPool`), and pass `--memory-mb` from `Rizz.run` when `memory_mb > 0`.

## Tests

- Fast deterministic corpus replay & corpus-liveness assertions (`< 1 s` in `[profile.ci]`):
  - `crates/rizzdb-query/tests/fast/fuzz_corpus.rs` (`sql_frontend`)
  - `crates/rizzdb-http/tests/fast/main.rs` (`http_request`)
  - `crates/rizzdb-server/tests/suite/fuzz_corpus.rs` (`pgwire_protocol`)
  - `crates/rizzdb-lsm/tests/fast/fuzz_corpus.rs` & `crates/rizzdb-txn/tests/fast/fuzz_corpus.rs`
    (`lsm_run`, `fts_decoder`, `jbm_decoder`, `idx_decoder`, `wal_decoder`, `manifest_decoder`)
- Time-bounded `--profile release-checked` fuzz campaign runner: `scripts/fuzz-smoke.py` +
  `scripts/tests/fuzz_smoke_test.py`.
- Benchmark unit & plain-build checks: `scripts/tests/eshop_crossdb_test.py`,
  `scripts/tests/compare_test.py`, `scripts/check-scripts.py`, and `scripts/check-bench-plain.py`.

## Outcome

- Added 9 decoder and wire-protocol fuzz targets under an excluded `fuzz/` package
  (`sql_frontend`, `pgwire_protocol`, `http_request`, `lsm_run`, `fts_decoder`, `jbm_decoder`,
  `idx_decoder`, `wal_decoder`, `manifest_decoder`) backed by in-memory `fuzz_*_bytes(&[u8])`
  seams (including `Transport::Memory` and panic-propagating `handle_client_stream` in
  `rizzdb-server`, generic `Read + Write` stream parsing in `rizzdb-http`, and dual raw +
  CRC32C-recomputed decoder harnesses covering all 11 `.run` `ValueChunk` encodings plus `LZ4`,
  `.fts`, `.jbm`, `.idx`, WAL frames, and `ManifestV2`) and 46 committed seed files under
  `fuzz/corpus/<target>/`.
- Added fast deterministic corpus-replay, baseline-liveness, and seeded-mutation tests in
  `rizzdb-query`, `rizzdb-http`, `rizzdb-server`, `rizzdb-lsm`, and `rizzdb-txn` (`0.13 s` total in
  `[profile.ci]`), plus `scripts/fuzz-smoke.py` + `scripts/tests/fuzz_smoke_test.py` driving
  time-bounded `--profile release-checked` fuzzing (~5M executions across 9 targets in 2 s/target
  with 0 panics).
- Scheduled `.github/workflows/crash-campaign.yml` daily (`cron: "17 4 * * *"`, advancing
  `FIRST_SEED` from `github.run_number`), added `fuzz-smoke`, `pg-drivers`, and `macos-smoke`
  (`macos-latest`) jobs to `.github/workflows/nightly.yml`, and updated
  `docs/development-process.md` and `README.md` to require a green full `nightly.yml` run on the
  milestone-closing commit.
- Expanded `scripts/bench/eshop_crossdb.py` `compute_fingerprint` to workload-mutated tables and
  verified post-workload cross-DB fingerprint agreement (`post_fingerprint_sha256`), and wired
  `--memory-mb` (`DatabaseConfig::query_memory_limit`) through `rizzdb-sqlbench` and
  `scripts/bench/compare/compare.py`.
