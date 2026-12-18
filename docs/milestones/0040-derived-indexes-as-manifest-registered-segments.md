---
id: MS-0040
title: "Derived indexes as manifest-registered segments"
status: done
created: 2026-12-15
closed: 2026-12-18
---

# MS-0040 — Derived indexes as manifest-registered segments

## Goal

Give bitmap, JSON path and full-text indexes one lifecycle ([target architecture](../target-architecture.md) section 5): a bounded
in-memory delta and immutable segments registered in the manifest and completed by WAL replay,
so no index is resident in full, capped in size or rebuilt by a table scan after a crash. Segments
are separate files with signed deltas and their own merge policy (ADR-0083); the old value of an
update comes from the prepared deltas of `MS-0039`.

- Index-versus-scan oracle (`ISS-11ja`).
- Bitmap and facet indexes (`ISS-kjhz`), JSON path index (`ISS-kbja`), full-text index
  (`ISS-wwe3`).
- Deletion of the resident writer and the sidecar lifecycle (`ISS-hxy9`).

## Exit criteria

1. All five issues `done`.
2. The index-versus-scan oracle passes across the crash campaign.
3. Opening a database after an unclean shutdown performs no full index rebuild; recovery time
   is proportional to the WAL since the last checkpoint.
4. No index family has a size cap or a table-scan fallback; resident index memory is bounded
   by the configured delta size.
5. Search relevance parity (`NDCG@10`, `P@10`) unchanged; `fts-probe` and the facet benchmarks
   within 10% of the activation baseline.
6. Zero functional regressions.

## Protocol

Criterion 3: crash a database with 1M and 10M indexed rows after a fixed number of commits and
compare open times. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: `rizzdb-index`, the index lifecycle in `rizzdb-txn`, manifest and checkpoint changes in
`rizzdb-log`. Out: ordered indexes (already LSM trees), new index families.

## Outcome

Activation baseline: `6ee6e78` (`6ee6e7813f31df7edaa8a0c22b2d35460a7d4cc3`). Final verified
code commit: `439bc23` (engine code unchanged since `7a3aedc`; query/index code unchanged since
`a41ecf5`).

1. All five issues `done` — **MET** (`ISS-11ja`, `ISS-kjhz`, `ISS-kbja`, `ISS-wwe3`, `ISS-hxy9`
   all `done`, with `ADR-0083` amended in the same commits to record the unified manifest-registered
   segment format and lifecycle).
2. The index-versus-scan oracle passes across the crash campaign — **MET**. `crash-campaign.yml`
   passed on `7a3aedc` (run `50256907303`, 5m31s; also green on `a41ecf5` run `50252966152` and
   `87798a2` run `50247736439`), exercising bitmap, JSON path bitmap, full-text, and ordered
   indexes against full table scans across crash/recovery cycles.
3. Opening a database after an unclean shutdown performs no full index rebuild; recovery time is
   proportional to the WAL since the last checkpoint — **MET**. Measured on GCP
   `c3-standard-4-lssd` (`bench.yml` `ms40-close` run `50252960435` on `a41ecf5`, 1,000
   uncheckpointed commits across bitmap, JSON bitmap, and FTS indexes):
   - `1M` indexed rows: `open_ms = 26.52 ms`, `replayed = 1000`, `derived_rebuilt = 0`,
     `seg_files = 5 (25.73 MiB)`, `peak_rss = 18.1 MiB`, `verified_hits = 1000/1000/1000`.
   - `10M` indexed rows: `open_ms = 43.66 ms`, `replayed = 1000`, `derived_rebuilt = 0`,
     `seg_files = 6 (254.62 MiB)`, `peak_rss = 42.7 MiB`, `verified_hits = 1000/1000/1000`.
   (10x row growth yields zero rebuilds and `+17 ms` open-time delta rather than a multi-second
   table-scan rebuild.)
4. No index family has a size cap or a table-scan fallback; resident index memory is bounded by the
   configured delta size — **MET**. Deleted the resident `DerivedWriter`, `BitmapIndex` /
   `JsonBitmapIndex` / `FullTextIndex` sidecar lifecycles, `ManifestV2::derived`, and all
   cardinality/path/32 MiB resident caps (`ISS-hxy9`, `0f69dd7`). All three families use native
   64-bit `RowId` bitmaps (`Candidates`), immutable `.seg` files in `ManifestV2::index_segments`,
   shared `BlockCache` reads, and `MemoryManager`-tracked active/frozen deltas (`rizzdb-bench::slow`
   `memory.rs`, `storage_policy.rs`, `fts_segments.rs`, `json_bitmap_segments.rs`).
5. Search relevance parity (`NDCG@10`, `P@10`) unchanged; `fts-probe` and the facet benchmarks
   within 10% of the activation baseline — **MET**.
   - Search relevance parity: `mean_ndcg@10 = 1.0000`, `mean_p@10 = 1.0000` on the 50k-row
     `fts-probe` corpus (`6b0d82e` vs `6ee6e78`; FTS tokenization/BM25 scoring unchanged through
     `439bc23`).
   - GCP `c3-standard-4-lssd` alternated A/B (`bench.yml` `ms40-close` run `50252960435` on
     `a41ecf5` vs `6ee6e78`, 5 rounds, noise-calibrated via `ms40-aa`): all 11/11 `fts/*`
     benchmarks within 10% (`-24.7%` to `+8.5%`, including `fts_plus_facets_counts -12.7%`,
     `pure_bitmap_facets -0.7%`, `sql_fts_topk_bm25 -20.8%`, `fts_prefix -24.7%`,
     `fts_update_docs +7.4%`), all 11/11 `sql/*` benchmarks within 10% (`sql_fts_bm25_top20 -27.6%`,
     `sql_json_attr_filter -7.9%`, `sql_json_agg +1.0%`), all 3/3 `eshop/*` (`-1.7%` to `+1.2%`),
     all 8/8 `oltp/*` (`-12.2%` to `+5.9%`), and 3/4 `dml/*` (`dml_delete_range_100 +2.4%`,
     `dml_update_point -0.9%`, `dml_update_range_100 +0.5%`). Note on `dml/dml_insert_row`
     (~0.12 ms single-row `fdatasync`): measured `-3.8%` on `6b0d82e` (`50238960295`), `+7.4%` on
     `87798a2` (`50247740717`), and `+26.7%` (`0.1160 -> 0.1470 ms`) on `a41ecf5` (`50252960435`)
     with zero insert-path code changes between those commits (single-sync NVMe jitter spans
     `0.098–0.166 ms` across identical builds).
6. Zero functional regressions — **MET**. Full `nightly.yml` run `50271024202` on `439bc23` passed
   all 11/11 jobs (`build-artifacts`, `macos-smoke`, `differentials`, `fuzz-smoke`, `full`
   including all 2,004 tests, doctests, release clippy, `loom`, `shuttle`, `rustdoc`,
   `check-bench-plain`, `--no-default-features`, and single-crate checks, `lsm-tiny`,
   `storage-column`, `blackbox` including `enospc` on tmpfs, `pg-compat` against PostgreSQL 19,
   `pg-drivers`, and `orm-compat`), and push `CI` (`50266028755`) + `Deploy demo` passed.

## Retrospective

- **What worked well:** Building the index-versus-scan crash oracle first (`ISS-11ja`) and migrating
  bitmap (`ISS-kjhz`), JSON bitmap (`ISS-kbja`), and full-text (`ISS-wwe3`) onto one shared
  manifest-registered segment lifecycle before deleting the legacy writer/sidecars (`ISS-hxy9`)
  caught every MVCC, durability, and crash-recovery edge case cleanly. Callgrind profiling + real
  GCP `c3-standard-4-lssd` runs quickly isolated and fixed both genuine regressions
  (`dml_delete_range_100` via tombstone-only JSON bitmap deletes from `+27.2%` to `+2.4%`, and
  `sql_json_attr_filter` via single-block point-equality lookups from `+10.0%` to `-7.9%`), while
  cutting FTS query latencies by 12–28% and proving `derived_rebuilt = 0` at 10M rows (`43.7 ms`
  open time).
- **What hurt:** Closeout took several `nightly.yml` round-trips because push CI skipped compiling
  `rizzdb-bench` integration tests (`capture_bound`, `slow`), `blackbox` `enospc` had no fast
  local `SimVfs` counterpart until we added one, and four independent concurrency/test-harness
  races surfaced across `lsm-tiny`/`storage-column`/`full` (including a pre-existing
  `RowLockTable::wait_on_node` self-deadlock under `SimHaltClock` and a stalled `build-artifacts`
  runner in run `50266062068`).
- **Process / tooling follow-ups:** All six suggestions in `docs/suggestions.md` were triaged
  (`96d2f23`: `nightly.yml` `build-artifacts` timeout tightened to 20 min, and four tooling issues
  created) and all four issues were completed and verified before close (`ISS-jq9d` `296d7f1`,
  `ISS-marh` `f2c86da`, `ISS-ve2n` `36433e6`, `ISS-e7qs` `bda45e1`).


