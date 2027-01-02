# Indexes & Derived Segments

## At a Glance

RizzDB supports five index families over a single MVCC commit stream, split cleanly into **two
storage architectures**:

1. **Authoritative LSM table trees** — primary keys and ordered secondary indexes (plain, partial,
   and expression) live inside the table's LSM store as `Tree::Index(IndexId)` and stay in lockstep
   with `Tree::Rows` at every snapshot (**zero row recheck**).
2. **Manifest-registered derived segments (`.seg`)** — multi-column/banded bitmaps, dynamic JSON
   path bitmaps, and 64-bit BM25 full-text indexes live in immutable `.seg` files orchestrated by
   one generic `SegmentedIndexStore<F>`, maintained via bounded in-memory signed deltas and
   flushed/merged in the background.

```mermaid
flowchart LR
    commit["MVCC Commit Stream"] --> lsm["Authoritative Table LSM\nTree::Rows + Tree::Index(id)\n(PK & Ordered indexes)"]
    commit -- "bounded signed deltas" --> active["Active + Frozen Deltas\n(MemoryClass::IndexDelta)"]
    active -- "flush (> 4 MiB)" --> segd["Delta .seg files\n(max 4 per index)"]
    segd -- "merge (> 2% base)" --> segb["Base .seg file\n(Bitmap / JsonBitmap / FTS)"]
    segd --> man["MANIFEST\n(KIND_INDEX_SEGMENTS = 6)"]
    segb --> man
    lsm --> man
```

### Core Invariants

1. **Strict snapshot parity:** Ordered indexes agree with `Tree::Rows` at every snapshot (no
   recheck; corrupt runs fail with `Error::StorageCorrupted`); bitmap/JSON bitmaps return candidate
   supersets with dirty-row recheck; FTS overlays all layers for exact MVCC BM25F.
2. **No unmanifested sidecars:** Every `.seg` file is registered in `ManifestV2`, unifying backup,
   `min_replay_from()`, orphan sweep, and `RetireQueue` deletion.
3. **One PK machinery:** Primary keys are catalog-owned ordered unique indexes
   (`Tree::Index(primary_key_index)`); keyless tables pay zero PK storage or sorting overhead.
4. **Pure `IMMUTABLE` index expressions:** One exhaustive `#![no_std]` classifier
   (`BuiltinScalarOp::volatility` + `DataType::is_immutable_cast_to`) gates expression/partial
   indexes against session-dependent or volatile ops (`42P17`).
5. **Bounded online builds & GC capping:** Online index builds never hold the drained DDL lock
   across table scans; LSM GC caps at `min(replay_from)` across live `.seg` indexes.

### Code Map

| Crate | Layer Role | Key Entry Points |
| --- | --- | --- |
| `rizzdb-core` | Index schemas (`IndexDef`, `IndexKind`, `IndexKey`, `IndexExpr`), keys, JSON shredding | [`crates/rizzdb-core/src/key.rs`](../../crates/rizzdb-core/src/key.rs), [`crates/rizzdb-core/src/schema/catalog_expr/mod.rs`](../../crates/rizzdb-core/src/schema/catalog_expr/mod.rs), [`crates/rizzdb-core/src/scalar_op.rs`](../../crates/rizzdb-core/src/scalar_op.rs), [`crates/rizzdb-core/src/json/`](../../crates/rizzdb-core/src/json/) |
| `rizzdb-wire` | Tier-1 `#![no_std]` zero-copy `.seg` wire parsers (`SegHeaderWire`, `SegFooterWire`) | Zero-copy decoders ([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)) |
| `rizzdb-funcs` | Pure scalar expression evaluation shared with executor & catalog | `rizzdb_funcs::index_eval`, `rizzdb_funcs::expr_eval::eval_scalar_tree` |
| `rizzdb-index` | Ordered bookkeeping, facet algebra, `.seg` codecs & family evaluators | [`crates/rizzdb-index/src/segment/container.rs`](../../crates/rizzdb-index/src/segment/container.rs), [`merge.rs`](../../crates/rizzdb-index/src/segment/merge.rs), [`json_bitmap/`](../../crates/rizzdb-index/src/segment/json_bitmap/), [`fulltext/`](../../crates/rizzdb-index/src/segment/fulltext/) |
| `rizzdb-seg` | Generic `SegmentedIndexStore<F>` orchestration & `BlockCacheAdapter` | [`crates/rizzdb-seg/src/lib.rs`](../../crates/rizzdb-seg/src/lib.rs) (`DerivedIndexStore`) |
| `rizzdb-store` | `Tree::Index` maintenance inside `LsmAuthority` & unified `TableReader` | [`crates/rizzdb-store/src/table.rs`](../../crates/rizzdb-store/src/table.rs) |

*Related specs:* [architecture.md](architecture.md) · [storage-and-wal.md](storage-and-wal.md) ·
[mvcc-and-transactions.md](mvcc-and-transactions.md) · [memory-and-io.md](memory-and-io.md) ·
[query-execution.md](query-execution.md)

---

## 1. Index Taxonomy

| `IndexKind` | Storage Authority | Read Contract | Uniqueness | Maintainer |
| --- | --- | --- | --- | --- |
| Primary key (`Ordered`, `unique: true`) | `Tree::Index(pk_id)` in table LSM | Exact snapshot, zero recheck | FCW at write + commit | `rizzdb-store` (`LsmAuthority`) |
| `Ordered` (plain, partial, expression) | `Tree::Index(id)` in table LSM | Exact snapshot, zero recheck | Optional FCW (`NULL` distinct) | `rizzdb_index::ordered`, `rizzdb-store` |
| `Bitmap` (1–16 `NOT NULL` cols + `Bands`) | `.seg` (`IndexSegmentFamily::Bitmap`) | Candidate superset + dirty recheck | No | `rizzdb_index::segment`, `rizzdb-seg` |
| `JsonBitmap` (single `Json` col) | `.seg` (`IndexSegmentFamily::JsonBitmap`) | Candidate superset + dirty recheck | No | `rizzdb_index::segment::json_bitmap`, `rizzdb-seg` |
| `Fulltext` (1–16 `Text`/`Json` cols) | `.seg` (`IndexSegmentFamily::Fulltext`) | Exact MVCC multi-layer overlay | No | `rizzdb_index::segment::fulltext`, `rizzdb-seg` |

*Rationale:* [ADR-0041](../adr/0041-foundation-crate-and-index-crate.md),
[ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md),
[ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md).

---

## 2. Primary Keys & Keyless Tables

Physical row identity is an internal monotonic 8-byte `RowId` (`Tree::Rows: RowId -> row`). Primary
keys are optional (`0..=16` columns) and consolidated onto the ordered unique index machinery
([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)):

- **Catalog-owned PK index:** `TableDef` keeps `primary_key: Vec<ColumnId>` (O(1) `NOT NULL`,
  `PrimaryKeyChanged`, blob exclusion, default `FOREIGN KEY` target) and
  `primary_key_index: Option<IndexId>` (`primary_key_index.is_some() == !primary_key.is_empty()`).
  Creating/truncating a keyed table allocates `pk_id` first, names it `<table_name>_pkey`
  (auto-disambiguated), and commits atomically via `CatalogChange::CreateTableWithIndexes`
  (`IndexKind::Ordered`, `desc: all false`, `unique: true`, `predicate: None`).
- **Keyless tables:** `primary_key_index: None` allocates zero index trees, pays zero
  memtable/flush/compaction/cache cost for keys, and skips PK sorting in direct-run `bulk_load`.
  Multiset duplicates commit cleanly while `RowId` FCW still guards concurrent updates/deletes;
  PK-only embedded APIs (`get_by_pk`, `scan_range`) return `Error::InvalidQuery`.
- **Unified reads & caching:** `TableReader`
  ([`crates/rizzdb-store/src/table.rs`](../../crates/rizzdb-store/src/table.rs), 11 methods) serves
  PK and ordered-index reads via `index_get_projected`, `index_probe`, `index_probes`, and
  `index_entries*`. `RowCache` activates when `index == def.primary_key_index`; misses use
  zero-allocation `prefix_probe` / `multi_prefix_probe` in `rizzdb-lsm` without a `MergeCursor`.

<details>
<summary>Catalog protection, key cap & persisted format gates</summary>

- `IndexDef::is_primary_key_of(table)` lets `IndexDef::validate` permit the PK index while rejecting
  user indexes duplicating all PK columns. Standalone `DROP INDEX` on `primary_key_index` is
  forbidden (allowed only inside a `CatalogChange::Batch` with `DropTable`); `DROP COLUMN` rejects
  PK columns before `ColumnInUse`.
- `pg_catalog` and `information_schema` expose the real `IndexDef` without synthetic `_pkey` rows. A
  live authority never detaches its PK tree on `DROP`/`TRUNCATE` so pre-drop snapshots finish.
- Direct-run `bulk_load` builds `Tree::Index(pk_id)` runs directly when no secondary indexes exist.
  Encoded PKs cap at `MAX_ENCODED_KEY_BYTES - ROW_SUFFIX = 16,376` bytes (`16 KiB - 8`).
  `MANIFEST_V10_MAGIC` (`RZMAN\0\0\x0a`), WAL `SEGMENT_FORMAT = 9`, and payload
  `FORMAT_VERSION = 10` persist `primary_key_index`, structured `(schema, name)` catalog names (with
  bare `IndexDef::name` scoped by parent table schema), first-class `SequenceId`, and unified
  `CatalogExpr` IR; older directories fail with `Error::UnsupportedFormat`.

</details>

---

## 3. Ordered Secondary Indexes

An ordered index is an authoritative LSM tree (`Tree::Index(IndexId)`) inside its table
([ADR-0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md),
[ADR-0014](../adr/0014-lsm-row-store.md)). All trees of a table share one memtable generation,
freeze/flush, manifest edit, `BlockCache`, compaction pipeline, `replay_from`, and reader root —
**no row recheck is needed**, and corrupt index runs fail with `Error::StorageCorrupted`.

- **Uniqueness & FCW ([ADR-0005](../adr/0005-snapshot-isolation-first-committer-wins.md),
  [ADR-0017](../adr/0017-conflict-table-and-two-horizons.md)):** Checked on prefix `enc(k1, …, kn)`
  (`NULL` tuples distinct; canonical `NaN == NaN`). At write time, `TxnIndexes`
  (`rizzdb_index::ordered`) probes the snapshot (`prefix_probe`, skipping own rewritten rows) and a
  per-index own-write tuple map (`Error::UniqueViolation { table, index }`). At commit,
  `ConflictTable` records taken/freed tuples (`KeySpace::Index*`, mapping PK conflicts to
  `ConflictTarget::Key`) and aborts concurrent takers with `Error::WriteConflict`.
- **Delta capture & `index_version`:** First row mutation in a txn caches superseded committed keys;
  `prepare` emits `IndexDelta`s (tombstone old + put new) only on change. WAL replay recomputes
  deltas from old/new images. `CreateIndex`, `DropIndex`, and `IndexFailed` bump `index_version` so
  stale writers retry via `Error::SchemaChanged`.
- **Partial & expression indexes (`IndexKind::Ordered`):** Carries `keys: Vec<IndexKey>`
  (`Column(ColumnId)` or `Expr { expr: IndexExpr, data_type: DataType }`, where `IndexExpr` aliases
  `CatalogExpr` in
  [`catalog_expr/mod.rs`](../../crates/rizzdb-core/src/schema/catalog_expr/mod.rs)),
  `desc: Vec<bool>`, `unique: bool`, and `predicate: Option<IndexExpr>`. `predicate` runs first
  (`FALSE`/`NULL` skips key evaluation, length checks, and uniqueness claims). A shared strong 3VL
  implication checker (`query_filter => idx_pred`) gates planner selection
  ([ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)) and `ON CONFLICT`
  arbiter inference.

<details>
<summary>Key encoding, Interval lossless trailer, NULL placement & IMMUTABLE purity</summary>

- **Entry layout & codecs
  ([`crates/rizzdb-core/src/key.rs`](../../crates/rizzdb-core/src/key.rs)):** Each live row writes
  `enc(k1, …, kn) || seq_be_8` (`1..=16` keys; `seq_be_8` = big-endian `RowId.sequence`). Format-3
  index runs prefix-compress keys, use optional LZ4, and reconstruct `RowId` from trailing key
  bytes; Bloom filters hash `enc(k1, …, kn)`. Nullable components prefix `0x00`/`0x01`;
  `Float64`/`Float32` use canonical IEEE BE bits (single canonical `NaN` last, no `-0.0`); `DESC`
  bitwise-inverts (`!b`) every byte for mixed-direction `ORDER BY … LIMIT`.
- **Supported types & lossless `Interval`:** Scalars, `DataType::Array(T)` (`T != Json`), `Time`,
  `Enum` (`sort_order: i64`), and `Interval` (16-byte sign-flipped `span_micros` sort key plus an
  unflipped 8-byte `(months, days)` lossless trailer per non-NULL `Interval`/`Interval[]` element
  after sort columns and before the 8-byte `RowId`, enabling lossless `IndexOnly` decode,
  `MIN`/`MAX`, `VERIFY`, and bounded `Key::index_sort_prefix` unique probes while preserving `.run`
  format 4 and `'1 mon' = '30 days'` equivalence).
- **NULL placement & covering:** `Order` carries `Asc`, `Desc`, `AscNullsLast`, `DescNullsFirst`
  (SQL defaults: `ASC -> AscNullsLast`, `DESC -> DescNullsFirst`). `ORDER BY … LIMIT` pushdown on
  nullable keys runs only when byte-encoded `NULL` placement (`0x00` `ASC`, `0xFF` `DESC`) matches
  `NULLS FIRST`/`LAST`. No `INCLUDE` payload columns exist (`0A000`); extra columns fetch via
  batched `multi_get`.
- **Typed IR & `IMMUTABLE` purity (`42P17`):** `CatalogExpr` binds `ColumnId`s, `EnumVal`,
  `SequenceId`, and `BuiltinScalarOp` ([`scalar_op.rs`](../../crates/rizzdb-core/src/scalar_op.rs)),
  preserving renames/rewrites while encoding identically on wire (`ExprContext::Index` forbids tags
  `14..=16` and volatile/catalog ops;
  [ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md),
  [ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)). Bounds:
  `MAX_INDEX_EXPR_DEPTH = 64`, `MAX_INDEX_EXPR_NODES = 256`; bare `(col)` normalizes to
  `IndexKey::Column`; expression keys encode as nullable `IndexColumn`s. Exhaustive
  `BuiltinScalarOp::volatility` + `DataType::is_immutable_cast_to` over
  `ArgType::{Known, Null, Unknown}` (zero `_ =>` arms) rejects subqueries, aggregates, windows,
  parameters, `ArgType::Unknown`, `STABLE`/`VOLATILE` ops, session-TZ casts/comparisons, and
  `EnumDef`-label casts (including `QUOTE_IDENT` and `||`) with
  `SchemaErrorKind::InvalidObjectDefinition`
  ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)).
  `rizzdb_funcs::index_eval`, `rizzdb_funcs::catalog_eval`, and `rizzdb_exec::expr` share
  `rizzdb_funcs::expr_eval::eval_scalar_tree` over `&dyn Resources` (fixed-UTC catalog-free
  `PURE_RC` for indexes, carrying static column types for `ARRAY[null_array_col]` `2202E` parity).
- **Maintenance, catalog & `pg_catalog`:** `IndexDef::referenced_columns()` drives `Patch` tracking,
  blob resolution ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)), backfill
  projection, `DROP COLUMN`, and `ALTER COLUMN TYPE`. Catalog tags: `2` (all `ASC`), `4`
  (`desc_mask: u16`), `6` (partial/expression, `CATALOG_KIND_VERSION_14 = 14`). `pg_index` reports
  `indkey = 0` for expression slots, `indoption = 0x0003` (`DESC | NULLS FIRST`), and deparsed
  `indexprs`/`indpred`; partial/expression unique indexes are excluded from `pg_constraint` and FK
  backing. Untargeted `ON CONFLICT DO NOTHING` enforces all matching partial/expression unique
  indexes.

</details>

---

## 4. Online Ordered Index Build, Failure & Drop

Online builds avoid holding the drained DDL lock across table scans
([ADR-0019](../adr/0019-lock-hold-invariant.md),
[ADR-0023](../adr/0023-group-commit-and-watermarks.md)):

```mermaid
stateDiagram-v2
    [*] --> Building : "1. CreateIndex at T0\n(write-only > T0; reads NotCovered)"
    Building --> Backfilled : "2. Backfill scan at S >= T0\n(stamp T0 into last level + manifest)"
    Backfilled --> Validating : "3. O(1) complete(i) at F\n(unique scan at visible_ts >= F)"
    Validating --> IndexReady : "4. Drained IndexReady at T1"
    Building --> IndexFailed : "Non-retryable error\n(CatalogChange::IndexFailed)"
    Validating --> Dropped : "Duplicate found\n(DropIndex + UniqueViolation)"
```

<details>
<summary>Step-by-step online build, recovery & drop invariants</summary>

1. **`CreateIndex` at `T0` (`Building`):** Drained DDL (`ApplySink::index_added`) enables write-only
   maintenance of `Tree::Index(id)` for commits `> T0` (and replay). Reads return `NotCovered`
   (table fallback).
2. **Backfill at `T0` (`StorageTask::Build`):** Scans at `S >= T0` within memory bounds, spills
   sorted temp runs, and merges them into the **last level** stamped `T0` (older than all write-only
   entries `> T0`). While `Building`, compaction skips the level above the reserved last level and
   **never elides tombstones**. A flushing checkpoint raises `replay_from` to `T0` before one
   manifest edit installs the runs and sets `Backfilled`.
3. **Completion flag (`F`) & validation:** An O(1) commit-section step sets `complete(i)` and
   records `F` (last assigned `commit_ts`). Writers whose probe predated `complete(i)` and claim a
   tuple retry via `Error::SchemaChanged`. Unique indexes wait until `visible_ts >= F`, scan once at
   `V = visible_ts` for duplicate non-NULL prefixes, and on duplicates commit `DropIndex` and record
   `Error::UniqueViolation` for `Engine::wait_index_ready`.
4. **`IndexReady` at `T1` & failure handling:** Commits `IndexReady { index }` in a drained section
   (recovery resumes `Backfilled` at step 3, restarts earlier states). Non-retryable errors (e.g.,
   `StorageCorrupted`) commit `CatalogChange::IndexFailed { index, reason }` (tag `10`), detaching
   the tree (`ApplySink::index_dropped`, bumping `index_version`) while keeping the definition until
   `DROP INDEX` (`wait_index_ready` returns `Error::IndexBuildFailed`). Transient I/O errors retry
   with backoff.
5. **SQL, transactional DDL & drops:** SQL `CREATE [UNIQUE] INDEX` waits via `wait_index_ready` (50
   ms cancel slices) and drops incomplete indexes on failure/cancel. `CREATE`/`DROP INDEX` support
   transactional DDL overlays and savepoints
   ([ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)). `DropIndex` bumps
   `index_version`, returns `NotCovered` for all snapshots (open `ChunkedRead`s keep their root),
   and retires dropped runs once unreferenced. Index IDs are never reused.

</details>

---

## 5. Derived Index Segment Architecture (`.seg`)

Bitmap, JSON path bitmap, and full-text indexes share one manifest-registered `.seg` container
([`container.rs`](../../crates/rizzdb-index/src/segment/container.rs)) and one generic orchestrator
(`SegmentedIndexStore<F: SegmentFamily>` + object-safe `DerivedIndexStore` in
[`crates/rizzdb-seg`](../../crates/rizzdb-seg), enrolled in `REGULATED_TRAITS`;
[ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md),
[ADR-0035](../adr/0035-resident-projections-retired.md),
[ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

### Shared `.seg` Container Layout

```text
[0..8]         Magic: "RZSEG\0\0\x01"
[8..meta]      Data blocks: [payload bytes][crc32c(payload): u32 LE] ...
[meta..eof-48] Family metadata (covered by footer.meta_crc)
[eof-48..eof]  48 B footer: meta_offset(8) | meta_len(4) | meta_crc(4) | row_count(8)
               | max_ts(8) | block_count(4) | flags([family_tag, is_base, 0, 0])
               | "RZSF"(4) | footer_crc(4, CRC-32C over 0..44)
```

### Signed Delta, Merge & Build Lifecycle

- **Wait-free snapshots:** Reads combine `base + deltas + frozen + active` without blocking commits.
  Commit preparation extracts old/new values outside `CommitSection` (no resident per-row
  latest-value table).
- **Delta freeze & merge ([`merge.rs`](../../crates/rizzdb-index/src/segment/merge.rs)):** Active
  deltas (`MemoryClass::IndexDelta`) freeze at `DEFAULT_MAX_DELTA_BYTES` (`4 MiB`; floors `64 KiB`
  bitmap / `32 KiB` FTS & JSON via `derived_max_delta_bytes`). Above `MAX_DELTA_SEGMENTS = 4`,
  deltas compact among themselves unless
  `sum(delta.row_count) * 100 > base.row_count * BASE_MERGE_THRESHOLD_PCT` (`2%`), which triggers a
  streaming k-way base merge pruning settled dirty rows.
- **Retryable build states (`BuildState<F>`):** `Live` <-> `ActiveScan { scan_ts, staged_deltas }`
  (gated by `CloseState::enter()`; `run_clean_run_waves` holds `wave_guard` across shard
  serialization; spills temp `.seg` files via generation/size-tiered `O(N log_F N)` `TempSegSpill`
  with `SPILL_MERGE_FANIN = 8` and `FilePool::forget` cleanup) <->
  `PendingRetry { next_retry, attempts }` (on transient/`ENOSPC` errors, drops `SnapshotPin` +
  buffered deltas and retries after backoff).

<details>
<summary>Zero-copy I/O, manifest ops, lock order & recovery details</summary>

- **Zero-copy, pooled & metered I/O:** `SegHeaderWire`, `SegFooterWire`, and `SegBlockTrailerWire`
  decode via `zerocopy` in `rizzdb-wire`
  ([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md)). `SegWriter` buffers 64
  KiB and poisons on VFS error. `open_segment_in` verifies header, footer, manifest `footer_crc`,
  and metadata CRC before registering `SegmentFile::Pooled` in `FilePool`
  ([ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)). Segment readers
  (`open_in`, `read_at_in`, `read_*_uncached_in`) thread explicit `MemoryClass` (`Query` on reads,
  `MaintenanceRecovery` on compaction, recovery, and verification) through roaring and block
  decoders ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
- **Exhaustive semantic `.seg` verification (`verify_all_blocks_cancellable`):** Streams every block
  uncached under `MemoryClass::MaintenanceRecovery` without mutating caches, validating beyond
  CRC-32C: **Bitmap** (`live_ins`/`live_del` disjointness, base `row_count`, `BANDS` key domain
  `0..=bounds.len()`, `add_distinct_values`/`add_total_rows`, and single-pass `O(depth)`-RAM
  `level_trees` bitmap equality against leaf unions in
  [`bitmap_codec.rs`](../../crates/rizzdb-index/src/segment/bitmap_codec.rs)); **JsonBitmap**
  (`live_ins`/`live_del` disjointness, base `row_count`, recomputed `type_mask` per entry,
  `path_count`, and `value_count` in
  [`json_bitmap/format.rs`](../../crates/rizzdb-index/src/segment/json_bitmap/format.rs)); and
  **Fulltext** (`doc_len_dir` `count`/`dense`, 128-doc `sub_min_dl`, `min_dl`, `global_min_dl`, base
  corpus totals, cross-block term ordering, exact recomputed `BlockBloom`, `vocab_size`,
  `df`/`max_tf >= 1`, `extra_tf ⊆ bm`, `n_pos > 0`, strictly ascending positions, `O(1)`-RAM 1:1
  `positions` <-> `all` posting parity, `title.bm ⊆ all.bm`, and `tf_title <= tf_all` in
  [`fulltext/format/verify.rs`](../../crates/rizzdb-index/src/segment/fulltext/format/verify.rs)).
- **Manifest & cache:** `KIND_INDEX_SEGMENTS = 6` and `OP_INDEX_SEGMENTS = 6` (`Set`, `Flush`,
  `Merge`, `RaiseReplayFrom`, `Remove`) register `.seg` files in `ManifestV2`
  ([ADR-0036](../adr/0036-manifest-edit-log.md)), unifying backup, `min_replay_from()`, orphan
  sweep, and `RetireQueue` (`FilePool::forget` in `Drop` before unlink). `BlockCacheAdapter`
  ([`crates/rizzdb-seg/src/lib.rs`](../../crates/rizzdb-seg/src/lib.rs)) caches decoded blocks in
  `BlockCache` ([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)). Both
  `install_created_manifest` and Step 5b `rebuild_missing_seg` clear any stale `EditOp::Derived`
  entry for all segment families.
- **Locks, GC & recovery:** Lock order: `io_lock` (ascending `IndexId`; background uses
  `try_lock_io()`) -> `manifest` -> leaf `state` (`CommitSection` touches only leaf `state`).
  `prepare_for_writes_excluding` sorts/dedups pre-image `RowId`s and coalesces sub-batches per
  `IndexId`. `DROP` sets `st.dropped = true` in `CommitSection` before manifest `Remove`.
  `cap_gc_horizon` caps LSM GC at `min(replay_from)` across live derived indexes; maintenance
  unblocks horizons via flush or `RaiseReplayFrom`. Recovery (`RecoveredSegMap`) checks
  `SegmentMonotonicityError`, loads manifest `.seg` metadata, scales `replay_spill_bytes`
  dynamically across active derived indexes while metering deltas under `MaintenanceRecovery`,
  cleans up un-installed `seg.spilled` files on `Drop`, and replays WAL from `replay_from` without
  table scans; on `ENOSPC`, delta-flush failures retain `active` in RAM with unchanged `replay_from`
  and base rebuilds enter `PendingRetry`.

</details>

---

## 6. Bitmap & Facet Indexes

`IndexKind::Bitmap { columns: Vec<BitmapColumn> }` indexes 1–16 live `NOT NULL` columns
(`MAX_BITMAP_COLUMNS = 16`) sharing one `.seg` store, root capture, and commit apply
([ADR-0008](../adr/0008-bitmap-index-candidate-superset.md)):

- **Superset & dirty-only-on-change:** Each position stores sorted `(Value, Candidates)` 64-bit
  roaring bitmaps and `dirty_by_ts` sets. Clean rows (`∉ D`) answer exact membership/counts for any
  covered snapshot (`lower <= read_ts`) without row fetches; `Patch` skips unnamed positions, and
  updates with `old_code == new_code` emit neither deltas nor dirty entries.
- **Bands & level-trees (`FORMAT_VERSION = 2`):** Bandable types (`Int64`, `Decimal`, `Date`,
  `Timestamp`, `Time`) accept `Bands` (1–255 ascending bounds; SQL `BANDS (...)`) mapping
  `v -> count(bound <= v)` (`Value::Int64`). Base `.seg` files stream-build bottom-up summary
  bitmaps (`LEVEL_FANOUT = 4`, `TARGET_BLOCK_BYTES = 32 KiB` per leaf) in `O(log N)` RAM, answering
  contiguous ranges (`BitmapSegmentReader::range_union`, `FacetSelect::range`, interior `BANDS`,
  excluding `Value::Null`) in `O(log N)` cached reads (<= 2 edge leaf blocks) and estimating
  `range_cardinality_upper_bound` in `O(log K)` with zero I/O.
- **Filtered facets & costing (`rizzdb_index::facets`):** Automatic facet queries rewrite
  `<`/`<=`/`>`/`>=` on banded columns into touched bands plus <= 2 *edge bands* whose out-of-range
  rows enter `FacetRequest::rows_not` (pruned by equality filters; subtracted via a leading ordered
  index when available, else edge-row reads up to half the table). With write-set `W` and
  `X = W ∪ ⋃D`, clean rows outside `X` count directly from bitmaps; only
  `R = ((X − W) ∩ (⋃_c E_c ∪ E_all)) ∪ W` is fetched once (`multi_get`) and combined with `W`.
  `choose_bitmap_vs_scan` and `rizzdb-exec` cost bitmap scans against `RowScan`/`TableColumnsScan`
  ([ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)); `facet_rows_after`
  provides `O(limit)` keyset pagination.

---

## 7. JSON Dynamic Subcolumns & JSON Path Indexing

- **SQL path operators & streaming parser (`rizzdb-sql`,
  [`rizzdb-core/src/json/`](../../crates/rizzdb-core/src/json/)):** Supports `->`, `->>`,
  `JSON_EXTRACT`, typed accessors (`JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL`), `CAST`/`::`,
  and `col.key` sugar resolved in `SqlBinder` at any subquery depth
  ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)). Zero-copy streaming
  extraction and `TrackedVec`-backed flat `JsonTape` avoid DOM amplification
  ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
- **Columnar dynamic subcolumns (`Encoding::JsonShredded`, byte 9;
  [ADR-0015](../adr/0015-column-primary-tables.md)):** Column-primary flushes/compactions flatten
  objects to depth 8 (skipping `.`/`\0` keys) and shred up to `MAX_SHREDDED_PATHS = 128` single-type
  scalar paths (`Int64`, `Float64`, `Bool`, `Text`) into nested `ValueChunk`s with per-path `Zone`s
  plus a minimal `residual` `ValueChunk` (`residual_len = 0` when empty). Reconstruction is
  byte-for-byte lossless against canonical `Json::parse` and bounded by `MAX_DECOMPRESSED_BYTES` via
  `BoundedDecodeSink`. `LsmColumnScan` binary-searches the directory, prunes groups via subcolumn
  `Zone`s (returning all-`NULL` in O(1) when absent with empty residual), and decodes only requested
  paths. `ANALYZE` collects `JsonbPathStats` (MCV, `ndistinct`, histograms, `untracked_frac`) for
  planner costing.
- **JSON path bitmaps (`IndexKind::JsonBitmap`):** `CREATE INDEX … USING BITMAP (json_col)` stores
  `JsonKey(path, typed_scalar) -> Candidates` in `.seg` files
  ([`segment/json_bitmap/`](../../crates/rizzdb-index/src/segment/json_bitmap/)) with `type_mask`,
  `overflow_any_{add,del}`, and `dirty_by_ts`. `JsonBitmapSnapshot` enforces `&dyn Resources`
  budgeting/cancellation and feeds `JsonBitmapScan` and `JsonBitmapFacetAggregate`
  ([`BitmapGroupTarget::Json`](../../crates/rizzdb-exec/src/access/bitmap.rs)).

---

## 8. Persistent Full-Text Search & Block-Max WAND

`IndexKind::Fulltext { columns }` indexes 1–16 live `Text` or `Json` columns (`columns[0]` receives
2× title boost; `Json` tokenizes string leaves) as 64-bit `RowId` `.seg` segments
(`IndexSegmentFamily::Fulltext = 2`,
[`crates/rizzdb-index/src/segment/fulltext/`](../../crates/rizzdb-index/src/segment/fulltext/)).

- **MVCC Block-Max WAND, prefix & typo search:** Wait-free `FtsSnapshot` overlays
  `base + deltas + frozen + active` + own writes, summing signed `i64` `doc_count`/`total_doc_len`
  deltas and masking older layers via `written_docs`/`deleted`.
  [`eval/wand.rs`](../../crates/rizzdb-index/src/segment/fulltext/eval/wand.rs) computes exact Okapi
  BM25F (`k1 = 1.2`, `b = 0.75`, `tf = tf_all + tf_title`), bit-identical to brute-force scoring.
  Exact matches borrow postings unless suffixed with `*`; prefix expansion caps at
  `MAX_PREFIX_EXPANSIONS = 64` (`0.75×`). Zero-allocation `Lev1Automaton` (Damerau-Levenshtein-1
  NFA, [`fts/automaton.rs`](../../crates/rizzdb-index/src/fts/automaton.rs)) probes `BlockBloom`
  filters on miss (`0.55×`), reading each surviving block at most once.
- **SQL pushdown (`rizzdb-exec`):** Supports `fts_match(['idx',] query)`,
  `MATCH (c1, ...) AGAINST (query)`, and `bm25(['idx',] [query])`. Pure top-K queries push into
  `FtsIndexScan` (Block-Max WAND fetching `k + o` rows); queries with residual filters/aggregates
  intersect 64-bit `Candidates` first. Unavailable/dropped FTS indexes return `Error::NotCovered`
  (no table-scan fallback).

<details>
<summary>Tokenization & FTS .seg block layout</summary>

- **Tokenization:** Lowercased, diacritic/hyphen-folded, light-English-stemmed tokens
  (`MAX_TOKEN_BYTES = 1,024`) record per-doc `tf_all`/`tf_title`, word-slot `dl`, and positions with
  `FIELD_POS_GAP = 100` between title and body.
- **Dictionary (`PART_DICT_BLOCK = 1`):** 128-term front-coded CRC-32C blocks paired with 128-byte
  (1,024-bit, `k = 5`) `BlockBloom` filters (~2.17% FP, skipping ~98% of absent-term I/O).
- **Singletons & title dedup:** `df == 1, tf == 1` (`FLAG_ALL_SINGLETON`) inlines
  `(doc_id: u64, pos: u32)` directly in the dictionary; `FLAG_TITLE_SAME_AS_ALL` omits duplicate
  title blobs.
- **Postings (`PART_POSTING = 2`) & lazy positions (`PART_POSITIONS = 3`):** Raw 64-bit roaring
  bitmap when `max_tf == 1`, appending delta-varint `(doc_id, tf - 2)` only when `max_tf >= 2`;
  positions load **only** for double-quoted phrases (`"exact phrase"`).
- **Document lengths (`PART_DOC_LENS = 4`):** `DocLenBlock::{Dense, Sparse}` (up to
  `DOC_LEN_BLOCK_DOCS = 4,096` docs) with 128-doc `sub_min_dl` bounds for Block-Max WAND pruning.

</details>
