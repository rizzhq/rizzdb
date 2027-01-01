# Indexes & Derived Segments

RizzDB implements two architectural index classes over a single MVCC commit stream: **authoritative
table trees** (primary keys and ordered secondary indexes maintained synchronously with each table's
LSM runs) and **manifest-registered derived segments** (multi-column/banded bitmaps, dynamic JSON path
bitmaps, and 64-bit BM25 full-text indexes maintained via bounded signed deltas and immutable `.seg`
files).

See also: [Architecture](architecture.md), [Storage & WAL](storage-and-wal.md),
[MVCC & Transactions](mvcc-and-transactions.md), [Memory & I/O](memory-and-io.md),
[Query Execution](query-execution.md).

## 1. Index Taxonomy & Crate Boundaries

| `IndexKind` | Storage Authority | Read Contract | Uniqueness | Maintainer |
| --- | --- | --- | --- | --- |
| Primary key (`Ordered`, `unique: true`) | `Tree::Index(pk_id)` in table LSM | Exact snapshot, zero recheck | FCW at write + commit | `rizzdb-store` (`LsmAuthority`) |
| `Ordered` (plain, partial, expression) | `Tree::Index(id)` in table LSM | Exact snapshot, zero recheck | Optional FCW (`NULL` distinct) | `rizzdb_index::ordered`, `rizzdb-store` |
| `Bitmap` (1–16 `NOT NULL` cols + `Bands`) | `.seg` (`IndexSegmentFamily::Bitmap`) | Candidate superset + dirty recheck | No | `rizzdb_index::segment`, `rizzdb-seg` |
| `JsonBitmap` (single `Json` col) | `.seg` (`IndexSegmentFamily::JsonBitmap`) | Candidate superset + dirty recheck | No | `rizzdb_index::segment::json_bitmap`, `rizzdb-seg` |
| `Fulltext` (1–16 `Text`/`Json` cols) | `.seg` (`IndexSegmentFamily::Fulltext`) | Exact MVCC multi-layer overlay | No | `rizzdb_index::segment::fulltext`, `rizzdb-seg` |

Crate ownership ([ADR-0041](../adr/0041-foundation-crate-and-index-crate.md)): `rizzdb-core` owns schemas
(`IndexDef`, `IndexKind`, `IndexKey`, `IndexExpr`, `Bands`), order-preserving keys ([`key.rs`](../../crates/rizzdb-core/src/key.rs)), and JSON
shredding; `rizzdb-wire` owns `#![no_std]` zero-copy `.seg` parsers
([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md),
[ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)); `rizzdb_funcs::index_eval`
evaluates pure index expressions; `rizzdb-index` owns ordered-index bookkeeping, facet algebra, `.seg`
codecs, and family evaluators; `rizzdb-seg` owns generic `SegmentedIndexStore<F>` orchestration;
`rizzdb-store` maintains `Tree::Index` inside `LsmAuthority`.

## 2. Primary Keys & Keyless Tables

Physical row identity is an internal monotonic 8-byte `RowId` (`Tree::Rows: RowId -> row`). Primary keys
are optional (`0..=16` columns) and consolidated onto the ordered unique index machinery
([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)):

- **Catalog-owned PK index:** `TableDef` keeps `primary_key: Vec<ColumnId>` (O(1) `NOT NULL`,
  `PrimaryKeyChanged`, blob exclusion, default `FOREIGN KEY` target) and `primary_key_index: Option<IndexId>`
  (`primary_key_index.is_some() == !primary_key.is_empty()`). Creating/truncating a keyed table allocates
  `pk_id` first, names it `<table_name>_pkey` (auto-disambiguated), and commits atomically via
  `CatalogChange::CreateTableWithIndexes` (`IndexKind::Ordered`, `desc: all false`, `unique: true`,
  `predicate: None`).
- **Keyless tables:** `primary_key_index: None` allocates zero index trees, pays zero memtable/flush/compaction/cache
  cost for keys, and skips PK sorting in direct-run `bulk_load`. Multiset duplicates commit cleanly while
  `RowId` FCW still guards concurrent updates/deletes; PK-only embedded APIs (`get_by_pk`, `scan_range`)
  return `Error::InvalidQuery`.
- **Catalog protection:** `IndexDef::is_primary_key_of(table)` lets `IndexDef::validate` permit the PK index
  while rejecting user indexes duplicating all PK columns. Standalone `DROP INDEX` on `primary_key_index` is
  forbidden (allowed only inside a `CatalogChange::Batch` with `DropTable`); `DROP COLUMN` rejects PK columns
  before `ColumnInUse`. `pg_catalog` and `information_schema` expose the real `IndexDef` without synthetic
  `_pkey` rows. A live authority never detaches its PK tree on `DROP`/`TRUNCATE` so pre-drop snapshots finish.
- **Unified reads, cache & formats:** `TableReader` ([`crates/rizzdb-store/src/table.rs`](../../crates/rizzdb-store/src/table.rs), 11 methods) serves
  PK and ordered-index reads via `index_get_projected`, `index_probe`, `index_probes`, and `index_entries*`.
  `RowCache` activates when `index == def.primary_key_index`; misses use zero-allocation `prefix_probe` /
  `multi_prefix_probe` in `rizzdb-lsm` without a `MergeCursor`. Direct-run `bulk_load` builds `Tree::Index(pk_id)`
  runs directly when no secondary indexes exist. Encoded PKs cap at `MAX_ENCODED_KEY_BYTES - ROW_SUFFIX = 16,376`
  bytes (`16 KiB - 8`). `MANIFEST_V10_MAGIC` (`RZMAN\0\0\x0a`), WAL `SEGMENT_FORMAT = 9`, and payload
  `FORMAT_VERSION = 10` persist `primary_key_index`, structured `(schema, name)` catalog names
  (with bare `IndexDef::name` scoped by parent table schema), first-class `SequenceId`, and unified
  `CatalogExpr` IR; older directories fail with `Error::UnsupportedFormat`.

## 3. Ordered Secondary Indexes

An ordered index is an authoritative LSM tree (`Tree::Index(IndexId)`) inside its table
([ADR-0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md),
[ADR-0014](../adr/0014-lsm-row-store.md)). All trees of a table share one memtable generation, freeze/flush,
manifest edit, `BlockCache`, compaction pipeline, `replay_from`, and reader root. Index and row trees agree
at every snapshot `ts` — **no row recheck is needed**. Corrupt index runs fail the table with
`Error::StorageCorrupted` (never rebuilt).

### Key Encoding & Run Format

- **Entry layout:** Each live row writes `enc(k1, …, kn) || seq_be_8` (`1..=16` keys; `seq_be_8` is
  `RowId.sequence` big-endian). Unique per-row keys need no duplicate lists. Format-3 index runs use
  key-prefix compression, optional LZ4 blocks, and omit the redundant 8-byte owner value on puts
  (reconstructing `RowId` from trailing key bytes). Every run's Bloom filter hashes prefix `enc(k1, …, kn)`.
- **Component codecs ([`crates/rizzdb-core/src/key.rs`](../../crates/rizzdb-core/src/key.rs)):** Nullable components prefix `0x00` (`NULL`) or
  `0x01` (present). `Float64`/`Float32` use canonical IEEE big-endian bits (one canonical `NaN` sorting last,
  no `-0.0`; non-negative flips sign bit, negative flips all bits). `DESC` components bitwise-invert (`!b`)
  every byte for mixed-direction `ORDER BY … LIMIT` via forward (`first(N)`) or reverse (`last(N)`) scans.
  Supported types: scalars, `DataType::Array(T)` (`T != Json`), `Time`, `Interval` (16-byte
  sign-flipped `span_micros` sort key plus an unflipped 8-byte `(months, days)` lossless trailer per
  non-NULL `Interval`/`Interval[]` element placed after all sort columns and before the trailing
  8-byte `RowId`, enabling lossless `IndexOnly` decode, `MIN`/`MAX`, `VERIFY`, and bounded
  `Key::index_sort_prefix` unique probes while preserving `.run` format 4 and `'1 mon' = '30 days'`
  equivalence), and user-defined `Enum` (`sort_order: i64`).
- **NULL placement & covering:** `Order` carries `Asc`, `Desc`, `AscNullsLast`, `DescNullsFirst` (SQL defaults:
  `ASC -> AscNullsLast`, `DESC -> DescNullsFirst`). `ORDER BY … LIMIT` pushdown on nullable keys runs only
  when scan byte-encoded `NULL` placement (`0x00` `ASC`, `0xFF` `DESC`) matches `NULLS FIRST`/`LAST`
  (`NOT NULL` keys match both). No `INCLUDE` payload columns exist (expressions in `INCLUDE` fail `0A000`);
  extra columns fetch via batched `multi_get`.

### Uniqueness, Conflicts & Maintenance

- **FCW uniqueness ([ADR-0005](../adr/0005-snapshot-isolation-first-committer-wins.md),
  [ADR-0017](../adr/0017-conflict-table-and-two-horizons.md)):** Checked on prefix `enc(k1, …, kn)` (`NULL`
  tuples distinct; canonical `NaN == NaN`). At write time, `TxnIndexes` (`rizzdb_index::ordered`) probes the
  snapshot (`prefix_probe`, skipping own rewritten rows) and a per-index own-write tuple map, returning
  `Error::UniqueViolation { table, index }`. At commit validation, `ConflictTable` records taken/freed tuples
  (`KeySpace::Index*`, mapping PK conflicts to `ConflictTarget::Key`) and aborts concurrent takers with
  `Error::WriteConflict`.
- **Old-key capture & `index_version`:** First row mutation in a transaction caches the superseded committed
  version's entry keys; `prepare` emits `IndexDelta`s (tombstone old + put new) only when a key changes. WAL
  replay recomputes deltas from resolved old/new images for the commit's catalog index set. `CreateIndex`,
  `DropIndex`, and `IndexFailed` bump `index_version`; stale writers fail validation with retryable
  `Error::SchemaChanged`.

### Partial & Expression Ordered Indexes

`IndexKind::Ordered` carries `keys: Vec<IndexKey>`, `desc: Vec<bool>`, `unique: bool`, and
`predicate: Option<IndexExpr>`, where `IndexExpr` is an alias for unified `CatalogExpr` and `IndexKey` is
`Column(ColumnId)` or `Expr { expr: IndexExpr, data_type: DataType }`
([`crates/rizzdb-core/src/schema/catalog_expr/mod.rs`](../../crates/rizzdb-core/src/schema/catalog_expr/mod.rs)):

- **Typed `#![no_std]` IR & `IMMUTABLE` purity (`42P17`):** `CatalogExpr` binds stable `ColumnId`s,
  `EnumVal` (`EnumTypeId` + `sort_order`), `SequenceId` (for `CHECK`/`DEFAULT`), and typed `BuiltinScalarOp`
  variants ([`crates/rizzdb-core/src/scalar_op.rs`](../../crates/rizzdb-core/src/scalar_op.rs)), preserving
  `RENAME`/`DROP COLUMN`, `ALTER TYPE RENAME`, `TRUNCATE`, and `ALTER TABLE` slot remapping while encoding
  identically on the wire as canonical uppercase names (`ExprContext::Index` forbids tags `14..=16` and
  volatile/catalog ops; [ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md),
  [ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)). Bounds:
  `MAX_INDEX_EXPR_DEPTH = 64`, `MAX_INDEX_EXPR_NODES = 256`; bare `(col)` normalizes to `IndexKey::Column`;
  expression keys encode as nullable `IndexColumn`s. One exhaustive `#![no_std]` volatility classifier
  (`BuiltinScalarOp::volatility` + exhaustive `DataType::is_immutable_cast_to` over `ArgType::{Known, Null, Unknown}`,
  with zero `_ =>` wildcard arms) rejects subqueries, aggregates, windows, parameters, `ArgType::Unknown`,
  `STABLE`/`VOLATILE` functions, session-timezone casts/comparisons/array coercions, and `EnumDef`-label
  casts (including implicit text formatting inside `QUOTE_IDENT` and `||`) with
  `SchemaErrorKind::InvalidObjectDefinition`
  ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)). `rizzdb_funcs::index_eval`,
  `rizzdb_funcs::catalog_eval`, and `rizzdb_exec::expr` share one generic tree evaluator
  (`rizzdb_funcs::expr_eval::eval_scalar_tree`) over `&dyn Resources` (fixed-UTC catalog-free `PURE_RC` for
  indexes, carrying static table column types for `ARRAY[null_array_col]` `2202E` parity).
- **Predicate-first maintenance & WAL codec:** `predicate` runs before key expressions; `FALSE`/`NULL` skips
  key evaluation, length checks, and uniqueness claims (releasing claims on `TRUE -> FALSE/NULL`).
  `IndexDef::referenced_columns()` drives `Patch` tracking, blob resolution
  ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)), backfill projection, `DROP COLUMN`,
  and `ALTER COLUMN TYPE` re-validation. Catalog tags: `2` (all `ASC`), `4` (`desc_mask: u16`), and `6`
  (partial/expression, gated by `CATALOG_KIND_VERSION_14 = 14`).
- **`pg_catalog`, planner & `ON CONFLICT`:** `pg_index` reports `indkey = 0` for expression slots,
  `indoption = 0x0003` (`DESC | NULLS FIRST`) for `DESC`, and deparsed `indexprs`/`indpred`; partial and
  expression unique indexes are excluded from `pg_constraint` and FK backing. A shared strong 3VL implication
  checker (`query_filter => idx_pred`) gates planner selection
  ([ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)) and targeted
  `ON CONFLICT (...) [WHERE ...]` arbiter inference; untargeted `ON CONFLICT DO NOTHING` enforces all
  matching partial/expression unique indexes.

## 4. Online Ordered Index Build, Failure & Drop

Online builds avoid holding the drained DDL section across table scans
([ADR-0019](../adr/0019-lock-hold-invariant.md), [ADR-0023](../adr/0023-group-commit-and-watermarks.md)):

1. **`CreateIndex` at `T0` (`Building`):** Drained DDL (`ApplySink::index_added`) enables write-only
   maintenance of `Tree::Index(id)` for commits `> T0` (and replay). Reads return `NotCovered` (table fallback).
2. **Backfill at `T0` (`StorageTask::Build`):** Scans at snapshot `S >= T0` within a memory bound, spilling
   sorted temp runs, and merges them into the **last level** with every entry stamped `T0` (older than all
   write-only entries `> T0`). While `Building`, compaction skips the level above the reserved last level and
   **never elides tombstones**. A flushing checkpoint raises `replay_from` to `T0` before one manifest edit
   installs the runs and sets `Backfilled`.
3. **Completion flag (`F`) & validation:** An O(1) commit-section step sets `complete(i)` and records `F`
   (last assigned commit timestamp). In-flight writers whose probe predated `complete(i)` and take a tuple of
   `i` retry via `Error::SchemaChanged`. Unique indexes wait until `visible_ts >= F`, then scan once at
   `V = visible_ts` for duplicate non-NULL prefixes; duplicates commit `DropIndex` and record
   `Error::UniqueViolation` for `Engine::wait_index_ready`.
4. **`IndexReady` at `T1` & failure handling:** Commits `IndexReady { index }` in a drained section (recovery
   resumes `Backfilled` at step 3, restarts earlier states). Non-retryable build errors (e.g.
   `StorageCorrupted`) commit `CatalogChange::IndexFailed { index, reason }` (tag `10`), detaching the tree
   (`ApplySink::index_dropped`, bumping `index_version`) while keeping the definition until `DROP INDEX`
   (`wait_index_ready` returns `Error::IndexBuildFailed`). Transient I/O errors retry with backoff.
5. **SQL, transactional DDL & drops:** SQL `CREATE [UNIQUE] INDEX` waits via `wait_index_ready` (50 ms cancel
   slices) and drops incomplete indexes on failure/cancel. `CREATE`/`DROP INDEX` support transactional DDL
   overlays and savepoints ([ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)).
   `DropIndex` bumps `index_version`, returns `NotCovered` for all snapshots (open `ChunkedRead`s keep their
   root), and retires dropped runs once unreferenced. Index IDs are never reused.

## 5. Derived Index Segment Architecture

Bitmap, JSON path bitmap, and full-text indexes share one manifest-registered `.seg` lifecycle
([ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md),
[ADR-0035](../adr/0035-resident-projections-retired.md)); no index data lives in LSM data runs and no
unmanifested sidecars exist.

### Shared `.seg` Container & Manifest Registration

All three families write `FileKind::IndexSegment` (`<id:020>.seg`) via [`crates/rizzdb-index/src/segment/container.rs`](../../crates/rizzdb-index/src/segment/container.rs):

```text
[0..8]         Magic: "RZSEG\0\0\x01"
[8..meta]      Data blocks: [payload bytes][crc32c(payload): u32 LE] ...
[meta..eof-48] Family metadata (covered by footer.meta_crc)
[eof-48..eof]  48 B footer: meta_offset(8) | meta_len(4) | meta_crc(4) | row_count(8)
               | max_ts(8) | block_count(4) | flags([family_tag, is_base, 0, 0])
               | "RZSF"(4) | footer_crc(4, CRC-32C over 0..44)
```

- **Zero-copy, pooled & metered I/O:** `SegHeaderWire`, `SegFooterWire`, and `SegBlockTrailerWire` decode via
  `zerocopy` in `rizzdb-wire` ([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md)).
  `SegWriter` buffers 64 KiB and poisons on VFS error. `open_segment` verifies header, footer, manifest
  `footer_crc`, and metadata CRC before registering `SegmentFile::Pooled` in `FilePool`
  ([ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)). Roaring chunks decode through
  `validate_and_deserialize_roaring_metered` (`MemoryClass::Query`; strictly ascending `hi`, non-empty,
  `chunk.max() < 2^16`, [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
- **Manifest & cache:** Manifest record `KIND_INDEX_SEGMENTS = 6` and edit `OP_INDEX_SEGMENTS = 6` (`Set`,
  `Flush`, `Merge`, `RaiseReplayFrom`, `Remove`) register `.seg` files in `ManifestV2`
  ([ADR-0036](../adr/0036-manifest-edit-log.md)), unifying backup, `min_replay_from()`, orphan sweep, and
  deferred `RetireQueue` deletion (`FilePool::forget` in `Drop` before unlink). `BlockCacheAdapter`
  ([`crates/rizzdb-seg/src/lib.rs`](../../crates/rizzdb-seg/src/lib.rs)) caches decoded blocks inside `BlockCache`
  ([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)).

### Unified `SegmentedIndexStore<F>` & Lifecycle

[`crates/rizzdb-seg`](../../crates/rizzdb-seg) consolidates per-family orchestration into `SegmentedIndexStore<F: SegmentFamily>` and
object-safe `DerivedIndexStore` (`REGULATED_TRAITS`,
[ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)):

- **Signed deltas & merge policy ([`crates/rizzdb-index/src/segment/merge.rs`](../../crates/rizzdb-index/src/segment/merge.rs)):** Commit preparation extracts
  old/new values outside `CommitSection` (no resident per-row latest-value table). Commits apply to an active
  delta (`MemoryClass::IndexDelta`), freezing at `DEFAULT_MAX_DELTA_BYTES` (`4 MiB`, floors `64 KiB` bitmap /
  `32 KiB` FTS & JSON via `derived_max_delta_bytes`). Wait-free snapshots read `base + deltas + frozen + active`.
  Each index bounds deltas to `MAX_DELTA_SEGMENTS = 4`; above 4, deltas compact among themselves unless
  `sum(delta.row_count) * 100 > base.row_count * BASE_MERGE_THRESHOLD_PCT` (`2%`), triggering a streaming
  k-way merge into a new base while pruning dirty rows settled below the GC horizon.
- **Retryable build state (`BuildState<F>`):** Transitions across `Live`, `ActiveScan { scan_ts, staged_deltas }`
  (gated by `CloseState::enter()`; spills temp `.seg` files compacted every `SPILL_MERGE_FANIN = 8` via
  `TempSegSpill`, spilling concurrent `> scan_ts` frozen deltas into `staged_deltas`), and
  `PendingRetry { next_retry, attempts }` (on transient/ENOSPC errors, drops `SnapshotPin` + buffered deltas
  and retries from a fresh snapshot after backoff).
- **Locks, GC & recovery:** Lock order: `io_lock` (ascending `IndexId`; background tasks use `try_lock_io()`)
  -> `manifest` -> leaf `state` (`CommitSection` touches only leaf `state`). `DROP` sets `st.dropped = true`
  inside `CommitSection` before manifest `Remove`. `cap_gc_horizon` caps LSM GC at `min(replay_from)` across
  live derived indexes; maintenance unblocks horizons via flush or `RaiseReplayFrom`. Recovery
  (`RecoveredSegMap`) checks monotonicity (`SegmentMonotonicityError`), loads manifest `.seg` metadata, and
  replays WAL from `replay_from` without table scans; on tight-disk `ENOSPC`, delta-flush failures retain
  `active` in RAM with unchanged `replay_from` and base rebuilds enter `PendingRetry`.

## 6. Bitmap & Facet Indexes

`IndexKind::Bitmap { columns: Vec<BitmapColumn> }` indexes 1–16 live `NOT NULL` columns
(`MAX_BITMAP_COLUMNS = 16`) as positions sharing one `.seg` store, root capture, and commit apply
([ADR-0008](../adr/0008-bitmap-index-candidate-superset.md)):

- **Superset & dirty-only-on-change:** Each position stores sorted `(Value, Candidates)` 64-bit roaring
  bitmaps and `dirty_by_ts` sets. Clean rows (`∉ D`) answer exact membership/counts for any covered snapshot
  (`lower <= read_ts`) without row fetches; `Patch` skips unnamed positions, and updates with
  `old_code == new_code` emit neither signed deltas nor dirty entries.
- **Bands & hierarchical level-trees (`FORMAT_VERSION = 2`):** Bandable types (`Int64`, `Decimal`, `Date`,
  `Timestamp`, `Time`) accept `Bands` (1–255 ascending bounds; SQL `BANDS (...)`) mapping
  `v -> count(bound <= v)` (`Value::Int64`). Base `.seg` files stream-build bottom-up summary bitmaps
  (`LEVEL_FANOUT = 4`, `TARGET_BLOCK_BYTES = 32 KiB` per leaf) in `O(log N)` RAM.
  `BitmapSegmentReader::range_union` answers contiguous ranges (`FacetSelect::range`, interior `BANDS`,
  excluding `Value::Null`) in `O(log N)` cached reads (<= 2 edge leaf blocks), and
  `range_cardinality_upper_bound` estimates in `O(log K)` with zero I/O.
- **Range-via-banded-position & filtered facets (`rizzdb_index::facets`):** Automatic facet queries rewrite
  `<`/`<=`/`>`/`>=` on a banded column into touched bands plus <= 2 *edge bands* whose out-of-range rows
  enter `FacetRequest::rows_not` (pruned by equality filters; subtracted via a leading ordered index when
  available, else edge-row reads up to half the table). With write-set `W` and `X = W ∪ ⋃D`, clean rows
  outside `X` count directly from bitmaps; only `R = ((X − W) ∩ (⋃_c E_c ∪ E_all)) ∪ W` is fetched once
  (`multi_get`) and combined with `W`. `choose_bitmap_vs_scan` and `rizzdb-exec` cost bitmap scans against
  `RowScan`/`TableColumnsScan` ([ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md));
  `facet_rows_after` provides `O(limit)` keyset cursor pagination.

## 7. JSON Dynamic Subcolumns & JSON Path Indexing

- **SQL path operators & streaming parser (`rizzdb-sql`, [`rizzdb-core/src/json/`](../../crates/rizzdb-core/src/json/)):** Supports `->`, `->>`,
  `JSON_EXTRACT`, typed accessors (`JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL`), `CAST`/`::`, and
  `col.key` sugar resolved in `SqlBinder` at any subquery depth
  ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)). Zero-copy streaming extraction
  and `TrackedVec`-backed flat `JsonTape` avoid DOM amplification
  ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
- **Columnar dynamic subcolumns (`Encoding::JsonShredded`, byte 9,
  [ADR-0015](../adr/0015-column-primary-tables.md)):** Column-primary flushes/compactions flatten objects to
  depth 8 (skipping `.`/`\0` keys) and shred up to `MAX_SHREDDED_PATHS = 128` single-type scalar paths
  (`Int64`, `Float64`, `Bool`, `Text`) into nested `ValueChunk`s with per-path `Zone`s plus a minimal
  `residual` `ValueChunk` (`residual_len = 0` when empty). Reconstruction is byte-for-byte lossless against
  canonical `Json::parse` and bounded by `MAX_DECOMPRESSED_BYTES` via `BoundedDecodeSink`. `LsmColumnScan`
  binary-searches the directory, prunes groups via subcolumn `Zone`s (returning all-`NULL` in O(1) when
  absent with empty residual), and decodes only requested paths. `ANALYZE` collects `JsonbPathStats` (MCV,
  `ndistinct`, histograms, `untracked_frac`) for planner costing.
- **JSON path bitmaps (`IndexKind::JsonBitmap`):** `CREATE INDEX … USING BITMAP (json_col)` stores
  `JsonKey(path, typed_scalar) -> Candidates` in `.seg` files ([`segment/json_bitmap/`](../../crates/rizzdb-index/src/segment/json_bitmap/)) with `type_mask`,
  `overflow_any_{add,del}`, and `dirty_by_ts`. `JsonBitmapSnapshot` enforces `&dyn Resources` budgeting and
  cancellation and feeds `JsonBitmapScan` and `JsonBitmapFacetAggregate` ([`BitmapGroupTarget::Json`](../../crates/rizzdb-exec/src/access/bitmap.rs)).

## 8. Persistent Full-Text Search & Block-Max WAND

`IndexKind::Fulltext { columns }` indexes 1–16 live `Text` or `Json` columns (`columns[0]` gets 2× title
boost; `Json` tokenizes string leaves) as 64-bit `RowId` `.seg` segments (`IndexSegmentFamily::Fulltext = 2`,
[`crates/rizzdb-index/src/segment/fulltext/`](../../crates/rizzdb-index/src/segment/fulltext/)):

- **Tokenization & `.seg` layout:** Lowercased, diacritic/hyphen-folded, light-English-stemmed tokens
  (`MAX_TOKEN_BYTES = 1,024`) record per-doc `tf_all`/`tf_title`, word-slot `dl`, and positions with
  `FIELD_POS_GAP = 100` between title and body:
  - **128-term front-coded CRC-32C dictionary blocks** (`PART_DICT_BLOCK = 1`) paired with 128-byte
    (1,024-bit, `k = 5`) `BlockBloom` filters (~2.17% FP, skipping ~98% of absent-term I/O).
  - **Inline singletons & title deduplication:** `df == 1, tf == 1` (`FLAG_ALL_SINGLETON`) inlines
    `(doc_id: u64, pos: u32)` in the dictionary; `FLAG_TITLE_SAME_AS_ALL` omits duplicate title blobs.
  - **Postings (`PART_POSTING = 2`) & lazy positions (`PART_POSITIONS = 3`):** Raw 64-bit roaring bitmap when
    `max_tf == 1`, appending delta-varint `(doc_id, tf - 2)` only when `max_tf >= 2`; positions load **only**
    for double-quoted phrases (`"exact phrase"`).
  - **Chunked document lengths (`PART_DOC_LENS = 4`):** `DocLenBlock::{Dense, Sparse}` (up to
    `DOC_LEN_BLOCK_DOCS = 4,096` docs) with 128-doc `sub_min_dl` bounds for WAND pruning.
- **MVCC Block-Max WAND, prefix & typo search:** Wait-free `FtsSnapshot` overlays
  `base + deltas + frozen + active` + own writes, summing signed `i64` `doc_count`/`total_doc_len` deltas and
  masking older layers via `written_docs`/`deleted`. [`eval/wand.rs`](../../crates/rizzdb-index/src/segment/fulltext/eval/wand.rs) computes exact Okapi BM25F (`k1 = 1.2`,
  `b = 0.75`, `tf = tf_all + tf_title`), bit-identical to brute-force scoring. Exact matches borrow postings
  unless suffixed with `*`; prefix expansion caps at `MAX_PREFIX_EXPANSIONS = 64` (`0.75×`). Zero-allocation
  `Lev1Automaton` (Damerau-Levenshtein-1 NFA, [`fts/automaton.rs`](../../crates/rizzdb-index/src/fts/automaton.rs)) probes `BlockBloom` filters on miss
  (`0.55×`), reading each surviving block at most once.
- **SQL pushdown (`rizzdb-exec`):** Supports `fts_match(['idx',] query)`, `MATCH (c1, ...) AGAINST (query)`,
  and `bm25(['idx',] [query])`. Pure top-K queries push into `FtsIndexScan` (Block-Max WAND fetching `k + o`
  rows); queries with residual filters/aggregates intersect 64-bit `Candidates` first. Unavailable/dropped
  FTS indexes return `Error::NotCovered` (no table-scan fallback).
