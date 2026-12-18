---
id: ISS-kjhz
title: "Bitmap and facet indexes as segments"
status: done
priority: P1
milestone: MS-0040
depends: [ISS-11ja]
created: 2026-12-15
adrs: [ADR-0083]
closed: 2026-12-18
---

# ISS-kjhz — Bitmap and facet indexes as segments

## Goal

Implement the index-segment ADR for bitmap and facet indexes: bounded in-memory delta, manifest-registered immutable segments read through the block cache, merging in maintenance, WAL replay of the delta only, and no per-row latest-value table. Gate: index-versus-scan oracle and facet benchmarks within 10%.

## Behavior

1. **Manifest & file registration (`rizzdb-log`, `ADR-0083`):**
   - Add `FileKind::IndexSegment` (`<id:020>.seg`, magic `RZSEG\0\0\x01`, fixed 48-byte `RZSF`
     CRC-32C footer).
   - Add `ManifestV2::index_segments: BTreeMap<IndexId, IndexSegmentsEntry>` (`KIND_INDEX_SEGMENTS
     = 6`) and `EditOp::IndexSegments` (`OP_INDEX_SEGMENTS = 6`: `Set`, `Flush`, `Merge`,
     `RaiseReplayFrom`, `Remove`), shared across bitmap, JSON path, and full-text families.
   - `ManifestV2::files()`, `min_replay_from()`, and `max_replay_from()` include all registered
     index segments so online backup, orphan cleanup, file retirement, and WAL retention treat
     them identically to LSM runs.
2. **Shared block cache (`rizzdb-lsm`, `rizzdb-index`):**
   - Extend `BlockCache` with opaque fixed-charge entries (`get_custom` / `insert_custom`) so
     decoded bitmap blocks (`Arc<BitmapBlock>`) share the single `MemoryManager`-governed LRU
     block cache without adding cross-crate dependencies.
3. **Bitmap segment format, signed in-memory delta, and merge policy (`rizzdb-index`):**
   - Immutable `.seg` files store sorted `(Value, Candidates)` blocks (CRC-32C per block, ~32 KiB
     target block size so hot facet values pack into 1–2 cache entries per position) plus a
     CRC-32C directory and per-position timestamped dirty set in the metadata section.
   - Bounded in-memory active delta (`PMap<Value, PBitmap>` per position for `add` and `del`, plus
     timestamped dirty set; default cap 4 MiB, scaled down with small `memtable_bytes` /
     `RIZZDB_LSM_TINY=1`, tracked in `MemoryManager` `MemoryClass::WriteBuffer`).
   - Exact abelian signed-delta algebra (`add`/`del` cancellation with zero per-row latest-value
     table): unchanged columns emit no delta and no dirty bit (`ADR-0031`).
   - Merge policy in maintenance: at most 1 base segment and 4 delta segments; deltas merge among
     themselves when `deltas.len() > 4`, and merge into a new base when delta row entries exceed
     2% of base rows (or when no base exists yet), dropping dirty entries settled at or below
     `version_horizon`.
4. **Commit preparation, MVCC reads, checkpoints, and crash recovery (`rizzdb-txn`):**
   - `Txn::prepare` (and chunked/DDL commits) computes signed `(old_code, new_code)` bitmap deltas
     from the row's committed pre-image and after-image outside `COMMIT` lock; `publish` inserts
     them into the active delta in O(log V) and publishes an immutable `Arc<BitmapSnapshot>`.
   - `FacetSets`, `facet_counts`, `bitmap_scan`, `index_lookup`, `index_scan`, and `facet_counts`
     evaluate directly over `BitmapSnapshot` (`base + deltas + frozen + active`), using signed
     `i64` additive counts over `DenseCandidates::and_len_candidates` with zero bitmap cloning on
     the hot path and exact `dirty_after(read_ts)` superset rechecks for older snapshots.
   - `Engine::checkpoint` flushes dirty bitmap deltas (or emits `RaiseReplayFrom` if unchanged);
     LSM GC horizon never drops versions needed by any unflushed bitmap delta (`min_replay_from`).
   - `Engine::open` loads manifest-registered `.seg` files and replays only WAL records above
     `entry.replay_from` into the in-memory delta (zero full-table rebuild).

## Tests

- `rizzdb-log`: manifest round-trip, edit apply rules, validation, and corruption tests for
  `IndexSegmentsEntry` and `EditOp::IndexSegments`.
- `rizzdb-index`: unit & proptest coverage of `BitmapDelta` abelian cancellation, `.seg` encode/
  decode/corruption rejection, `BlockCache` eviction + reload, delta/base merging, and dirty-set
  horizon pruning.
- `rizzdb-txn`: fast integration tests covering bounded delta flush, merge policy, crash recovery
  without rebuild (WAL tail replay only), dirty snapshot rechecks, uncommitted writes, online
  backup, `DROP INDEX` file retirement, and `IndexVsScanOracle` across `Reference`, `Lsm`, and
  `Column` storage.
- `rizzdb-bench`: `crash_loop` + `CRASH_CAMPAIGN_SEEDS=2 scripts/crash-campaign.py` + local A/B
  facet benchmark (`fts-probe`, `eshop-analytics`) within 10% of baseline.

## Outcome

Bitmap and facet indexes now run on manifest-registered immutable `.seg` files (`ADR-0083`) with bounded in-memory signed deltas, shared `BlockCache` custom entries, background delta/base merging (at most 1 base + 4 deltas, 2% base merge threshold), checkpoint flushing, deferred file retirement (`ADR-0036`), and WAL-tail-only recovery with zero full-table rebuild and no per-row latest-value table.

- **Verification:**
  - Full pre-push closeout (`scripts/check-closeout.py --pre-push`): fmt, records, xtask, clippy, rustdoc, experimental, loom/shuttle checks, workspace `ci` nextest, bench bins, compat smoke.
  - Differential suite (`scripts/check-closeout.py --differentials`, release): 313/313 passed.
  - Slow crash tests (`cargo nextest run -p rizzdb-txn --test slow persisted_crash`): 3/3 passed.
  - Crash campaign (`CRASH_CAMPAIGN_SEEDS=2 scripts/crash-campaign.py`, `IndexVsScanOracle`, `Reference`/`Lsm`/`Column` × async `0%`/`50%`, backups): 12/12 passed.
  - Local alternated A/B `fts-probe` vs baseline `6ee6e78`: `fts_plus_facets_counts` `-8.6%` (0.081 → 0.074 ms), `open_fresh` `-8.1%` (38.59 → 35.48 ms), `pure_bitmap_facets` 0.028 → 0.031 ms (+3 µs at 50k rows, plus clean base-only fast path added); `eshop-analytics` 200k warm medians 1.01 / 2.09 / 1.67 ms.
  - Independent concurrency/durability review completed; all 12 findings fixed and covered by tests.


