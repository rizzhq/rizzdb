# Phase 23 — Ordered secondary indexes: unique, range and composite, online build, drops

- **Status:** Draft (2026-11-16; not yet through an agent review round)
- **Plan section:** [`docs/p2-plan.md#phase-23--ordered-secondary-indexes`](../p2-plan.md)
- **ADRs:** [0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md) (new, Proposed:
  ordered indexes as trees of their table, entry layout, uniqueness),
  [0030](../adr/0030-online-index-build-and-representation-drops.md) (new, Proposed: online
  build with backfill and validation, `IndexReady`, `DROP INDEX` / `DROP PROJECTION`); relies
  on 0025 (encoded keys; its reserved nullable and float components), 0024 (table traits),
  0023 (drained DDL sections), 0022 (persisted representations), 0020 (`ColumnInUse`), 0019
  (work bound), 0017 (recent-change table), 0014 (LSM), 0008 (bitmap indexes, unchanged in
  kind)
- **Problems:** architecture review P6 (unique and range indexes); Phase 18 emulation of
  `history` ("no range index on (customer, created)"); P2 exit criterion 5's index part; P2 exit
  criterion 7's "criterion 2 holds for order tables with secondary indexes"; P1 decision log
  row 22 (no `DROP PROJECTION` / `DROP INDEX`, flagged for the P1 review)
- **Depends on:** Phase 22 closed (its item 12, the measurement, was re-running when this draft
  was written: the `p22-post-4` VM hung on a guest-kernel fault)
- **Size:** L

## Goal and exit criteria

A table can have ordered secondary indexes over one or more columns, unique or not, NULL and
`Float64` components included. They are maintained in the commit that changes the row and read
at the reader's snapshot. They are persisted as LSM runs and can be larger than memory.
`CREATE INDEX` builds online, `DROP INDEX` and `DROP PROJECTION` exist, and the planner uses
the indexes for equality prefixes, ranges, and `ORDER BY … LIMIT`. The e-shop drops its
history emulation.

The targets below are fixed in this draft, before the `p23-pre` runs (P2 decision log row 6).

1. **One mechanism (ADR 0029).** `nexdb_lsm::Tree` has the variants `Rows`, `Keys` and
   `Index(IndexId)`. Flush, compaction, install, the manifest's `LsmEntry` and the storage view
   iterate a table's trees. `rg -n 'Tree::Keys' crates/nexdb-txn/src` finds only the
   primary-key read paths (`owner_in`, the key cursor) and tree construction, no flush,
   compaction or install code (the check is listed in item 6a's notes).
2. **Index keys (ADR 0029 decision 2, ADR 0025's reserved forms).** Proptest over random index
   definitions (1–4 columns of every key type, plus `Float64`, nullable or not) and tuples
   (NULLs, ±0.0, NaN, ±∞, subnormals, texts with NULs): entry byte order equals the order of
   `(tuple under Value's order, RowId)`; a tuple prefix's encoding is a byte prefix;
   `decode(encode(t, id)) == (t, id)`; decoding arbitrary bytes never panics.
3. **Kinds and uniqueness.**
   - Non-unique, unique and composite (1–16 columns) indexes on reference, LSM and
     column-primary tables. `Unsupported` on the insert-only columnar test authority.
   - Unique: `UniqueViolation { table, index }` for an `insert`, `update` or `update_columns`
     whose new tuple a visible committed row or an own row holds. `WriteConflict` with
     `ConflictTarget::IndexKey` between concurrent writers of one tuple (each order of
     commit). A NULL component never conflicts. An update that keeps the tuple is not checked.
   - A transaction whose snapshot predates a unique index's completion flag and writes the
     table gets `SchemaChanged` at commit (ADR 0030 decision 4).
   - The model differential proves all of it (exit 9).
4. **Online build (ADR 0030).**
   - `create_ordered_index` returns at `T0` without waiting for the backfill. Commits of the
     indexed table proceed during the build. A test holds a 100 000-row backfill open with a
     hook and commits 1 000 writes to the table meanwhile, and none waits on the build.
   - After `wait_index_ready`, the index equals a fresh build at every snapshot `≥ T1`
     (property test with writes during the build).
   - A unique build over duplicates fails: `wait_index_ready` returns `UniqueViolation`, the
     index is dropped (`DropIndex` in the WAL), and the table's writes are unaffected.
   - **Bounded memory:** the backfill of 1 M rows with a 4 MiB sort buffer holds at most
     **buffer + 8 MiB** of heap above the engine's idle level (counting allocator,
     `nexdb-memory`, ADR 0028). This is deterministic, and the 8 MiB covers one block per
     merged chunk and the run writer.
5. **Drops.** `drop_index` (bitmap and ordered) and `drop_projection`. After them, reads of the
   dropped representation answer `NotCovered` at every snapshot, the automatic planner's
   results are unchanged, `drop_column` of the formerly referenced column succeeds, and the
   representation's files are gone from the directory after the next checkpoint once no
   reader holds them. Recovery replays drops.
6. **Reads and planner.**
   - `Txn::index_range` and `Txn::index_entries` (key-only) at the snapshot, with the write
     set overlaid. They equal a filtered, sorted table scan (property test over random
     histories and ranges).
   - The planner chooses an index for an equality prefix plus at most one range on the next
     column, and pushes `ORDER BY` of the following columns with `LIMIT n` into the index read
     (ADR 0029 consequences; rule in ["Planner"](#planner)). The result equals the residual
     plan's (property test), and `explain` names `OrderedIndex`.
7. **Larger than memory** (P2 exit criterion 7 for tables with secondary indexes). The
   `nexdb-memory` 4× run (`ltm`) with an ordered index built by backfill after the load, and
   an index reader checked against the digest, stays under its ceiling (`budget + 96 MiB`, as
   Phase 14's run with representations) with 0 samples above. Its verification scans the
   whole index (count equals live keys, every entry's tuple equals the digest's). Run on the
   developer VM at `budget = 64 MiB`. Phase 27 repeats it on the decision-grade host.
8. **E-shop** (gateway host, suite `indexes`, post median of three against pre median of
   three):
   - `orders` gets the non-unique ordered index `orders_customer_created (customer, created)` in
     place of the bitmap `orders_customer`. `history` is a query (`customer = c`, `ORDER BY
     created DESC`, `LIMIT 20`) answered through it. `EMULATIONS` has no `history` entry.
   - **Deterministic:** the new report line `history rows fetched/op` has a post mean
     **≤ 21** (20 plus ties at the cut). The pre value (all of the customer's orders) is
     reported.
   - **Closed loop:** **history p99 ≤ 0.25 × pre**, and history p50 ≤ 1.5 × pre (a query's
     planning and batch build replace a direct call; a light customer's read is a few
     entries either way). The founding estimate is in
     ["Cost model"](#cost-model-for-the-history-gate) (≈ 0.1–0.17 × for the p99). ops/s ≥ 0.95 × pre.
     The other operations' closed-loop latencies are reported, not gated: a cheaper history
     changes the closed loop's load (Phase 21 retro).
   - **Paced at a fixed 180 ops/s** in both pre and post, so the write latencies compare at
     equal load: checkout, cart and price_stock p50 ≤ 1.1 × pre (an order insert now writes an
     ordered-index entry in the commit instead of feeding the bitmap index's task).
9. **Correctness:**
   - the full definition of done, including loom and `NEXDB_LSM_TINY`;
   - the model differential with unique and non-unique, composite, nullable and `Float64`
     indexes, `CreateIndex` / `DropIndex` / `DropProjection` in histories, index reads and
     uniqueness errors, on all three storages;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign, with index DDL in the workload and crashes during every build step (scan,
     chunk spill, merge, install, flag, validation, `IndexReady`);
   - recovery tests for each persisted build state and for drops;
   - a database of the previous format is refused with `Unsupported` at open, and nothing is
     deleted.
10. **No regression** (same runs as exit 8):
    - `lsm-reads`: point by key cold and warm p50 ≤ 1.05 × pre, and key range of 100 blocks
      per op ≤ pre + 0.5 (Phase 22's gates: the generic trees must not cost the primary-key
      path);
    - `latency --storage lsm --seconds 60` (a table without secondary indexes): commit p50
      ≤ 1.1 × pre;
    - `eshop-analytics` (10 M lines): Q1–Q3 warm ≤ 1.05 × pre, with checksums equal to pre's.
11. **Index read kinds** (post runs only, gated against the same run's primary-key figures in
    `lsm-reads`, which runs them after its existing kinds on a separate engine; see
    ["Measurement"](#measurement)):
    - unique point read through `(category, id)`, warm p50 ≤ 4 × point by key;
    - the first 100 rows of a category prefix through the index, warm p50 ≤ 1.5 × the same
      run's `multi_get of 100 RowIds`;
    - the same 100 entries key-only, warm p50 ≤ 0.5 × key range of 100.

    The cost models are in ["Index read kinds"](#cost-model-for-the-index-read-kinds). The LSM
    figures are gated; the reference storage's are reported.

## Scope

**In:** exits 1–11; ADRs 0029 and 0030; ordered indexes on every row-primary and
column-primary storage; the nullable and `Float64` key components (index keys only); index DDL
and drops; `Txn` and `Reader` index reads; the planner rule; the e-shop history; the suite
`indexes` and the `lsm-reads` index kinds; the `ltm` index option.

**Out:**
- **Covering columns** (`INCLUDE`): ADR 0029 alternative; P3's planner.
- **Reverse cursors.** `ORDER BY … DESC LIMIT n` keeps the last entries of a forward read (see
  ["Planner"](#planner)). A backward merge cursor is decision 10's alternative.
- **Index intersection, selectivity estimates and statistics** (Phase 24's planner).
- **Partial indexes, expression indexes, `NULLS NOT DISTINCT`.**
- **Changes to bitmap indexes** beyond the shared `IndexDef` and `DROP INDEX`; facet work is
  Phase 24.
- **Unique constraints on the primary key's own columns as a secondary index.** They are
  refused with `InvalidSchema`: the key tree already enforces them.
- **Validation of secondary uniqueness during replay.** Replayed commits were validated when
  they committed; the crash loop and the differential check the result.
- **Ordered indexes on the columnar test authority** (`Unsupported`).
- **Index rebuild DDL** (`REINDEX`): `drop_index` plus `create_ordered_index`.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| `history`: no range index on (customer, created); equality lookup plus client sort; 350 ms p99 at the baseline, 124 ms at `p22-post-1` | Phase 18 results, emulation list and finding 3 | Exit 8, item 13 |
| Nullable and `Float64` key components, reserved and unimplemented | ADR 0025 decision 2; Phase 22 spec, Scope "Out" | Exit 2, item 2 |
| Unique and range secondary indexes in the model, the differentials and the crash loop | P2 exit criterion 5 | Exit 9, items 10–11 |
| Criterion 2 (larger than memory) for order tables with secondary indexes | P2 exit criterion 7 | Exit 7, item 12 (Phase 27 re-runs it) |
| `DROP PROJECTION` / `DROP INDEX`; `ColumnInUse` as their stand-in | P1 decision log row 22; Phase 16 spec, decision 3 and "What is left for P2"; P1 review brief item 6 | Exit 5, item 8 |
| Gate write latency at equal load, not closed-loop at a changed throughput | Phase 21 retro; P2 decision log row 14 (c) | Exit 8's paced run |
| The planner pushes down only the leading primary-key column (later columns "a P3 planner concern") | ADR 0025 consequences; Phase 22 decision 12 | Open question 3 (the index rule could serve the primary key too) |
| Inline representation of short `Key`s, the recorded alternative | Phase 22 decision 16; item 12's regression notes | Not carried: index keys are encoded in `prepare` as primary keys are; exit 10's commit gate checks the allocation again |

Not carried here: the key range's row build (Phase 25, Phase 21 retro); the reference
storage's absent-key point read and LSM `multi_get` notes of Phase 22 item 12 (ungated).

## Design

### Where the current code changes

| Today | Phase 23 | Notes |
| --- | --- | --- |
| `IndexDef { id, name, table, column }` (`crates/nexdb-core/src/schema.rs:419`), `validate` (`:432`): one NOT NULL column of an index type | `IndexDef { id, name, table, kind: IndexKind }`, `IndexKind::Bitmap { column }` and `IndexKind::Ordered { columns: Vec<ColumnId>, unique: bool }`; `validate` per kind | Bitmap call sites read `def.bitmap_column()` (mechanical, item 3). Ordered: 1–16 distinct live columns of `DataType::is_ordered_index_type` (key types plus `Float64`), nullable allowed |
| `CatalogChange::{CreateTable, CreateProjection, CreateIndex, AlterTable}` (`crates/nexdb-log/src/record.rs:116`) | plus `DropIndex { index }`, `DropProjection { projection }`, `IndexReady { index }`; `CreateIndex` encodes the kind | Codec tags in `codec.rs`; payload `FORMAT_VERSION` 4 |
| `IndexEntry`, `ProjectionEntry { commit_ts, version, def }` (`crates/nexdb-txn/src/catalog.rs:53`), `add_index` (`:150`), `add_projection` (`:176`) | plus `ready: Option<(Timestamp, CatalogVersion)>` (ordered indexes) and `dropped: Option<(Timestamp, CatalogVersion)>`; `indexes_of` / `projections_of` filter by the snapshot's version | Ids stay `len()`-allocated: dropped entries remain |
| `ddl.rs`: `create_index` (`:382`), `create_projection` (`:169`); the `ColumnInUse` check in `alter_table` (`:325–345`) | plus `create_ordered_index`, `drop_index`, `drop_projection`, and `index_ready` (builder only); `ColumnInUse` ignores dropped representations | All in drained sections (ADR 0023) |
| `Key::encode_typed(&[DataType], &[Value])` (`crates/nexdb-core/src/key.rs:72`), components of key types only | `IndexKey` encoding over `&[IndexColumn { data_type, nullable }]`: NULL and `Float64` components, `‖ seq`; `decode_index`; `IndexKeyRange` built from an equality prefix and one range (`range.rs:53` pattern) | `Key`'s primary-key forms are unchanged |
| `ConflictTable.keys: HashMap<TableId, HashMap<Key, Timestamp>>` (`crates/nexdb-txn/src/conflict.rs:32`), `record(.., (TableId, RowId, Key))` | keyed by `(TableId, KeySpace)`, `KeySpace::{Primary, Index(IndexId)}`; `record` takes each write's primary key plus its unique-index tuples taken and freed | `prune_budget` counts recorded entries |
| `Txn::insert_check` (`txn.rs:998`), `update_check` (`:1141`), `update_columns`, `delete_check` (`:1176`), `find_conflict` (`:1186`), `prepare` (`:1399`), the `SchemaChanged` rule (`:1536`), `conflicts.record` (`:1611`) | uniqueness probes per unique index; `Prepared.index_deltas`; key conflicts of taken tuples; the completion-flag rule | See "Write path" |
| `Applied { mutation, row, prev }` and `Prev { len, key }` (`crates/nexdb-txn/src/authority.rs:22`, `:74`) | `Applied::index: &[IndexDelta]` | Built in `prepare`; in replay, from `ResolvedRows` |
| `TableReader` (`crates/nexdb-txn/src/table.rs:125`): `get_by_key`, `key_owner`, `key_range` | plus `index_probe(ts, index, prefix) -> Option<RowId>`, `index_range(ts, index, range, projection) -> ChunkedRead` | Entries in index order; rows through `multi_get` |
| `ApplySink::schema_changed` (`table.rs:325`) | plus `index_added(&IndexDef, &TableDef, ts)`, `index_dropped(IndexId, ts)` | Called in the DDL's drained section, like `schema_changed` |
| `TableStorage` (`table.rs:521`): flush, compaction, freeze | plus `build_step(index, ..) -> BuildStep`, `complete(index) -> bool` | Driven by the table's storage task; reference tables by a build task |
| LSM: `MemWriter { rows, keys }` (`lsm.rs:669`), `MemRoot { rows, keys }` (`:678`), `key_mems` (`:733`), `Uninstalled { rows, keys }` (`:743`), `Version::new(rows, keys)` (`:1177`, `:1869`), `apply` (`:2617`) | per-index `KeyLogWriter`/`KeyLogRoot` beside `keys`; `Uninstalled.indexes`; `Version` gains `indexes: Vec<(IndexId, Levels)>`; `apply` appends each `IndexDelta` | Item 6a makes the pair a tree list with no behavior change |
| `nexdb_lsm::Tree { Rows, Keys }` (`crates/nexdb-lsm/src/run.rs:63`), run header 24 bytes (`:47`), `decode_value` (`:143`) | `Tree::Index(IndexId)` (tag 3); run header 32 bytes with the index id; index trees' Bloom filter over entry prefixes | See "Data formats" |
| `LsmEntry { .., rows, keys }` (`crates/nexdb-log/src/manifest.rs:204`) | plus `indexes: Vec<IndexTreeEntry { index, state, tree }>` | Manifest v4 |
| Reference authority `keys: BTreeMap<Key, BTreeSet<RowId>>` (`reference.rs:49`), `owner` (`:231`) | plus per-index `BTreeMap<Vec<u8>, ()>` of entry keys ever written, read with a visibility check | The oracle; derived from rows at load |
| `Reader` (`crates/nexdb-query/src/reader.rs`): `index_lookup`, `index_scan` (bitmap) | plus `index_range` (and `try_index_range`) | Overlay in `Txn` |
| `plan.rs`: `Scan::{RowPoint, RowRange, RowFull, Column, Index, ..}` (`:17`), `pk_range` (`:156`) | plus `Scan::OrderedIndex { index, range, keep }`; the index rule after the primary-key rules | See "Planner" |
| `eshop.rs`: `EMULATIONS` (`:25`), bitmap `orders_customer` (`:568`), `history` (`:793`) | ordered index `(customer, created)`, history as a query, report line | Item 13 |

### Types and interfaces

#### Index definitions (`crates/nexdb-core/src/schema.rs`)

```rust
pub enum IndexKind {
    /// ADR 0008: one NOT NULL column of an index type.
    Bitmap { column: ColumnId },
    /// ADR 0029: 1..=16 distinct live columns of an ordered-index type, nullable allowed.
    Ordered { columns: Vec<ColumnId>, unique: bool },
}

pub struct IndexDef { pub id: IndexId, pub name: String, pub table: TableId, pub kind: IndexKind }
```

`IndexDef::validate(&TableDef)` checks the kind's rules. For an ordered index it also refuses a
column list equal to the table's primary key, or one that extends it when `unique` (the key
tree already makes it unique): `InvalidSchema`. `DataType::is_ordered_index_type` is
`is_key_type() || self == Float64` (the dispatch point of ADR 0026, `types.rs:511`). `drop_column`
refuses a column of a live (not dropped) index or projection with `ColumnInUse`, as today.

#### Index keys (`crates/nexdb-core/src/key.rs`, ADR 0029 decision 2)

```rust
pub struct IndexColumn { pub data_type: DataType, pub nullable: bool }

impl Key {
    /// `enc(tuple) ‖ seq` (8 bytes big-endian). Errors: arity, type, NULL in a NOT NULL column.
    pub fn encode_index(cols: &[IndexColumn], tuple: &[Value], row: RowId) -> Result<Key>;
    /// The tuple prefix `enc(tuple)` (a probe or range bound); `tuple.len() <= cols.len()`.
    pub fn encode_index_prefix(cols: &[IndexColumn], tuple: &[Value]) -> Result<Key>;
    /// `None` unless the bytes are exactly one entry of `cols` (corruption reporting).
    pub fn decode_index(&self, cols: &[IndexColumn]) -> Option<(Vec<Value>, RowId)>;
}
```

Component forms, each prefix-free: NOT NULL columns as ADR 0025; a nullable column `0x00` for
NULL, else `0x01` and the NOT NULL form; `Float64` as `bits ^ 0x8000…` for a value with the
sign bit clear, `!bits` otherwise, 8 bytes big-endian (F64 canonical: `-0.0` is stored as
`0.0`, and the one NaN sorts above `+∞`, as `F64`'s order does). `Value`'s order puts NULL
first, and the encoding does too.

`IndexKeyRange::from_values(cols, eq: &[Value], lower: Bound<&Value>, upper: Bound<&Value>)`
builds the range of entries whose first `eq.len()` components equal `eq` and whose next
component is in the bounds. It reuses ADR 0025's prefix-bound and successor rules over the
prefixes. A range bound never matches NULL: an `Unbounded` lower side on a nullable column
starts at `prefix ‖ 0x01`. `eq` never holds NULL (`= NULL` is unknown, and the planner does not
push it).

#### Write-path types (`crates/nexdb-txn/src/authority.rs`, `txn.rs`)

```rust
/// One write's change to one ordered index (ADR 0029 decision 5).
pub struct IndexDelta { pub index: IndexId, pub old: Option<Key>, pub new: Option<Key> }
```

`old` and `new` are entry keys. An insert has `old = None`, a delete `new = None`. An update or
patch whose tuple is unchanged has no delta for that index. `Applied::index` lists a write's
deltas in index-id order. For unique indexes, `Prepared` also holds each write's taken and
freed tuple prefixes (non-NULL tuples only) for the recent-change table. The write set records
per unique-index probe the completion flag it saw (`probed_complete: bool`), or no probe.

#### Engine and transaction API

```rust
impl Engine {
    /// ADR 0030: commits `CreateIndex` at T0 and returns; the build runs as maintenance.
    pub fn create_ordered_index(&self, name: &str, table: TableId, columns: Vec<ColumnId>,
        unique: bool) -> Result<(IndexId, Timestamp)>;
    /// Ready (its T1), or the failure (`UniqueViolation`, or `UnknownIndex` once dropped).
    pub fn wait_index_ready(&self, i: IndexId, timeout: Duration) -> Result<Timestamp>;
    pub fn drop_index(&self, i: IndexId) -> Result<Timestamp>;        // bitmap or ordered
    pub fn drop_projection(&self, p: ProjectionId) -> Result<Timestamp>;
    #[doc(hidden)] pub fn index_build_state(&self, i: IndexId) -> Option<IndexBuildState>;
}

impl Txn<'_> {
    /// Rows with their index tuple in `range`, in index order (tuple, then RowId), at most
    /// `limit`; `NotCovered` unless the index is Ready at the snapshot.
    pub fn index_range(&self, i: IndexId, range: &IndexKeyRange, limit: Option<usize>)
        -> Result<Vec<(RowId, Row)>>;
    /// The same entries without rows: the decoded tuple and the RowId.
    pub fn index_entries(&self, i: IndexId, range: &IndexKeyRange, limit: Option<usize>)
        -> Result<Vec<(Vec<Value>, RowId)>>;
    /// A unique index's row for a full non-NULL tuple.
    pub fn get_by_unique(&self, i: IndexId, tuple: &[Value]) -> Result<Option<(RowId, Row)>>;
}
```

`create_index(name, table, column)` keeps its signature (a bitmap). The existing
`index_lookup`, `index_scan` and `facet_counts` answer `Unsupported` for an ordered index, and
the new reads answer `Unsupported` for a bitmap index. `Reader` gains `index_range`
(`try_index_range` for the planner, `NotCovered` without waiting).

#### Errors and conflicts (`crates/nexdb-core/src/error.rs`)

- `Error::UniqueViolation { table: TableId, index: IndexId }` (new). `DuplicateKey` stays the
  primary key's.
- `ConflictTarget::IndexKey { index: IndexId, key: Key }` beside `Row` and `Key` (`:272`),
  displayed by decoding the tuple prefix with the index's columns.
- `Error::UnknownIndex`, `NotCovered` and `SchemaChanged` are reused with the meanings above.

### Data formats

One new format generation, gated as in Phase 22 (decision 11 there): `MANIFEST_V4_MAGIC`, WAL
`SEGMENT_FORMAT = 5`, record payload `FORMAT_VERSION = 4`. A v3 manifest or a format 4 segment
is refused with `Unsupported` at open, and nothing is deleted.

- **Catalog records** (payload v4): `CreateIndex` writes the kind tag (1 bitmap: column; 2
  ordered: `unique: u8`, `count: u8`, then `count × u16` column ids). New change tags:
  `DropIndex { index: u32 }`, `DropProjection { projection: u32 }`, `IndexReady { index: u32 }`.
  Golden-bytes tests pin each.
- **Run header** (32 bytes): envelope (16) | `tree: u8` (1 rows, 2 primary keys, 3 index) |
  `format: u8` | 2 bytes 0 | `table: u32` | `index: u32` (0 unless `tree = 3`) | 4 bytes 0. A
  run opened for a tree whose `(tree, table, index)` differ is `StorageCorrupted`.
- **Index entries** (`tree = 3`): ADR 0029's key. The value is the owner `u64` LE, as in the
  key tree, and must equal the key's last 8 bytes (checked at decode). The filter keys are the
  keys without their last 8 bytes.
- **Manifest LSM entry:** `indexes: count u16`, then per index `index: u32 | state: u8` (1
  `Building`, 2 `Backfilled`) `| tree` (the `LsmTree` encoding of `rows`/`keys`). The entry
  lists exactly the table's ordered indexes that are not dropped at the manifest's catalog
  state. An index whose `CreateIndex` is above the entry's `replay_from` may be missing, and
  replay adds it.
- **Temporary backfill files** (`<id>.run`, origin tag 4 `Backfill`) are never referenced by
  the manifest. The orphan scan (`crates/nexdb-log/src/files.rs`) deletes them at open.
- **Reference tables:** full-state `.tbl` checkpoints are unchanged. The reference indexes are
  rebuilt from the rows at load (derived; the oracle need not persist them).
- **Bitmap index files** (ADR 0022) are unchanged except that `drop_index` retires them.

### Algorithms

#### Write path

1. `insert`, `update`, `update_columns` (under the catalog hold, as today): for each unique
   index of the table at the snapshot's catalog version whose new tuple has no NULL and, for an
   update, differs from the old, probe at `read_ts` with `TableReader::index_probe`. Skip an
   owner this transaction rewrote, check the own writes' tuples, and record the probe's
   completion flag. An owner found is `UniqueViolation`.
2. `prepare` builds the `IndexDelta`s and the taken/freed prefixes from the after-image and the
   superseded version (both already in hand: `overlaid_with_prev`, `Prepared.images`), outside
   the section.
3. Validation in the section: row conflicts, primary-key conflicts, then **index conflicts**:
   for each taken prefix, `key_changed_after((t, Index(i)), prefix, read_ts)`. Then the
   completion-flag rule (ADR 0030 decision 4), next to the shape rule at `txn.rs:1536`.
4. `conflicts.record` records the primary key and every taken and freed prefix.
5. `apply` (publish step): after the key-tree append, each delta appends a tombstone of `old`
   and a put of `new` to the index's keylog at `commit_ts`. Indexes in `Building` are written
   too (ADR 0030 decision 2). Each `MemRoot` publish covers every tree.

#### Read path

- **LSM `index_range`:** one root. A `MergeCursor` over the index tree's memtables and levels
  from the range's lower bound yields visible entries, at most `work_batch` per chunk. For
  `Projection::Rows`, each chunk's `RowId`s go to the root's batched `multi_get`, and the rows
  are returned in entry order. A missing row is `missing_row` (`SnapshotTooOld` below the
  horizon, else `StorageCorrupted`), as for the key tree. Debug builds check that each row's
  tuple encodes to the entry's prefix.
- **`index_probe`:** the prefix Bloom check per run, then a seek of the merged cursor to the
  prefix; the first visible entry starting with it, or `None`. Bounded: one seek, and at most
  `work_batch` invisible versions before a chunk boundary (the cursor's existing rule).
- **Reference:** walk the entry map's range; keep an entry if its row is visible at `ts` and
  its tuple encodes to the entry's prefix.
- **`Txn` overlay:** committed entries whose `RowId` the transaction did not write, plus the
  own rows whose entry key is in the range, merged by entry key, then cut at `limit`.

#### Online build (ADR 0030)

Per ordered index, a build state machine driven by `TableStorage::build_step` (the LSM
storage task, with the flush and compaction backoff) or by a build task for reference tables.
Each step does bounded work (ADR 0019):

1. **Scan** at a maintenance pin `S` (the current visible snapshot when the step starts):
   rows in `RowId` order in chunks, entries encoded and appended to a sort buffer of
   `LsmConfig::backfill_buffer_bytes` (default 4 MiB).
2. **Spill:** a full buffer is sorted and written as a temporary run (`Origin::Backfill`, all
   entries at `T0`).
3. **Merge:** after the scan, the temporary runs are merged (one block resident per run) into
   runs of `run_target_bytes` for the tree's last level. With one buffer only, it is written
   directly.
4. **Install:** one manifest edit adds the runs as the tree's last level and sets the state to
   `Backfilled`. The temporary files are then deleted. During steps 1–3 the tree's
   compactions stop above the last level.
5. **Flag:** an O(1) hold of the commit section sets `complete(i)` and notes `F`.
6. **Validate** (unique only): wait for `visible_ts ≥ F`, then scan the tree at
   `V = visible_ts` for adjacent visible entries with one non-NULL prefix. On a duplicate, go
   to 8.
7. **Ready:** `index_ready(i)` commits `IndexReady` in a drained section. From its catalog
   version on, snapshots read the index and the planner uses it.
8. **Fail:** `drop_index(i)` with the reason kept for `wait_index_ready`.

A step that fails with `Io` releases its pin, deletes its temporary files and retries the
whole build with backoff. The build is idempotent (decision 3 of ADR 0030: entries at `T0`
from any `S`).

#### Recovery

- Replay attaches an index at its `CreateIndex` record (`index_added`), so commits above `T0`
  replay their entries. Below `T0` they write none.
- After replay: a `Ready` index (`IndexReady` replayed) is done. A `Backfilled` index resumes
  at step 5. A `Building` index keeps its tree (the runs flushed during the build and the
  replayed write-only entries, all above `T0`) and restarts at step 1 at a new snapshot. Its
  last level is empty, because no compaction wrote it during the build and an install is
  atomic, so the restart's entries at `T0` land below every write-only entry, as ADR 0030
  decision 3 requires. The failed attempt's temporary files are orphans.
- `DropIndex` and `DropProjection` replay as detach and removal. Their files are retired by the
  next install or checkpoint.

#### Drops

`drop_index` / `drop_projection` in a drained section: catalog `dropped`, then
`index_dropped` on the table (stop writing; remove the tree from the next `Version` and
manifest edit), the bitmap or projection task stopped and its shared state removed, and the
`RepId` removed. Every read of a dropped representation answers `NotCovered` (forced plans) or
falls back (automatic plans). Files leave through the existing retirement path when no root
holds them.

### Planner

`plan.rs`, after the primary-key rules (`pk_range`, `:156`) and before the bitmap rule:

1. For each ordered index that is `Ready` at the snapshot, take the conjuncts `col = lit` on its
   leading columns `c1..cm` (the longest such prefix), then the range conjuncts on `c(m+1)`,
   tightened as `tighter` does today. The index qualifies if `m ≥ 1`, or if `m = 0` and there
   is a range on `c1`.
2. Choice: a unique index with `m = k` (all columns, a point read) first, then the largest
   `m`, then a range, then the lowest index id. The primary-key point and range rules keep
   priority over every secondary index.
3. **`ORDER BY … LIMIT n` pushdown** (`keep`): only if every conjunct is consumed by the range
   and the `ORDER BY` columns are exactly `c(m+1), …` in one direction (all ascending or all
   descending). Ascending: the read stops after `n` entries. Index order within equal tuples
   is `RowId` ascending, which is the executor's tie order (`exec.rs:104`). Descending: the
   read keeps the last `n` entries **plus every earlier entry whose `ORDER BY` values equal the
   `n`-th from the end**, because the executor breaks ties by `RowId` ascending. The executor
   then sorts and limits as usual, so the result equals the residual plan's.
4. `explain`: `OrderedIndex {name} eq=(…) range=(…) keep=first|last(n)`. The `Trace` gains
   `rows_fetched` (rows the index read materialized), which the e-shop's report line reads.

### Concurrency

- Index deltas are encoded in `prepare`, outside the section. The section adds O(unique
  tuples) hash lookups in validation and O(tuples) records; `apply` adds one keylog append
  per delta under the table's writer lock (rank as today).
- The completion flag's write is the only new section hold (O(1), ADR 0030 decision 4):
  `Release` store under the section, and an `Acquire` load at probe and in validation.
- Builders hold a maintenance pin (ADR 0017's version horizon) for the scan; long builds hold
  back GC like a long reader, which is reported in the build state (`pin_ts`).
- `index_added`, `index_dropped` and `IndexReady` run in drained DDL sections, as
  `schema_changed` does. No new lock class. The loom models of DDL atomicity gain an
  `index_added` variant (item 6b).

### Measurement

- **Item 0** (bench only, no engine change, before the pre runs):
  - the suite `indexes` in `scripts/bench/gce-startup.sh`: suite `reads` plus
    `eshop --rate 180` (the paced run of exit 8; 180 ops/s is below both closed-loop rates of
    Phase 22, 368–390 ops/s, so the paced run is not saturated pre or post);
  - the `history rows fetched/op` line (mean and max), counted in the client: pre, the rows
    `index_lookup` returned; post, the rows of the query's trace.
- **Item 13** adds the index read kinds to `lsm-reads` (exit 11). After the existing kinds
  finish, the run reopens the database, creates a unique `(category, id)` index, waits for it
  (the backfill time is reported, not gated) and measures the three kinds cold and warm, as
  the existing kinds. The existing kinds' figures are taken before the index exists, so exit
  10 compares like with like.
- **Runs:** `p23-pre-1..3` at item 0's commit (after Phase 22 is closed); `p23-post-1..3` at item
  13's commit. Every gated figure is a median of three against a median of three, except the
  deterministic ones, which must hold in each post run.
- **Cost:** a `reads` run took about 21 minutes of commands at `p22-post-1` (946 s analytics,
  174 s e-shop, 81 s latency, 74 s `lsm-reads`) plus the build. The paced run adds about
  2.5 minutes, and the index kinds about one more. At the bench's $0.10–0.30 per run, six runs
  cost about $1–2. This is within the decision log's limits.
- **Results** in `docs/experiments/phase-23-results.md`, with the Phase 22 post medians
  alongside.

#### Cost model for the history gate

Gateway figures as in the next section (`p22-post-1`, warm LSM): a `multi_get` builds rows at
≈ 1.2 µs each (116 µs per 100 scattered ids), and a `RowId` range of 100 costs 25 µs including
its row builds, so a cursor step over an entry costs ≤ 0.25 µs (estimated 0.1–0.2 µs).

- **Pre:** a bitmap lookup of the customer's orders, a `multi_get` that builds every one of the
  customer's rows, then a client sort. At 200 000 orders over 100 000 customers with Zipf 0.8,
  the heaviest customer holds about 1/46 of the orders (≈ 4 300), so its service time is
  ≈ 5 ms of row builds plus ≈ 0.3 ms of sorting. The p99 (≈ 124 ms at `p22-post-1`) is that
  service time stretched by the 4-vCPU contention of the facet operation.
- **Post:** one seek, ≈ 4 300 entries of 24-byte keys (≈ 32 blocks) kept as `RowId`s only
  (`keep = last(20)`: no tuple decode, no row), then a `multi_get` of 20 rows: ≈ 0.45–0.9 ms.
  Contention stretches both alike, so the p99 ratio is the service-time ratio, ≈ 0.1–0.17. The
  0.25 × gate leaves room for the estimate. The p50 gate (1.5 ×) keeps light customers (a few
  orders: a seek against a bitmap probe, plus the query layer) from regressing.

#### Cost model for the index read kinds

Warm LSM medians of the gateway run `p22-post-1` (`lsm-reads --rows 1000000`): point by key
3.5 µs, point by `RowId` 1.6 µs, `RowId` range of 100 25 µs (a cursor's start-up and 100
contiguous rows), key range of 100 114 µs, `multi_get of 100 RowIds` 116 µs. The developer VM
is about 2–2.5 × faster on these kinds, so local estimates are scaled before use.

- **Unique point:** a merged-cursor seek of the index tree plus a point read by `RowId`. The
  seek is bounded above by the `RowId` range of 100 (25 µs, which also builds 100 rows) and
  estimated at 5–10 µs, so 7–12 µs, 2–3.5 × point by key. Gate 4 ×. The prefix Bloom filter
  keeps the seek from reading runs without the prefix.
- **100 rows of a category:** the rows of one category are spread over the table (the load
  draws categories by Zipf per row). The fetch is therefore a `multi_get` of 100 scattered
  ascending ids (≈ the `multi_get of 100 RowIds` kind), plus a seek and 100 entries (≈
  30–40 µs, 0.25–0.35 × of it). Gate 1.5 ×.
- **100 entries, key-only:** the seek and 100 entries with their tuple decoded (one `Vec` per
  entry), no rows: ≈ 30–40 µs against the key range's 114 µs, whose row build dominates
  (Phase 21 retro), so ≈ 0.3 ×. Gate 0.5 ×.

These are the first gates on index reads, so their margins are wider than the no-regression
gates'. A miss is recorded and taken back to design, not moved (decision log row 6).

### References

The local `refs/` checkout holds only part of DuckDB. These were read from upstream for this
draft, and the reviewer should fetch them (`./scripts/fetch-refs.sh`) and check the citations:

- **Online index build:** PostgreSQL `src/backend/commands/indexcmds.c` (`DefineIndex`, the
  phases of `CREATE INDEX CONCURRENTLY`, `validate_index`) and
  `src/backend/catalog/index.c`; Rae et al., "Online, Asynchronous Schema Change in F1"
  (VLDB 2013: delete-only, write-only, backfill and public states).
- **Unique checks:** PostgreSQL `src/backend/access/nbtree/README` and `nbtinsert.c`
  (`_bt_check_unique`; NULLs distinct by default).
- **Secondary index entry layout:** toydb `src/sql/engine/local.rs` (secondary index entries
  as keys in the KV store); MyRocks' `index id ‖ key ‖ primary key` layout (RocksDB is a
  `references.md` candidate, not cloned).
- **Float order-preserving encoding:** DuckDB `src/include/duckdb/common/radix.hpp`
  (`EncodeFloat`/`EncodeDouble`).

## Test plan

- **Index keys** (`nexdb-core`, exit 2): the order, prefix, round-trip and never-panic
  proptests of exit 2. `IndexKeyRange::from_values` for every bound kind × prefix length,
  against a brute-force filter over sorted entries, with NULLs present (never matched by a
  range); the all-`0xFF` successor cases.
- **Schema and codec** (exit 1, item 3): `IndexDef::validate` per kind (arity, duplicates,
  dropped columns, `Float64`, nullable, primary-key overlap); goldens for the four catalog
  changes, the run header and the manifest entry; format-gate fixtures (v3 manifest, format 4
  segment).
- **Engine, per storage** (`crates/nexdb-txn/tests/ordered_indexes.rs`, new):
  - reads equal a filtered sorted scan after random writes; own-write overlay; `limit`;
    key-only entries; `get_by_unique`;
  - uniqueness (exit 3): insert, update and patch violations; own-row violations; NULL
    tuples; an update keeping the tuple; concurrent takers of one tuple in both commit
    orders; a free-then-take in one transaction; `SchemaChanged` across the flag;
  - build (exit 4): a held backfill with concurrent commits; writes during the build that
    update, delete and re-insert scanned rows; a unique build over existing duplicates and
    over duplicates created during the build (both fail and drop); restart from each
    persisted state;
  - drops (exit 5): reads `NotCovered`, planner fallback, `drop_column` after drop, files
    retired, reopen after a drop.
- **LSM** (`crates/nexdb-txn/src/lsm/tests.rs`, `nexdb-lsm`): index trees flush and compact
  with the table; prefix Bloom filters skip runs (counter); the last level is not written
  during a build; a 32-byte header with a wrong `(tree, table, index)` is `StorageCorrupted`;
  `NEXDB_LSM_TINY`.
- **Recovery** (`recovery_v2.rs`, `lsm_checkpoint_wal.rs`): an index created above
  `replay_from` (replay attaches it), below it (manifest has it), in each build state; drops
  replayed; temporary backfill files deleted by the orphan scan.
- **Query** (`nexdb-query`, exit 6): the planner rule's choices; `ORDER BY … LIMIT` pushdown
  ascending and descending with ties at the cut; a property test that the index plan equals
  the residual plan over random filters, orders and limits; `explain`.
- **Model differential** (`tests/model`, `crates/nexdb-txn/tests/differential.rs`, exit 9): ops
  `CreateIndex { table, columns, unique }` (followed by `WaitIndexReady`), `DropIndex`,
  `DropProjection`, `IndexRange`, `IndexEntries`, `GetByUnique`, on `items` (nullable `value`)
  and `lines`/`codes` (composite, `Text` and `Date`). The model evaluates them from its rows,
  and the engine must return the same rows, errors and `UniqueViolation`s. All three storages
  and `NEXDB_LSM_TINY`.
- **Crash loop** (`crates/nexdb-bench/src/crash.rs`, exit 9): the workload gains an ordered
  unique and a non-unique index, index DDL during the run, and crash points in every build
  step (the build's file writes go through `SimVfs`).
- **Memory** (exits 4 and 7): the backfill bound with the counting allocator; the `ltm` run.
- **Loom:** DDL atomicity with `index_added` and the completion flag (a probe that loads the
  flag before or after the section's store).
- **Work bound** (`tests/work_bound.rs`): an index probe and an index-range chunk report
  bounded reads.
- **check-disallowed:** the dispatch check still holds (`Float64` handling of index components
  stays in `key.rs`, through `physical()`).

## Decisions

Taken by agent judgment under the P2 delegation; to be summarized in a P2 decision log row on
approval.

1. **Ordered indexes are trees of their table, maintained in the commit** (ADR 0029), not
   asynchronous representations. Uniqueness needs it, and the history read must see the commit
   that inserted the order.
2. **One entry layout, `tuple ‖ RowId`, for unique and non-unique indexes**, with uniqueness on
   the prefix and Bloom filters over prefixes (ADR 0029 decisions 2–3), so a build can detect
   duplicates and one code path serves both kinds.
3. **NULLs distinct, ranges never match NULL** (SQL semantics; PostgreSQL's default).
4. **No covering columns** in this phase (the plan leaves it to the spec). History fetches 20
   rows, and covering would add a value format and write amplification for updates of
   included columns.
5. **Online build with backfill at `T0`**, a completion flag flipped in an O(1) section hold,
   one validation pass, then `IndexReady` (ADR 0030). Writers whose probe predates the flag
   retry with `SchemaChanged`.
6. **Dropped representations answer `NotCovered` at every snapshot** (ADR 0030 decision 7)
   instead of a retirement horizon per representation.
7. **The e-shop replaces its bitmap `orders_customer` with the ordered index**, so the bitmap
   index's maintenance cost leaves the order insert as the ordered index's enters it.
8. **New suite `indexes`** = `reads` plus a paced run at a fixed rate, so write latencies are
   compared at equal load (Phase 21 retro), and the index read kinds run inside `lsm-reads`
   on a separate engine after the existing kinds, so the existing kinds keep their pre
   conditions.
9. **History targets founded by a cost model** (Phase 21 retro: latency gates need a cost
   model of the warm path), with a deterministic rows-fetched counter beside the latency
   ratio.
10. **No reverse cursor.** Descending `ORDER BY … LIMIT` keeps the last `n` entries of a
    forward read (bounded by the prefix's size). **Alternative recorded:** a backward
    `MergeCursor`, to be taken if a prefix's entry count makes the forward read show in the
    history p99.

## Open questions

For the review round:

1. **Completion flag vs. a two-pass validation.** Decision 5 makes in-flight writers of a
   table retry once with `SchemaChanged` when a unique index completes. The alternative is
   PostgreSQL's second pass over the rows changed during the first. Is one retry per in-flight
   writer acceptable for the prototype?
2. **`NotCovered` for dropped representations.** Should older snapshots keep reading a dropped
   index until the horizon passes it (exact, but a per-representation horizon), or is the
   planner fallback enough?
3. **Primary-key pushdown.** The index rule (equality prefix plus one range, `ORDER BY …
   LIMIT`) applies verbatim to a composite primary key, where ADR 0025 left later components
   to P3. Include it here (small, same code) or keep the scope?
4. **One `IndexDef` with a kind vs. a separate `OrderedIndexDef`.** One id space keeps
   `drop_index` and `ColumnInUse` simple, but the bitmap call sites change mechanically
   (item 3).
5. **Backfill buffer default (4 MiB) and its place in the memory budget.** Should it be
   charged to the table's memtable budget instead of a separate setting?

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-23/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Bench: suite `indexes` (reads + `eshop --rate 180`), `history rows fetched/op` line; runs `p23-pre-1..3` | Dry run of the suite; the line in a developer-VM run; pre runs in the bucket | Phase 22 closed | Pending | |
| 1 | Format generation: `MANIFEST_V4_MAGIC`, `SEGMENT_FORMAT = 5`, `FORMAT_VERSION = 4`, refusal of v3 manifests and format 4 segments; fixtures | Format-gate tests; nothing deleted on refusal; full DoD | 0 | Pending | |
| 2 | Index keys: `IndexColumn`, `Key::encode_index` / `encode_index_prefix` / `decode_index` with NULL and `Float64` components, `IndexKeyRange::from_values`; `DataType::is_ordered_index_type` | Exit 2 proptests; range tests | 1 | Pending | |
| 3 | Schema and catalog: `IndexKind`, `IndexDef::validate`, catalog `ready`/`dropped`, version-filtered `indexes_of`/`projections_of`; codec for `CreateIndex` kinds, `DropIndex`, `DropProjection`, `IndexReady`; bitmap call sites through `bitmap_column()` (mechanical) | Schema and codec tests, goldens; full DoD | 1 | Pending | |
| 4 | Write path: `IndexDelta`, `Applied::index`, `Prepared` deltas and prefixes; `ConflictTable` by `KeySpace`; probes in `insert`/`update`/`update_columns`; index conflicts; completion-flag rule; `UniqueViolation`, `ConflictTarget::IndexKey` | Conflict-table unit tests; uniqueness tests on reference storage | 2, 3 | Pending | |
| 5 | Traits and reference storage: `index_probe`, `index_range`, `index_added`, `index_dropped`, `build_step`, `complete`; reference index maps and build task; `Txn::index_range` / `index_entries` / `get_by_unique` with overlay; `Reader::index_range` | Engine tests on reference storage (reads, uniqueness, build, drops); full DoD | 4 | Pending | |
| 6a | LSM refactor without behavior change: a table's trees as a list (rows, keys) in `MemWriter`, `MemRoot`, `Uninstalled`, `Version`, flush, compaction, install, storage view, `LsmEntry` | Every LSM test unchanged; exit 1's `rg` check; `lsm-reads` locally within noise | 1 | Pending | |
| 6b | LSM index trees: `Tree::Index`, 32-byte run header, prefix Bloom filters, keylog per index, apply of deltas, `index_probe` and `index_range` over one root, manifest `indexes`; loom DDL model with `index_added` | LSM-vs-reference harness with indexes; LSM tests of the test plan; `NEXDB_LSM_TINY` | 5, 6a | Pending | |
| 7a | Build: scan at a pin, sort buffer, spills, merge into the last level, install with `Backfilled`, compaction restriction, retry on `Io`, restart rules at open | Build tests (held backfill, concurrent writes, restart per state); exit 4's memory bound | 6b | Pending | |
| 7b | Completion: flag in the section, validation pass, `index_ready` DDL, failure as `drop_index`; `create_ordered_index`, `wait_index_ready`, `index_build_state` | Unique build tests (existing and concurrent duplicates); `SchemaChanged` across the flag; loom flag model | 7a | Pending | |
| 8 | Drops: `drop_index` (bitmap and ordered), `drop_projection`, `ColumnInUse` over live representations, retirement of trees and files, replay | Drop tests; recovery of drops; full DoD | 3, 5, 6b | Pending | |
| 9 | Planner: `Scan::OrderedIndex`, the choice rule, `keep` pushdown with the tie rule, `explain`, fallback on `NotCovered` | Query tests; pushdown property test (exit 6) | 5 | Pending | |
| 10 | Model: index DDL and read ops, uniqueness errors, NULL and `Float64` columns; `EngineTarget` | Model differential on three storages and `NEXDB_LSM_TINY` (exit 9) | 7b, 8, 9 | Pending | |
| 11 | Crash loop: indexes and index DDL in the workload, build crash points; recovery tests of the test plan | Crash-loop campaign (exit 9) | 7b, 8 | Pending | |
| 12 | `ltm` with an ordered index: backfill after the load, index reader, full index verification | Exit 7 on the developer VM | 7b | Pending | |
| 13 | E-shop and bench: `orders_customer_created`, history as a query with `ORDER BY created DESC LIMIT 20`, `EMULATIONS`; `lsm-reads` index kinds | `check_stock` passes; history results equal the client-side sort on a small run; exit 8's deterministic line locally | 9, 7b | Pending | |
| 14 | Measurement: runs `p23-post-1..3`; `docs/experiments/phase-23-results.md` | Exits 8, 10 and 11 met, or the miss recorded and taken back to design | 10, 11, 12, 13 | Pending | |

Size estimates (non-mechanical lines): 4 about 450; 5 about 450; 6a about 400 (mostly moving
the pair into a list); 6b about 500; 7a about 450; 7b about 300; 9 about 350. Item 3's bitmap
call-site changes and item 6a's moves are counted separately and listed in the items' notes.
Items 2–3 and 6a are independent once item 1 has landed.

## Implementation notes

None yet.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
