# Phase 23 — Ordered secondary indexes: unique, range and composite, online build, drops

- **Status:** Done (2026-11-18): post runs `p23-post-1..3` at `1c57e7c`; every gate of exits
  8, 10 and 11 met except exit 8's paced history p50 (2.15 × pre), recorded as a miss (P2
  decision log row 18; [results](../experiments/phase-23-results.md), note 21). Approved
  2026-11-16 (agent judgment under the P2 delegation, two review rounds): round 1, 10
  findings (2 high, 5 medium, 3 low) on 2c3bf51, and the five draft open questions decided;
  round 2, 6 findings (0 high, 3 medium, 3 low) on bb09351, local fixes, so no third round.
  All resolved in the Review log
- **Plan section:** [`docs/p2-plan.md#phase-23--ordered-secondary-indexes`](../p2-plan.md)
- **ADRs:** [0029](../../adr/0029-ordered-secondary-indexes-as-table-trees.md) (new, Accepted:
  ordered indexes as trees of their table, entry layout, uniqueness),
  [0030](../../adr/0030-online-index-build-and-representation-drops.md) (new, Accepted: online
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

1. **One mechanism (ADR-0029).** `rizzdb_lsm::Tree` has the variants `Rows`, `Keys` and
   `Index(IndexId)`. Flush, compaction, install, the manifest's `LsmEntry` and the storage view
   iterate a table's trees. `rg -n 'Tree::Keys' crates/rizzdb-txn/src` finds only the
   primary-key read paths (`owner_in`, the key cursor) and tree construction, no flush,
   compaction or install code (the check is listed in item 6a's notes).
2. **Index keys (ADR-0029 decision 2, ADR-0025's reserved forms).** Proptest over random index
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
     table, taking a tuple of that index, gets `SchemaChanged` at commit (ADR-0030 decision 4).
   - **Index version** (ADR-0029 decision 5): a write whose snapshot's `index_version` for
     its table is older than the latest (an ordered index of the table created or dropped
     since) gets `SchemaChanged` at commit. Test: a transaction that began before `T0`, writes
     after the backfill's scan snapshot and commits before the flag is refused, and the
     finished index equals a fresh build. Replay builds the same entries as the live commits
     (the crash-loop check of exit 9).
   - NaN equals NaN under a unique `Float64` column; a unique column list that includes every
     primary-key column is `InvalidSchema`.
   - The model differential proves all of it (exit 9).
4. **Online build (ADR-0030).**
   - `create_ordered_index` returns at `T0` without waiting for the backfill. Commits of the
     indexed table proceed during the build. A test holds a 100 000-row backfill open with a
     hook and commits 1 000 writes to the table meanwhile, and none waits on the build.
   - After `wait_index_ready`, the index equals a fresh build at every snapshot `≥ T1`
     (property test with writes during the build).
   - A unique build over duplicates fails: `wait_index_ready` returns `UniqueViolation`, the
     index is dropped (`DropIndex` in the WAL), and the table's writes are unaffected.
   - **Tombstones survive the build** (ADR-0030 decision 3): a test deletes and updates rows
     the scan has seen, forces compactions of the building tree before the install, and
     checks that no tombstone was elided and that the ready index equals a fresh build.
   - **Bounded memory:** the backfill of 1 M rows with a 4 MiB sort buffer holds at most
     **buffer + 8 MiB** of heap above the engine's level measured just before the build
     starts, with the block cache disabled for the measurement (`block_cache: false`), so the
     cache's fill is not counted (counting allocator, `rizzdb-memory`, ADR-0028). This is
     deterministic, and the 8 MiB covers one block per merged chunk and the run writer.
5. **Drops.** `drop_index` (bitmap and ordered) and `drop_projection`. After them, reads of the
   dropped representation answer `NotCovered` at every snapshot (older snapshots included,
   which still list it), a read opened before the drop finishes on its root, the automatic
   planner's
   results are unchanged, `drop_column` of the formerly referenced column succeeds, and the
   representation's files are gone from the directory after the next checkpoint once no
   reader holds them. Recovery replays drops.
6. **Reads and planner.**
   - `Txn::index_range` and `Txn::index_entries` (key-only) at the snapshot, with the write
     set overlaid. They equal a filtered, sorted table scan (property test over random
     histories and ranges).
   - The planner chooses an index for an equality prefix plus at most one range on the next
     column, and pushes `ORDER BY` of the following columns with `LIMIT n` into the index read
     (ADR-0029 consequences; rule in ["Planner"](#planner)). The result equals the residual
     plan's (property test with ties at the cut, in both directions, and with `ORDER BY`
     covering only some of the remaining columns), and `explain` names `OrderedIndex`.
7. **Larger than memory** (P2 exit criterion 7 for tables with secondary indexes). The
   `rizzdb-memory` 4× run (`ltm`) with an ordered index built by backfill after the load, and
   an index reader checked against the digest, stays under its ceiling (`budget + 96 MiB`, as
   Phase 14's run with representations) with 0 samples above. Its verification scans the
   whole index (count equals live keys, every entry's tuple equals the digest's). Run on the
   developer VM at `budget = 64 MiB`. Phase 27 repeats it on the decision-grade host.
8. **E-shop** (gateway host, suite `indexes`, post median of three against pre median of
   three):
   - `orders` gets the non-unique ordered index `orders_customer_created (customer, created)` in
     place of the bitmap `orders_customer`. `history` is a query (`customer = c`, `ORDER BY
     created DESC`, `LIMIT 20`) answered through it. `EMULATIONS` has no `history` entry.
   - **Deterministic, the main gate:** the new report line `history rows fetched/op` has a
     post mean **≤ 21** (20 plus ties at the cut) in every post run. The pre value (all of the
     customer's orders) is reported.
   - **Paced at a fixed 180 ops/s** in both pre and post, so latencies compare at equal load
     (review round 1, finding 7: the closed loop's history p99 is queueing behind facet
     operations on saturated CPUs):
     - **history service-time p99 ≤ 0.5 × pre**: latency from the operation's execution
       start, recorded by item 0 beside the scheduled-start latency in pre and post (review
       round 2, finding 6). The service-time ratio is ≈ 0.1–0.17 (["Cost
       model"](#cost-model-for-the-history-gate)). The scheduled-start p99, which a client's
       earlier facet operation can delay, and the history sample count are reported. A run
       counts for this gate only with ≥ 2 000 history samples (at 180 ops/s, 20 % history and
       120 s measured, ≈ 4 300: ≈ 43 above the p99). A run with fewer is repeated with a
       longer `--seconds`;
     - history p50 ≤ 1.5 × pre (a query's planning and batch build replace a direct call);
     - checkout, cart and price_stock p50 ≤ 1.1 × pre (an order insert now writes an
       ordered-index entry in the commit instead of feeding the bitmap index's task).
   - **Closed loop:** ops/s ≥ 0.95 × pre. The history p99 ratio and the other operations'
     latencies are reported, not gated.
9. **Correctness:**
   - the full definition of done, including loom and `RIZZDB_LSM_TINY`;
   - the model differential with unique and non-unique, composite, nullable and `Float64`
     indexes, `CreateIndex` / `DropIndex` / `DropProjection` in histories, index reads and
     uniqueness errors, on all three storages;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign, with index DDL in the workload and crashes during every build step (scan,
     chunk spill, merge, install, flag, validation, `IndexReady`);
   - recovery tests for each persisted build state and for drops; after every crash-loop
     recovery, each `Ready` index equals a fresh build of its table at the recovered state;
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

**In:** exits 1–11; ADR-0029 and ADR-0030; ordered indexes on every row-primary and
column-primary storage; the nullable and `Float64` key components (index keys only); index DDL
and drops; `Txn` and `Reader` index reads; the planner rule; the e-shop history; the suite
`indexes` and the `lsm-reads` index kinds; the `ltm` index option.

**Out:**
- **Covering columns** (`INCLUDE`): ADR-0029 alternative; P3's planner.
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
| Nullable and `Float64` key components, reserved and unimplemented | ADR-0025 decision 2; Phase 22 spec, Scope "Out" | Exit 2, item 2 |
| Unique and range secondary indexes in the model, the differentials and the crash loop | P2 exit criterion 5 | Exit 9, items 10–11 |
| Criterion 2 (larger than memory) for order tables with secondary indexes | P2 exit criterion 7 | Exit 7, item 12 (Phase 27 re-runs it) |
| `DROP PROJECTION` / `DROP INDEX`; `ColumnInUse` as their stand-in | P1 decision log row 22; Phase 16 spec, decision 3 and "What is left for P2"; P1 review brief item 6 | Exit 5, item 8 |
| Gate write latency at equal load, not closed-loop at a changed throughput | Phase 21 retro; P2 decision log row 14 (c) | Exit 8's paced run |
| The planner pushes down only the leading primary-key column (later columns "a P3 planner concern") | ADR-0025 consequences; Phase 22 decision 12 | Not carried: decision 13 keeps composite-PK pushdown out (a Phase 24 follow-up) |
| Inline representation of short `Key`s, the recorded alternative | Phase 22 decision 16; item 12's regression notes | Not carried: index keys are encoded in `prepare` as primary keys are; exit 10's commit gate checks the allocation again |

Not carried here: the key range's row build (Phase 25, Phase 21 retro); the reference
storage's absent-key point read and LSM `multi_get` notes of Phase 22 item 12 (ungated).

## Design

### Where the current code changes

| Today | Phase 23 | Notes |
| --- | --- | --- |
| `IndexDef { id, name, table, column }` (`crates/rizzdb-core/src/schema.rs:419`), `validate` (`:432`): one NOT NULL column of an index type | `IndexDef { id, name, table, kind: IndexKind }`, `IndexKind::Bitmap { column }` and `IndexKind::Ordered { columns: Vec<ColumnId>, unique: bool }`; `validate` per kind | Bitmap call sites read `def.bitmap_column()` (mechanical, item 3). Ordered: 1–16 distinct live columns of `DataType::is_ordered_index_type` (key types plus `Float64`), nullable allowed |
| `CatalogChange::{CreateTable, CreateProjection, CreateIndex, AlterTable}` (`crates/rizzdb-log/src/record.rs:116`) | plus `DropIndex { index }`, `DropProjection { projection }`, `IndexReady { index }`; `CreateIndex` encodes the kind | Codec tags in `codec.rs`; payload `FORMAT_VERSION` 4 |
| `IndexEntry`, `ProjectionEntry { commit_ts, version, def }` (`crates/rizzdb-txn/src/catalog.rs:53`), `add_index` (`:150`), `add_projection` (`:176`) | plus `ready: Option<(Timestamp, CatalogVersion)>` (ordered indexes) and `dropped: Option<(Timestamp, CatalogVersion)>`; `indexes_of` / `projections_of` filter by the snapshot's version | Ids stay `len()`-allocated: dropped entries remain |
| `ddl.rs`: `create_index` (`:382`), `create_projection` (`:169`); the `ColumnInUse` check in `alter_table` (`:342`) | plus `create_ordered_index`, `drop_index`, `drop_projection`, and `index_ready` (builder only); `ColumnInUse` ignores dropped representations | All in drained sections (ADR-0023) |
| `Key::encode_typed(&[DataType], &[Value])` (`crates/rizzdb-core/src/key.rs:72`), components of key types only | `IndexKey` encoding over `&[IndexColumn { data_type, nullable }]`: NULL and `Float64` components, `‖ seq`; `decode_index`; `IndexKeyRange` built from an equality prefix and one range (`range.rs:53` pattern) | `Key`'s primary-key forms are unchanged |
| `ConflictTable.keys: HashMap<TableId, HashMap<Key, Timestamp>>` (`crates/rizzdb-txn/src/conflict.rs:32`), `record(.., (TableId, RowId, Key))` | keyed by `(TableId, KeySpace)`, `KeySpace::{Primary, Index(IndexId)}`; `record` takes each write's primary key plus its unique-index tuples taken and freed | `prune_budget` counts recorded entries |
| `Txn::insert_check` (`txn.rs:998`), `update_check` (`:1141`), `update_columns`, `delete_check` (`:1176`), `find_conflict` (`:1186`), `prepare` (`:1399`), the `SchemaChanged` rule (`:1536`), `conflicts.record` (`:1611`) | uniqueness probes per unique index; `Prepared.index_deltas`; key conflicts of taken tuples; the completion-flag rule | See "Write path" |
| `WriteOp::{Insert, Update, Delete, Patch}` (`txn.rs:24`) and `Prev { len, key }` (`authority.rs:74`): no old values | for tables with ordered indexes, the write set keeps the superseded version's entry key per ordered index, recorded when the write reads that version | No re-read in `prepare` (review round 1, finding 3) |
| `Applied { mutation, row, prev }` (`crates/rizzdb-txn/src/authority.rs:22`) | `Applied::index: &[IndexDelta]` | Built in `prepare`; in replay, from `ResolvedRows` at the record's index set |
| The shape rule (`txn.rs:1536`): `SchemaChanged` when a put's table changed shape after the snapshot, checked only when the catalog version moved | plus the `index_version` rule (ADR-0029 decision 5) in the same place, and the completion-flag rule on every commit (ADR-0030 decision 4) | `Catalog::index_version(version, table)`: the catalog version of the table's latest `CreateIndex` or `DropIndex` of an ordered index at or below `version`, from the index entries (no new `TableDef` entry); `IndexReady` and bitmap DDL do not count |
| `TableReader` (`crates/rizzdb-txn/src/table.rs:125`): `get_by_key`, `key_owner`, `key_range` | plus `index_probe(ts, index, prefix) -> Option<RowId>`, `index_range(ts, index, range, projection) -> ChunkedRead` | Entries in index order; rows through `multi_get` |
| `ApplySink::schema_changed` (`table.rs:325`), `allocate_sequence` (`:294`) | plus `index_added(&IndexDef, &TableDef, ts)`, `index_dropped(IndexId, ts)`, `sequence_allocated() -> bool` (the test-only empty create's O(1) check) | Called in the DDL's drained section, like `schema_changed` |
| `TableStorage` (`table.rs:521`): flush, compaction, freeze | plus `build_step(index, ..) -> BuildStep`, `complete(index) -> bool` | Driven by the table's storage task; reference tables by a build task |
| LSM: `MemWriter { rows, keys }` (`lsm.rs:669`), `MemRoot { rows, keys }` (`:678`), `key_mems` (`:733`), `Uninstalled { rows, keys }` (`:743`), `Version::new(rows, keys)` (`:1177`, `:1869`), `apply` (`:2617`) | per-index `KeyLogWriter`/`KeyLogRoot` beside `keys`; `Uninstalled.indexes`; `Version` gains `indexes: Vec<(IndexId, Levels)>`; `apply` appends each `IndexDelta` | Item 6a makes the pair a tree list with no behavior change |
| `rizzdb_lsm::Tree { Rows, Keys }` (`crates/rizzdb-lsm/src/run.rs:63`), run header 24 bytes (`:47`), `decode_value` (`:143`) | `Tree::Index(IndexId)` (tag 3); run header 32 bytes with the index id; index trees' Bloom filter over entry prefixes | See "Data formats" |
| `LsmEntry { .., rows, keys }` (`crates/rizzdb-log/src/manifest.rs:204`) | plus `indexes: Vec<IndexTreeEntry { index, state, tree }>` | Manifest v4 |
| Reference authority `keys: BTreeMap<Key, BTreeSet<RowId>>` (`reference.rs:49`), `owner` (`:231`) | plus per-index `BTreeMap<Vec<u8>, ()>` of entry keys ever written, read with a visibility check | The oracle; derived from rows at load |
| `Reader` (`crates/rizzdb-query/src/reader.rs`): `index_lookup`, `index_scan` (bitmap) | plus `index_range` (and `try_index_range`) | Overlay in `Txn` |
| `plan.rs`: `Scan::{RowPoint, RowRange, RowFull, Column, Index, ..}` (`:17`), `pk_range` (`:156`) | plus `Scan::OrderedIndex { index, range, keep }`; the index rule after the primary-key rules | See "Planner" |
| `eshop.rs`: `EMULATIONS` (`:25`), bitmap `orders_customer` (`:568`), `history` (`:793`) | ordered index `(customer, created)`, history as a query, report line | Item 13 |

### Types and interfaces

#### Index definitions (`crates/rizzdb-core/src/schema.rs`)

```rust
pub enum IndexKind {
    /// ADR-0008: one NOT NULL column of an index type.
    Bitmap { column: ColumnId },
    /// ADR-0029: 1..=16 distinct live columns of an ordered-index type, nullable allowed.
    Ordered { columns: Vec<ColumnId>, unique: bool },
}

pub struct IndexDef { pub id: IndexId, pub name: String, pub table: TableId, pub kind: IndexKind }
```

`IndexDef::validate(&TableDef)` checks the kind's rules. For an ordered index it also refuses,
with `InvalidSchema`, a column list equal to the table's primary key, and a `unique` column
list that includes every primary-key column in any order or position (unique by construction:
the key tree enforces it; review round 1, finding 10). `DataType::is_ordered_index_type` is
`is_key_type() || self == Float64` (the dispatch point of ADR-0026, `types.rs:511`). `drop_column`
refuses a column of a live (not dropped) index or projection with `ColumnInUse`, as today.

#### Index keys (`crates/rizzdb-core/src/key.rs`, ADR-0029 decision 2)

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

Component forms, each prefix-free: NOT NULL columns as ADR-0025; a nullable column `0x00` for
NULL, else `0x01` and the NOT NULL form; `Float64` as `bits ^ 0x8000…` for a value with the
sign bit clear, `!bits` otherwise, 8 bytes big-endian (F64 canonical: `-0.0` is stored as
`0.0`, and the one NaN sorts above `+∞`, as `F64`'s order does). `Value`'s order puts NULL
first, and the encoding does too.

`IndexKeyRange::from_values(cols, eq: &[Value], lower: Bound<&Value>, upper: Bound<&Value>)`
builds the range of entries whose first `eq.len()` components equal `eq` and whose next
component is in the bounds. It reuses ADR-0025's prefix-bound and successor rules over the
prefixes. A range bound never matches NULL: an `Unbounded` lower side on a nullable column
starts at `prefix ‖ 0x01`. `eq` never holds NULL (`= NULL` is unknown, and the planner does not
push it).

#### Write-path types (`crates/rizzdb-txn/src/authority.rs`, `txn.rs`)

```rust
/// One write's change to one ordered index (ADR-0029 decision 5).
pub struct IndexDelta { pub index: IndexId, pub old: Option<Key>, pub new: Option<Key> }
```

`old` and `new` are entry keys. An insert has `old = None`, a delete `new = None`. An update or
patch whose tuple is unchanged has no delta for that index. `Applied::index` lists a write's
deltas in index-id order. For unique indexes, `Prepared` also holds each write's taken and
freed tuple prefixes (non-NULL tuples only) for the recent-change table. The write set records
per unique-index probe the completion flag it saw (`probed_complete: bool`), or no probe.

For a table with ordered indexes, the transaction keeps beside the write set:
- `old_entries: BTreeMap<(TableId, RowId), Vec<Key>>`: the superseded **committed** version's
  entry key per ordered index. It is recorded only at a row's **first touch**, in the `None`
  branch of `overlaid_with_prev` (`txn.rs:851`, the read of the committed version), and never
  overwritten: after the first write, `overlaid_with_prev` returns the own image
  (`txn.rs:845–848`), which a later update, patch (merged at `txn.rs:1066`) or delete must not
  record (review round 2, finding 1). An own insert's row has none;
- `own_tuples: HashMap<(IndexId, Key), RowId>`: the unique-index prefixes of the rows the
  write set holds, maintained by every write (review round 1, finding 10). An update or patch
  of an own row replaces its entry, and a delete removes it, including the delete of an own
  insert, which drops the write (`txn.rs:1163`).

#### Engine and transaction API

```rust
impl Engine {
    /// ADR-0030: commits `CreateIndex` at T0 and returns; the build runs as maintenance.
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

#### Errors and conflicts (`crates/rizzdb-core/src/error.rs`)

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
- **Index entries** (`tree = 3`): ADR-0029's key. The value is the owner `u64` LE, as in the
  key tree, and must equal the key's last 8 bytes (checked at decode). The filter keys are the
  keys without their last 8 bytes.
- **Manifest LSM entry:** `indexes: count u16`, then per index `index: u32 | state: u8` (1
  `Building`, 2 `Backfilled`) `| tree` (the `LsmTree` encoding of `rows`/`keys`). The entry
  lists exactly the table's ordered indexes that are not dropped at the manifest's catalog
  state. An index whose `CreateIndex` is above the entry's `replay_from` may be missing, and
  replay adds it.
- **Temporary backfill files** (`<id>.run`, origin tag 4 `Backfill`) are never referenced by
  the manifest. The orphan scan (`crates/rizzdb-log/src/files.rs`) deletes them at open.
- **Reference tables:** full-state `.tbl` checkpoints are unchanged. The reference indexes are
  rebuilt from the rows at load (derived; the oracle need not persist them).
- **Bitmap index files** (ADR-0022) are unchanged except that `drop_index` retires them.

### Algorithms

#### Write path

1. `insert`, `update`, `update_columns` (under the catalog hold, as today): for each unique
   index of the table at the snapshot's catalog version that is not dropped, and whose new
   tuple has no NULL and, for an update, differs from the old: probe at `read_ts` with
   `TableReader::index_probe`, skipping an owner this transaction rewrote. Check `own_tuples`,
   and record the probe's completion flag. An owner found is `UniqueViolation`. The write also
   records `old_entries` and updates `own_tuples`.
2. `prepare` builds the `IndexDelta`s and the taken/freed prefixes from the after-image and
   `old_entries`, outside the section. Nothing is re-read.
3. Validation in the section, in this order:
   1. row conflicts;
   2. primary-key conflicts;
   3. **index conflicts**: for each taken prefix,
      `key_changed_after((t, Index(i)), prefix, read_ts)`;
   4. the **`index_version` rule**: a written table whose latest `index_version` is above the
      snapshot's is `SchemaChanged`. It sits beside the shape rule (`txn.rs:1536`), inside the
      "catalog version moved" branch, which a create or drop always enters;
   5. the **completion-flag rule**, on every commit and outside that branch (review round 1,
      finding 9): for each write that takes a tuple of a unique index `i`, `SchemaChanged` if
      `complete(i)` is set and the write's probe was not.
4. `conflicts.record` records the primary key and every taken and freed prefix.
5. `apply` (publish step): after the key-tree append, each delta appends a tombstone of `old`
   and a put of `new` to the index's keylog at `commit_ts`. Indexes in `Building` are written
   too (ADR-0030 decision 2), and a delta of an index the table no longer holds is skipped.
   Each `MemRoot` publish covers every tree.
6. **Replay** builds the same deltas from `ResolvedRows` (the superseded version and the
   after-image), for the table's ordered indexes attached at the record's commit timestamp.
   By step 3.4 that is the set the live commit used.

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
- **Availability** (ADR-0030 decision 7, review round 1, finding 5): a read answers
  `NotCovered` unless the index is `Ready` at the snapshot **and** not dropped in the latest
  catalog (equivalently, the table still holds its tree). A snapshot older than a drop still
  lists the index, but gets `NotCovered`. A `ChunkedRead` keeps the root it opened with, so a
  read open at the drop finishes.

#### Online build (ADR-0030)

Per ordered index, a build state machine driven by `TableStorage::build_step` (the LSM
storage task, with the flush and compaction backoff) or by a build task for reference tables.
Each step does bounded work (ADR-0019):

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
   compactions stop above the last level and **elide no tombstone**: `at_base`
   (`crates/rizzdb-lsm/src/compact.rs:132`) is treated as false for a `Building` tree, and
   `droppable` counts no tombstones for it (review round 1, finding 2). Otherwise a tombstone
   at `c > S` of a tuple the scan saw at `S` could vanish into the reserved, empty last level,
   leaving the backfilled entry visible. The compaction picker also **skips level
   `LEVELS − 2`** of a `Building` tree (review round 2, finding 2): `score()`
   (`crates/rizzdb-lsm/src/compact.rs:114`) would keep choosing it once it is over target,
   but its output level is reserved, so it would be a busy loop. The level grows past its
   target by the write volume of the build, which `index_build_state` reports (bytes above the
   last level), and the first compaction after the install catches up.
5. **Flag:** an O(1) hold of the commit section sets `complete(i)` and notes `F`.
6. **Validate** (unique only): wait for `visible_ts ≥ F`, then scan the tree at
   `V = visible_ts` for adjacent visible entries with one non-NULL prefix. On a duplicate, go
   to 8.
7. **Ready:** `index_ready(i)` commits `IndexReady` in a drained section. From its catalog
   version on, snapshots read the index and the planner uses it.
8. **Fail:** `drop_index(i)` with the reason kept for `wait_index_ready`.

A step that fails with `Io` releases its pin, deletes its temporary files and retries the
whole build with backoff. The build is idempotent (decision 3 of ADR-0030: entries at `T0`
from any `S`).

#### Recovery

- Index trees are **authority** (ADR-0029 decision 1): they share the table's `replay_from`
  and manifest entry, have no `RepKey` and no coverage, and are never rebuilt by
  `content_fallbacks`. A corrupt index run is `StorageCorrupted` for the table, with the
  corrupt-tree fast fail.
- **Attachment is driven by the catalog, not by meeting the record** (review round 2, finding
  4). At open, before replay, the table attaches every ordered index of the recovered catalog
  with `T0 ≤ replay_from`. Its tree is in the manifest entry: an install at or above `T0`
  lists every tree of the table. An index with `T0 > replay_from` attaches when replay
  reaches `T0`. Commits above `T0` replay their entries; below `T0` they write none.
- After replay: a `Ready` index (`IndexReady` replayed) is done. A `Backfilled` index resumes
  at step 5. A `Building` index keeps its tree (the runs flushed during the build and the
  replayed write-only entries, all above `T0`) and restarts at step 1 at a new snapshot. Its
  last level is empty, because no compaction wrote it during the build and an install is
  atomic, so the restart's entries at `T0` land below every write-only entry, as ADR-0030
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
   and the `ORDER BY` columns are a non-empty prefix `c(m+1), …, c(m+j)` of the remaining
   index columns, in one direction (all ascending or all descending). Entries with equal
   `ORDER BY` values are ordered in the index by the later columns and then `RowId`, not by
   `RowId` alone (the executor's tie order, `exec.rs:104`). So in **both directions** the read
   keeps the whole tie group at the cut (review round 1, finding 4):
   - ascending: the first `n` entries, then every following entry whose `ORDER BY` values
     equal the `n`-th's;
   - descending: the last `n` entries, plus every earlier entry whose `ORDER BY` values equal
     the `n`-th from the end.

   The fetched rows are re-sorted by `RowId` before `order_rows` (as `rows_to_batch` does for
   every row scan, `exec.rs:43`; review round 2, finding 5). The executor's stable sort then
   gives its own tie order and the limit applies as usual, so the result equals the residual
   plan's.
4. `explain`: `OrderedIndex {name} eq=(…) range=(…) keep=first|last(n)`. The `Trace` gains
   `rows_fetched` (rows the index read materialized), which the e-shop's report line reads.

### Concurrency

- Index deltas are encoded in `prepare`, outside the section. The section adds O(unique
  tuples) hash lookups in validation and O(tuples) records; `apply` adds one keylog append
  per delta under the table's writer lock (rank as today).
- The completion flag's write is the only new section hold (O(1), ADR-0030 decision 4):
  `Release` store under the section, and an `Acquire` load at probe and in validation.
- Builders hold a maintenance pin (ADR-0017's version horizon) for the scan; long builds hold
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
    `index_lookup` returned; post, the rows of the query's trace;
  - a second latency per operation in paced mode, the **service time** from the operation's
    execution start (the existing figure counts from its scheduled start), with both p99s
    and the sample count in the report.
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
- **Results** in `docs/archive/experiments/phase-23-results.md`, with the Phase 22 post medians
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
- **Post:** one seek, ≈ 4 300 entries of 24-byte keys (≈ 32 blocks) kept as their key and
  `RowId` (`keep = last(20)`: no tuple decoded but at the cut, no row; review of items 12–13:
  each entry is an owned `Key`, not a bare `RowId`, an allocation per entry unless the key
  is short enough to be inline, item 13b), then a `multi_get` of 20 rows: ≈ 0.45–0.9 ms.
  The service-time ratio is ≈ 0.1–0.17.
- **Where it is gated:** in the closed loop the p99 is mostly queueing behind facet operations
  on saturated CPUs, which no index changes (review round 1, finding 7), so the closed-loop
  ratio is only reported. The paced run at 180 ops/s, below saturation, gates the service-time
  p99 (from execution start), which excludes a client's own earlier operations. The gate
  sits at 0.5 ×, not at the estimate, because CPU sharing with facet operations still
  stretches it. The deterministic
  rows-fetched line (≤ 21) is the main gate. The p50 gate (1.5 ×) keeps light customers (a few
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

- **Index keys** (`rizzdb-core`, exit 2): the order, prefix, round-trip and never-panic
  proptests of exit 2. `IndexKeyRange::from_values` for every bound kind × prefix length,
  against a brute-force filter over sorted entries, with NULLs present (never matched by a
  range); the all-`0xFF` successor cases.
- **Schema and codec** (exit 1, item 3): `IndexDef::validate` per kind (arity, duplicates,
  dropped columns, `Float64`, nullable, primary-key overlap); goldens for the four catalog
  changes, the run header and the manifest entry; format-gate fixtures (v3 manifest, format 4
  segment).
- **Engine, per storage** (`crates/rizzdb-txn/tests/ordered_indexes.rs`, new):
  - reads equal a filtered sorted scan after random writes; own-write overlay; `limit`;
    key-only entries; `get_by_unique`;
  - uniqueness (exit 3): insert, update and patch violations; own-row violations; NULL
    tuples; an update keeping the tuple; concurrent takers of one tuple in both commit
    orders; a free-then-take in one transaction; `SchemaChanged` across the flag, and none
    for a write that takes no tuple of the index; NaN duplicates NaN; own-row checks through
    `own_tuples` (a 10 000-write transaction stays linear, by a work counter);
  - first touch (review round 2, finding 1): update → update → delete,
    patch → patch, and delete-after-update of one committed row each write exactly the
    committed version's tombstone and the final entry; insert → delete of an own row leaves
    `own_tuples` without it (a later insert of the tuple succeeds);
  - index version (exit 3): a transaction from before `T0` that writes after the scan's
    snapshot is refused with `SchemaChanged`, and the index equals a fresh build; the same
    across a drop; `IndexReady` does not refuse writers;
  - build (exit 4): a held backfill with concurrent commits; writes during the build that
    update, delete and re-insert scanned rows; a unique build over existing duplicates and
    over duplicates created during the build (both fail and drop); restart from each
    persisted state; tombstones of scanned tuples written after `S` and compacted before the
    install are kept, and the ready index has no stale entry;
  - drops (exit 5): reads `NotCovered` at a snapshot older than the drop that still lists the
    index; a read open across the drop finishes on its root; a probe of a dropped index is
    skipped and its writer refused by `index_version`; planner fallback; `drop_column` after
    drop; files retired; reopen after a drop.
- **LSM** (`crates/rizzdb-txn/src/lsm/tests.rs`, `rizzdb-lsm`): index trees flush and compact
  with the table; prefix Bloom filters skip runs (counter); the last level is not written
  during a build; under `RIZZDB_LSM_TINY`, a build held across several flushes and
  compactions of the table never picks level `LEVELS − 2` of the building tree, the storage
  task does not spin (a step counter), and `index_build_state` reports the upper bytes; a 32-byte header with a wrong `(tree, table, index)` is `StorageCorrupted`;
  `RIZZDB_LSM_TINY`.
- **Recovery** (`recovery_v2.rs`, `lsm_checkpoint_wal.rs`): an index created above
  `replay_from` (replay attaches it), below it (manifest has it), in each build state; drops
  replayed; temporary backfill files deleted by the orphan scan.
- **Query** (`rizzdb-query`, exit 6): the planner rule's choices; `ORDER BY … LIMIT` pushdown
  ascending and descending with ties at the cut, where the ties differ in later index columns
  (so index order is not `RowId` order) and where `ORDER BY` covers only part of the
  remaining columns; a property test that the index plan equals the residual plan over random
  filters, orders and limits; `explain`.
- **Model differential** (`tests/model`, `crates/rizzdb-txn/tests/differential.rs`, exit 9): ops
  `CreateIndex { table, columns, unique }` (followed by `WaitIndexReady`), `DropIndex`,
  `DropProjection`, `IndexRange`, `IndexEntries`, `GetByUnique`, on `items` (nullable `value`)
  and `lines`/`codes` (composite, `Text` and `Date`). The model evaluates them from its rows,
  and the engine must return the same rows, errors and `UniqueViolation`s. All three storages
  and `RIZZDB_LSM_TINY`.
- **Crash loop** (`crates/rizzdb-bench/src/crash.rs`, exit 9): the workload gains an ordered
  unique and a non-unique index, index DDL during the run, and crash points in every build
  step (the build's file writes go through `SimVfs`). After every recovery, each `Ready`
  index equals a fresh build of the recovered table (entries and owners), so replayed deltas
  are checked against live ones.
- **Memory** (exits 4 and 7): the backfill bound with the counting allocator, block cache
  disabled for that test; the `ltm` run, where the build's sort buffer is counted against the
  `rizzdb-memory` ceiling (decision 15).
- **Loom:** DDL atomicity with `index_added` and the completion flag (a probe that loads the
  flag before or after the section's store).
- **Work bound** (`tests/work_bound.rs`): an index probe and an index-range chunk report
  bounded reads.
- **check-disallowed:** the dispatch check still holds (`Float64` handling of index components
  stays in `key.rs`, through `physical()`).

## Decisions

Taken by agent judgment under the P2 delegation; to be summarized in a P2 decision log row on
approval.

1. **Ordered indexes are trees of their table, maintained in the commit** (ADR-0029), not
   asynchronous representations. Uniqueness needs it, and the history read must see the commit
   that inserted the order.
2. **One entry layout, `tuple ‖ RowId`, for unique and non-unique indexes**, with uniqueness on
   the prefix and Bloom filters over prefixes (ADR-0029 decisions 2–3), so a build can detect
   duplicates and one code path serves both kinds.
3. **NULLs distinct, ranges never match NULL** (SQL semantics; PostgreSQL's default).
4. **No covering columns** in this phase (the plan leaves it to the spec). History fetches 20
   rows, and covering would add a value format and write amplification for updates of
   included columns.
5. **Online build with backfill at `T0`**, a completion flag flipped in an O(1) section hold,
   one validation pass, then `IndexReady` (ADR-0030). Writers whose probe predates the flag
   retry with `SchemaChanged`.
6. **Dropped representations answer `NotCovered` at every snapshot** (ADR-0030 decision 7)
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
11. **Keep the completion flag** (draft open question 1), with the `index_version` rule
    (finding 1) and the flag checked on every commit, only for writes that take a tuple of the
    index (finding 9). One retry per in-flight writer is acceptable for the prototype.
12. **Keep `NotCovered` for dropped representations** (draft open question 2), with the
    availability check against the latest catalog, roots kept by open reads, and probes of
    dropped indexes skipped (finding 5).
13. **Composite-primary-key pushdown stays out** (draft open question 3): a Phase 24
    follow-up, beside that phase's planner work. ADR-0025's leading-column rule is unchanged.
14. **One `IndexDef` with a kind** (draft open question 4): one id space for `drop_index` and
    `ColumnInUse`; the bitmap call sites change mechanically in item 3.
15. **The sort buffer is a separate setting** (`LsmConfig::backfill_buffer_bytes`, default 4
    MiB; draft open question 5). It is not charged to the memtable budget, but it is counted
    against the `rizzdb-memory` ceiling of exit 7.
16. **Index trees are authority** (finding 10): they share the table's `replay_from`, a
    corrupt run is `StorageCorrupted` for the table, and no `content_fallbacks` rebuild
    exists for them.

## Open questions

None. The draft's five were decided in review round 1 (decisions 11–15).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-23/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Bench: suite `indexes` (reads + `eshop --rate 180`), `history rows fetched/op` line; runs `p23-pre-1..3` | Dry run of the suite; the line in a developer-VM run; pre runs in the bucket | Phase 22 closed | Implemented (note 1; pre runs `p23-pre-1..3` in `7a3c592`) | `d999aa9` |
| 1 | Format generation: `MANIFEST_V4_MAGIC`, `SEGMENT_FORMAT = 5`, `FORMAT_VERSION = 4`, refusal of v3 manifests and format 4 segments; fixtures | Format-gate tests; nothing deleted on refusal; full DoD | 0 | Implemented (note 2) | `c0e7433` |
| 2 | Index keys: `IndexColumn`, `Key::encode_index` / `encode_index_prefix` / `decode_index` with NULL and `Float64` components, `IndexKeyRange::from_values`; `DataType::is_ordered_index_type` | Exit 2 proptests; range tests | 1 | Implemented (note 3) | `852ae23` |
| 3 | Schema and catalog: `IndexKind`, `IndexDef::validate`, catalog `ready`/`dropped`, version-filtered `indexes_of`/`projections_of`; codec for `CreateIndex` kinds, `DropIndex`, `DropProjection`, `IndexReady`; bitmap call sites through `bitmap_column()` (mechanical) | Schema and codec tests, goldens; full DoD | 1 | Implemented (note 4) | `13014e5` |
| 4 | Write path on reference storage: `IndexDelta`, `Applied::index`, first-touch `old_entries` and `own_tuples`, `Prepared` deltas and prefixes; `ConflictTable` by `KeySpace`; probes; index conflicts; the `index_version` and completion-flag rules; `UniqueViolation`, `ConflictTarget::IndexKey`; **replay deltas** from `ResolvedRows` at the record's index set; the traits' **`index_added`, `index_dropped` and `index_probe`**, with the **reference index maps** (review round 2, finding 3). A `#[doc(hidden)]` `create_ordered_index_empty`: in the drained section it refuses a table whose row sequence was ever allocated (`ApplySink::sequence_allocated`, one atomic load, no scan: ADR-0019), then commits `CreateIndex` and `IndexReady` together with no build | Conflict-table unit tests; uniqueness, first-touch and index-version tests on reference storage; reopen after commits (replayed entries equal live ones); the empty check refuses a table after an aborted insert | 2, 3 | Implemented (note 5) | `7cdae20` |
| 5 | Reference reads and the remaining traits: `index_range`, `build_step`, `complete` (reference: an empty table only); `Txn::index_range` / `index_entries` / `get_by_unique` with overlay and the availability rule; `Reader::index_range` | Read tests on reference storage; reopen with an index (attachment by `T0` against `replay_from`) | 4 | Implemented (note 6; review fixes note 7) | `83b08c8`; review fixes `phase-23/review-1-5` |
| 6a | LSM refactor without behavior change: a table's trees as a list (rows, keys) in `MemWriter`, `MemRoot`, `Uninstalled`, `Version`, flush, compaction, install, storage view, `LsmEntry` | Every LSM test unchanged; exit 1's `rg` check; `lsm-reads` locally within noise | 1 | Implemented (note 8) | `phase-23/6a` |
| 6b | LSM index trees: `Tree::Index`, 32-byte run header, prefix Bloom filters, keylog per index, apply of deltas, `index_probe` and `index_range` over one root, manifest `indexes` (state `Backfilled` only, written by the empty create); loom DDL model with `index_added`. LSM tables take only `create_ordered_index_empty`; nothing can put an LSM index in `Building` yet | LSM-vs-reference harness with indexes; LSM tests of the test plan; recovery of a ready LSM index (above and below `replay_from`); `RIZZDB_LSM_TINY` | 5, 6a | Implemented (note 9) | `phase-23/6b` |
| 7a | Build on every storage: the public `create_ordered_index` and `wait_index_ready` for **non-unique** indexes (unique refused with `Unsupported` until 7b); scan at a pin, sort buffer, spills, merge into the last level, install with `Backfilled`, the compaction rules (last level reserved, no tombstone elision), `IndexReady` after the install, retry on `Io`; the **recovery rules of `Building` and `Backfilled`** (restart, resume) | Build tests (held backfill, concurrent writes, tombstones across compaction, restart per state); exit 4's memory bound | 6b | Implemented (note 10) | `phase-23/7a` |
| 7b | Unique builds: the completion flag in the section, the validation pass, failure as `drop_index`, `index_build_state`; unique allowed in `create_ordered_index`; recovery resumes a `Backfilled` unique index at the flag | Unique build tests (existing and concurrent duplicates); `SchemaChanged` across the flag; loom flag model | 7a | Implemented (note 12; after item 8) | `phase-23/7b` |
| 8 | Drops: `drop_index` (bitmap and ordered), `drop_projection`, `index_version` bump, the availability rule against the latest catalog, skipped probes, `ColumnInUse` over live representations (`ddl.rs:342`), retirement of trees and files; **replay of drops** | Drop tests; recovery of drops; full DoD | 7a | Implemented (note 11; done before 7b, which needs `drop_index` for a failed build) | `phase-23/8` |
| 9 | Planner: `Scan::OrderedIndex`, the choice rule, `keep` pushdown with the tie rule, `explain`, fallback on `NotCovered` | Query tests; pushdown property test (exit 6) | 5 | Implemented (note 13) | `phase-23/9` |
| 10 | Model: index DDL and read ops, uniqueness errors, NULL and `Float64` columns; `EngineTarget` | Model differential on three storages and `RIZZDB_LSM_TINY` (exit 9) | 7b, 8, 9 | Implemented (note 14) | `phase-23/10` |
| 11 | Crash loop: indexes and index DDL in the workload, build crash points; recovery tests of the test plan | Crash-loop campaign (exit 9) | 7b, 8 | Implemented (note 15) | `phase-23/11` |
| 12 | `ltm` with an ordered index: backfill after the load, index reader, full index verification | Exit 7 on the developer VM | 7b | Implemented (note 17; exit 7 met) | `phase-23/12` |
| 13 | E-shop and bench: `orders_customer_created`, history as a query with `ORDER BY created DESC LIMIT 20`, `EMULATIONS`; `lsm-reads` index kinds | `check_stock` passes; history results equal the client-side sort on a small run; exit 8's deterministic line locally | 9, 7b | Implemented (note 18) | `phase-23/13` |
| 13b | The carried Phase 22 regression (P2 decision log row 16: warm point by key 1.22 × pre, 1.14 × the control; point by `RowId` warm 1.12 ×): decision 16's inline short key, and what a profile finds on the warm point path | Local `lsm-reads` and `latency` before/after; the gate stays exit 10 in the post runs | 13 | Implemented (note 20) | `phase-23/13b` |
| 14 | Measurement: runs `p23-post-1..3`; `docs/archive/experiments/phase-23-results.md` | Exits 8, 10 and 11 met, or the miss recorded and taken back to design | 10, 11, 12, 13, 13b | Implemented (note 21; one miss recorded) | `phase-23/14` |

Size estimates (non-mechanical lines): 4 about 450; 5 about 450; 6a about 400 (mostly moving
the pair into a list); 6b about 500; 7a about 450; 7b about 300; 9 about 350. Item 3's bitmap
call-site changes and item 6a's moves are counted separately and listed in the items' notes.
Items 2–3 and 6a are independent once item 1 has landed. Every item that introduces a
persisted state (6b: `Backfilled` from the empty create; 7a: `Building`; 7b: a unique index's
flag; 8: drops) lands its recovery rule and test in the same item (review round 1, finding 6).

## Implementation notes

1. **Item 0.** `OpStats::service` holds the service-time quantiles from the operation's
   execution start (after a paced client's sleep). `OpStats::latency` keeps counting from the
   scheduled start; the two are equal in a closed loop except for clock reads. The report
   prints a second table, `service time (from execution start; …)`, after the latency table;
   the history gate of exit 8 reads its `history` row and its count (≥ 2 000). `history`
   returns the rows its read fetched (pre: every order of the customer, before the client's
   truncation), reported as `history rows fetched/op: mean M, max X`. The suite `indexes`
   (`scripts/bench/gce-startup.sh`) is `suite_reads` plus `eshop --rate ${RIZZDB_RATE:-180}
   --seconds ${RIZZDB_PACED_SECONDS:-120}` into `eshop-paced-nvme.txt`. A developer-VM run
   (5 000 products, 5 s at 100 ops/s) showed both lines: history rows fetched mean 51.0, max
   282; history service p50 52 µs against 198 µs from the scheduled start (the paced client's
   wake-up delay).
2. **Item 1.** `MANIFEST_V4_MAGIC` is written and read. A CRC-valid format 3 manifest is
   `Unsupported` (`MANIFEST_V3_UNSUPPORTED`, "a database written before Phase 23"), and
   `bootstrap` counts it as a database. WAL `SEGMENT_FORMAT = 5`; a format 4 segment that must
   be read is refused (`FORMAT_4_UNSUPPORTED`), parses with record format 3, and after a format 5
   segment is corruption, as every older format is. The legacy scan of a manifest-less
   directory refuses format 4 segments holding data. Payload `FORMAT_VERSION = 4`;
   `PAYLOAD_FORMAT_3` is written by the fixtures only and refused by `decode_record`. The
   layouts are unchanged here: items 3 and 6b change the catalog records and the manifest's LSM
   entry inside this generation. `recovery_v2.rs`'s format-gate test runs for both the Phase 22
   and the Phase 23 generation (`refuses_older_generation`).
3. **Item 2.** `IndexColumn { data_type, nullable }` (`IndexColumn::of(def, c)`) and
   `Key::encode_index`, `encode_index_prefix`, `decode_index` and `index_prefix` (the entry
   without its 8-byte `RowId` suffix) in `key.rs`. `DataType::is_ordered_index_type` is in
   `types.rs`. The float form is `f64::total_cmp`'s order, which is `F64`'s; decoding refuses a
   non-canonical float (`-0.0`, another NaN) and a marker other than `0x00`/`0x01`, so every
   decoded entry re-encodes to its bytes. **`IndexKeyRange` is a type alias of `KeyRange`**
   (entry bytes are keys) and its constructor is **`KeyRange::index(cols, eq, lower,
   upper)`**, not `IndexKeyRange::from_values`: the bounds are single values on column
   `eq.len()`, so `contains`, `is_empty` and `bounds` are shared with primary-key ranges. NULL
   in `eq` or in a bound is `NullViolation`, and a bound with `eq` covering every column is
   `ArityMismatch`. Tests: the order, prefix, round-trip and canonical-decode proptests (1 024
   cases each), fixed bytes and errors, and a brute-force filter against the byte range with
   NULLs and floats present.
4. **Item 3.** `IndexDef { id, name, table, kind: IndexKind }` with `IndexKind::Bitmap { column }`
   and `IndexKind::Ordered { columns, unique }`, `IndexDef::bitmap(..)`, `columns()`,
   `is_ordered()`, `is_unique()` and `bitmap_column()` (panics for an ordered index; the bitmap
   code paths call it, mechanically replacing `.column` at 31 sites, and the planner's bitmap
   rule skips ordered indexes). `MAX_INDEX_COLUMNS = MAX_KEY_COLUMNS`.
   - **Durable catalog** (`rizzdb-log`): the three changes are records with tags 6–8 and validated
     by `meta::validate_lifecycle`: the object exists and is not dropped, and `IndexReady` needs
     an ordered index not yet ready. Dropped objects stay in `indexes` / `projections`, so ids
     stay dense, and their drops and readiness are in a new
     `DurableMeta::lifecycle: CatalogLifecycle` (also on `DurableState`, the history's
     `meta_at`, the full-state checkpoint encoding and its DDL count). A dropped object's name is
     free again, and `DROP COLUMN` ignores dropped representations.
     `DurableMeta::live_projections()` / `bitmap_indexes()` are the representations: recovery's
     manifest check, `loaded::load`, `finish_report`, the engine's representation maps and its
     maintenance list use them. So an ordered index never gets a derived entry or a `RepId`
     (ADR-0029 decision 1), and a dropped one is never rebuilt.
   - **Engine catalog** (`rizzdb-txn/src/catalog.rs`): a `lifecycle: Vec<LifecycleEntry>` counted
     in `catalog_version_at` / `latest_catalog_version`, with `index_dropped`,
     `projection_dropped` and `index_ready` at a version. `Txn::indexes_of` / `projections_of`
     leave out what is dropped at the snapshot. Availability against the latest catalog
     (finding M5) is item 5's and item 8's. `open.rs` rebuilds the entries from the history.
     Nothing writes the new records yet: items 4 (`IndexReady` by the empty create), 7b and 8
     do.
   - The spec's change table names catalog fields `ready`/`dropped` on the entries; they are a
     separate lifecycle vector instead, because each record has its own catalog version and
     the version computations need them.
5. **Item 4.** The write path lives in `crates/rizzdb-txn/src/ordered.rs`:
   - `OrderedIx` is an index as the write path encodes it.
   - `TxnIndexes` holds the old entries (first touch only, never overwritten), the own tuples
     (a hash of `(table, index, prefix) → row`, plus each row's tuples so that a rewrite or
     delete removes them), and the probes.
   - `deltas` builds a write's `IndexDelta`s and its taken and freed tuples in `prepare`.
   - `replay_deltas` builds replay's from the superseded version and the after-image.

   Each write's check function (`insert_check`, `update_check`, `update_columns_check`,
   `delete_check`) ends with `Txn::index_check`, before the read guard's leave: it reads
   nothing new (it reuses the version the check read) except one `index_probe` per unique
   tuple the write takes. It reads the completion flag *before* the probe. A row that keeps
   its tuple carries its earlier probe forward, so an own insert updated without changing its
   tuple does not trip the flag rule.

   Validation runs the index conflicts (`ConflictTable` keyed by `(TableId, KeySpace)`) after
   the primary-key ones, then the completion-flag rule on every commit, and, inside the
   "catalog version moved" branch, the `index_version` rule over every written table, deletes
   included (`Catalog::index_version`). `Pending` and `catalog::apply_commit` carry the deltas
   to `Applied::index`.

   **Replay:** `EngineReplay` attaches the ordered indexes of the checkpoint's catalog at open,
   with their creation timestamps, and the ones created after the checkpoint through new
   `ReplayTarget::create_index` / `drop_index` hooks. A record writes the entries of the
   indexes created before it.

   **Reference storage** (`RefIndex` in `Versions`): `index_added` builds from every stored
   version (an O(rows) hold of the table's lock, acceptable for the test oracle and for
   item 4's empty tables). `apply` inserts new entries and never removes old ones (reads check
   visibility and the row's current tuple). `index_probe` walks the prefix's entries.

   `create_ordered_index_empty` (`#[doc(hidden)]`) checks `ApplySink::sequence_allocated` and
   calls `index_added` before the WAL append, so an LSM table (default `Unsupported` until item
   6b) or the columnar test authority refuses with nothing written. The bitmap reads
   (`index_query`) refuse an ordered index with `Unsupported`. The checkpoint capture, the
   engine's representation maps and the log's test fixtures list representations through
   `live_projections()` / `bitmap_indexes()`, so an ordered index gets no derived entry.

   **Tests** (`tests/ordered_indexes.rs`): uniqueness at the snapshot (insert, update, patch,
   NULLs, a kept tuple), own rows (including a free-then-take and an own insert deleted), both
   commit orders of concurrent takers, first touch (update → update → delete, patch → patch),
   the `index_version` rule, the empty create's checks, a composite unique `(Int64, Float64)`
   with NaN and ±0, and replay with the index below and above a checkpoint. A conflict-table
   unit test covers the key space. The completion-flag rule has no incomplete state to test
   until item 7b.
6. **Item 5.** The read trait method is **`TableReader::index_entries(ts, index, range, after,
   max) -> IndexChunk { entries, last, more }`**, a chunk of visible `(entry, RowId)` pairs
   with at most `max` entries walked, instead of the spec's `index_range(.., projection) ->
   ChunkedRead`. Rows are fetched by the `Txn` through the existing `multi_get`, so every
   storage implements only the entry walk. Reference: the entry set's range after `after`,
   keeping an entry if its row is visible and still holds its tuple. `build_step` and
   `complete` are not added yet: the reference index is complete when it is added
   (`ApplySink::index_complete` defaults to `true`), and the build arrives in item 7a.

   `Txn::index_range` / `index_entries` / `get_by_unique` (`crate::ordered`, as an `impl Txn`)
   check availability first: ready at the snapshot (`Catalog::index_ready`), and not dropped
   in the **latest** catalog (`Engine::catalog_snapshot`), else `NotCovered`. They then read
   committed chunks of `work_batch` entries, skip rows the transaction wrote, and stop once
   `limit` committed entries are kept (own rows only add). Own rows whose entry is in the
   range are merged in entry order and the result is cut at `limit`. Committed rows come from
   one sorted `multi_get`, conformed, in entry order; a missing one goes through
   `missing_index_row`. `get_by_unique` builds the full-tuple range (`KeyRange::index`, which
   refuses NULL) with `limit = 1`, and refuses a non-unique index.

   `Reader::index_range` (`rizzdb-query`) has a default `Unsupported` and the `Txn`
   implementation; `try_index_range` (`NotCovered` without waiting) is left to item 9, which
   is its first user. Tests: a seeded randomized comparison with a filtered, sorted scan
   (inserts, updates, deletes, NULLs, inside the transaction and after commits or aborts,
   with limits, key-only entries), plus `get_by_unique` with own rows, the bitmap/ordered
   refusals both ways, and a reopen.
7. **Review of items 1–5.** `RowLookup::keep_row(table)` (default `false`) makes
   `validate_commit_rows` keep the superseded row of a put or delete, not only of a patch; the
   engine's replay target answers `true` for a table with attached or pending ordered indexes,
   so replayed updates and deletes carry their old entries. Open no longer attaches every
   index of the checkpoint's catalog: one with `T0 > replay_from` is pending and attaches
   before the first replayed record of its table above `T0`, or at the end of replay
   (`RecoveredTable::pending`, "Recovery"'s attachment rule; a replayed `DropIndex` removes a
   pending one). The reference storage asserts in debug builds that every applied delta
   (live and replayed) equals the one its chain implies (`Versions::check_index_deltas`). The
   completion-flag rule now runs after the `index_version` rule, a failed `CreateIndex`
   append of the empty create detaches the index again, an undecodable entry in
   `index_entries` is `StorageCorrupted`, and an index the storage no longer holds during a
   read is `NotCovered`.
8. **Item 6a.** A table's trees are a list, the row tree first and the key tree second:
   - `rizzdb-lsm`: `Version { trees: Vec<Levels> }` (`from_trees`, `trees`, `get`, `tree`;
     `with_tree` replaces or appends; `Version::new(rows, keys)` and `rows()`/`keys()` stay
     for the two primary trees, all `#[inline]`). `Tree` is `Ord`, with `PRIMARY`,
     `kind()`/`of_kind()` (the manifest's `LsmTreeKind`) and `is_key_form()`.
     `FlushJob::of_trees` flushes the row log and a list of key logs (`FlushJob::new` stays for
     the pair), and `FlushOutput::runs` lists one run per tree with entries.
   - `rizzdb-txn` LSM authority: `MemWriter`/`MemRoot` hold the row tree's delta log and
     `logs: Vec<(Tree, KeyLog…)>`, the key tree first; `MemMerge`, `Uninstalled` and the flush
     install list runs per tree; the `Version` builds of flush, install and open iterate the
     trees. The compaction state and the corrupt flags are per-tree maps
     (`compaction_state(tree)`, created at a tree's first compaction). The storage task,
     `lsm_compact` and `lsm_drain_level0` iterate `TableStorage::trees()` / `LsmProbe::trees()`.
     `StorageView::l0` (`[rows, keys]`) became `l0_full`, the first tree in list order whose
     level 0 is at `l0_stop` (the stall rule as before), and help loops on
     `TableStorage::level0_runs(tree)`. `LsmStatus` keeps its fields.
   - `rizzdb-log`: `LsmEntry` keeps its fields and encoding (the format changes in item 6b) and
     gains `trees()`, `tree(kind)`, `tree_mut(kind)`, `runs()` and `empty(..)`; the
     component rules iterate `trees()`. **`ComponentEdit::AddL0Runs` takes one list `runs:
     Vec<(LsmTreeKind, RunRef)>`** (oldest first per tree) in place of `rows` and `keys`.
   - Tests changed only mechanically: two `AddL0Runs` constructions and two destructurings,
     one `FlushOutput` access, one compaction-mutex access.
   - Exit 1's check: `rg -n 'Tree::Keys' crates/rizzdb-txn/src` finds `key_mems` (the key
     cursor's and `owner_in`'s memtables), the test verifier in `testing.rs` and the unit
     tests; no flush, compaction or install code.
   - `lsm-reads --rows 200000` locally, three interleaved runs of each binary, warm medians
     before → after: point by key 4.19 → 3.06 µs, point by `RowId` 1.71 → 1.39 µs, key range
     of 100 47.2 → 45.9 µs, `multi_get` of 100 `RowId`s 150 → 129 µs; every LSM kind within
     0.67–1.15 ×, the run-to-run spread on this VM. The read counters (blocks, Bloom probes,
     shapes) are identical. A first build without `#[inline]` on the `Version` accessors
     measured 1.2–1.4 × on point by key and key range, hence the attribute.
9. **Item 6b.** Index trees of LSM (row- and column-primary) tables:
   - `rizzdb-lsm`: `Tree::Index(IndexId)` (tag 3, `index_id()`, `from_tag(tag, index)`,
     `filter_key`). The run header is 32 bytes for every tree (`index: u32` at 24, 4 bytes
     0); a run opened for another `(tree, table, index)` is `StorageCorrupted`. Index trees
     are entries-format like the key tree; an entry's owner value must equal its key's last 8
     bytes (checked at decode). The filter holds `key_hash` of each distinct key's tuple
     prefix (one hash per distinct key, so the open check "a bit per distinct key" stands).
     `RunHandle::may_contain_prefix` (key range, then the filter, counted as a filter probe)
     and `MergeCursor::with_prefix` (only runs that pass) serve the probe.
     `Version::with_trees_of(current)` adds the trees an install's version lacks.
   - `rizzdb-log`: `LsmEntry::indexes: Vec<IndexTreeEntry { index, state, tree }>` (ascending
     ids; `IndexTreeState::{Building = 1, Backfilled = 2}`), encoded after the key tree as the
     spec's "Data formats" says; `trees()` / `tree` / `tree_mut` include them.
     **`ComponentEdit::AddL0Runs` gains `indexes`**, the table's index trees and states when
     the edit was made, **merged** into the entry (`merge_indexes`: added if missing, state
     set, never removed: removal is item 8's). A checkpoint of a table whose entry lacks an
     attached index is dirty and writes `AddL0Runs` (possibly without runs) instead of
     `RaiseReplayFrom`, so every entry with `replay_from ≥ T0` lists the index.
   - Engine: `LsmAuthority::index_added` registers the index (`Backfilled`; every LSM index
     is created complete until item 7a) and, if the version lacks the tree, adds an empty
     tree and a key log to the active memtable in one root
     (`Publisher::publish_mem_and_version`). `apply` appends each delta (tombstone of `old`,
     put of `new`, value the owner) to the index's key log; frozen memtables without the log
     are skipped by `log_mems`. Every version swap is finished under `install` with the trees
     added meanwhile (`Publisher::swap_version_with`), and `installed_locked` builds the
     entry's trees plus the attached ones. `index_probe` is a `with_prefix` merge; it walks
     the prefix's keys to the first visible one (no chunking: a probe returns one owner).
     `index_entries` walks at most `max` keys from `after` or the range's start, like the
     key range. `LsmStatus` gains `index_trees`, `index_runs` and `corrupt_index_trees`.
     `index_dropped` stays the default no-op until item 8.
   - Recovery: an LSM entry that lacks an index created at or below its `replay_from` is
     `StorageCorrupted` at open.
   - Loom: model 7 in `lsm/publish/loom.rs` (an index tree added during an install survives
     it; must-fail twin with a prebuilt version swapped as it is). It stands for the spec's
     "DDL atomicity with `index_added`" model: the catalog's DDL publication is unchanged, and
     the new race is the tree list against installs.
   - Tests: `tests/ordered_indexes.rs` runs every test on reference, LSM and column-primary
     storage (`on_storages!`), so the randomized read comparison, uniqueness, first touch,
     the index-version rule and the reopens are the LSM-vs-reference harness; under
     `RIZZDB_LSM_TINY` they flush and compact as they go. On LSM the review-6a M1 test takes
     the pending-attach path (the kept WAL leaves `replay_from` below `T0`; the end-of-replay
     attach is not reachable with the empty create, whose table has no record below `T0`).
     `lsm_index_trees_flush_compact_and_reopen` (several level-0 runs per tree, a compaction,
     a filter negative of a uniqueness probe, a reopen from the manifest),
     `run_format::index_tree_runs` (header, wrong tree/table/index, prefix filter, owner
     check), and the manifest round-trip proptests with index trees. The unit-level
     `lsm/tests.rs` harness is unchanged. The 32-byte header moved the crash loop's halts:
     `SEED_LSM` is now 584 and `PIN_LSM` 72 (`release-checked` searches, recorded at the
     constants); tests that located data blocks from byte 24 read `RUN_HEADER_LEN`.
10. **Item 7a.** Online builds of non-unique indexes:
    - **The build is an engine-side state machine** (`crate::build`, `BuildJob`), not a
      `TableStorage::build_step`: its steps (pin and scan chunk, spill, merge, install, ready)
      are the same for every storage, and only the run writing is the storage's
      (`TableStorage::backfill_write`, `backfill_merge`, `install_backfill`, `retire_files`).
      It is driven by its own task (`StorageTask::Build`) with an executor, else by
      `maintain` and `wait_index_ready`. `TableStorage::complete` is `ApplySink::index_complete`
      (LSM: the tree is `Backfilled`), and `ApplySink::index_backfilled` marks an index
      complete (the empty create, and recovery for every `Ready` index). The LSM
      `index_added` now attaches a new tree as `Building`.
    - **Reference storage:** the oracle's `index_added` already holds every version's entry
      (note 5), so its build goes straight to `IndexReady`.
    - **Install:** the backfill's runs carry `T0`, and a run's `max_ts` may not exceed the
      entry's `replay_from` (the component rule), so while `replay_from < T0` (or the table
      has no entry yet) the builder runs a flushing checkpoint, outside its job's lock and
      the maintenance rank, and retries. `ComponentEdit::InstallBackfill { index, runs }` sets
      the last level and `Backfilled`; `merge_indexes` only advances a state, so an older
      edit installed later cannot reset it. The runs are opened only once the install can
      happen: dropping the handle of an uninstalled run deletes its file (a bug the first
      version had: a waiting install lost its runs and restarted).
    - **Compaction rules** (`Picker::pick_rules`, `CompactionPlan::keep_tombstones`): a
      `Building` tree never picks level `LEVELS − 2` by score or push-down, counts no
      tombstones as droppable, and its plans (also `level0`) keep every tombstone. A test with
      `keep_tombstones` disabled fails `tombstones_written_after_the_scan_snapshot_survive_compactions`.
      The level `LEVELS − 2` rule has no test of its own (the engine tests do not reach level
      5); item 7b's `index_build_state` upper bytes and the `RIZZDB_LSM_TINY` build test of the
      test plan will cover it.
    - **Failure:** any step error retires the attempt's files, releases the pin and restarts
      the build after the storage backoff. `wait_index_ready` answers `NotCovered` at its
      timeout. `create_ordered_index` with `unique` is `Unsupported` until 7b. The empty create
      now commits `CreateIndex` and `IndexReady` in two drained sections.
    - **Recovery:** `Engine::start` (`start_index_builds`) marks `Ready` indexes complete and
      registers a build for every index neither ready nor dropped; a `Backfilled` one commits
      `IndexReady`, a `Building` one rescans at a new snapshot. The failed attempt's
      temporary files are left to the existing orphan scan at open.
    - **Tests** (`tests/index_build.rs`, every storage where it applies): writes and
      compactions during the build; tombstones after the scan snapshot compacted before the
      install; restart from `Building` (scan half done, tree flushed) and from `Backfilled`;
      the refusals and the `index_version` rule; a backfill held by the build hook with a
      thread executor while 1 000 writes commit (3 000 rows, not 100 000: debug-build time).
      `rizzdb-bench/tests/backfill_memory.rs`: the exit-4 bound with the counting allocator on
      a real directory (the `SimVfs` would count file bytes as heap), block cache off, 4 MiB
      buffer, 150 000 rows in debug and 1 M in release: a peak of about 4.8 MiB above the
      level before the build at 200 000 rows, against the 12 MiB bound.
11. **Item 8** (implemented before 7b by agreement: a failed unique build is a `drop_index`).
    `drop_index` (bitmap or ordered) and `drop_projection` share one drained section
    (`drop_representation`): the record, then for an ordered index
    `ApplySink::index_dropped`, then the catalog's lifecycle entry with, at publication, the
    representation's writer retired from the commit section and its root reset (epoch + 1, so a
    handover in progress cannot attach). After the section the state map entry, the task and
    the maintenance mutex (`remove_rep`) or the build (`end_dropped_build`, its attempt's
    files retired) go.
    - **Reads:** a bitmap index or projection that the snapshot's catalog lists but that has
      no state answers `NotCovered` (was `UnknownIndex` / `UnknownProjection`); ordered
      reads already check the latest catalog (item 5). The automatic planner's existing
      `NotCovered` fallback (`exec.rs`) keeps its results. A uniqueness probe of an index the
      storage no longer holds is skipped (the commit is refused by `index_version`).
    - **LSM:** `index_dropped` removes the index's state, its key log in the active memtable
      and its tree from the published version. Frozen memtables keep their logs, but a flush
      writes and installs only attached trees, an uninstalled flush is not held back by a
      dropped tree's run, and every version swap keeps only attached trees. **The
      `AddL0Runs` index list is now exact** when the edit applies (`ts ≥ replay_from`): an
      unlisted tree leaves the entry, so its runs leave the manifest and retire through the
      existing path. An older edit leaves the list alone. A checkpoint is dirty while the
      entry's index list differs from the attached one. At open, a tree in the entry of an
      index dropped at or below the checkpoint is detached; replayed drops detach through the
      replay hook.
    - Names of dropped indexes and projections are free again (`create_index`,
      `create_projection`).
    - **Tests** (`tests/drops.rs`): an ordered index (unique and non-unique) dropped with an
      older reader and writer, then the column, the name, the LSM tree count, its runs'
      files gone after a checkpoint, and reopens with and without a checkpoint; a drop
      during a build; a bitmap index and a projection dropped, with the drop below and above
      a checkpoint. Not tested: a read open across the drop (the index reads read every chunk
      in one call, so no read stays open across a DDL), and the planner fallback at an older
      snapshot (the existing mechanism, unchanged).
    - Item 7a's compaction rule now has its direct test,
      `tree::a_building_tree_never_compacts_into_the_reserved_last_level`.
12. **Item 7b** (after item 8). **The completion flag is separate from the tree's state**
    (agreed): `ApplySink::set_index_complete` sets it in the commit section and
    `index_complete` reads it (the probe and the validation rule); `index_is_backfilled` is
    the tree's `Backfilled` state, which the builder reads. The LSM keeps the flags in a
    leaf mutex beside the tree states; the reference oracle's flag is always set (its index is
    complete when added). The empty create and recovery (every `Ready` index) set the flag;
    a dropped index loses it.
    - Builder: after the install (or at once when the tree is backfilled, also after a
      restart) a unique index goes to **Flag**: one hold of the commit section
      (`committer_section`) sets the flag and notes `F = assigned_ts`. **Validate** waits
      (`Step::Idle`) until `visible_ts ≥ F`, pins `V`, and walks `index_entries` at `V` in
      `work_batch` chunks across steps, comparing each visible entry's prefix with the
      previous one's unless it has a NULL component. A duplicate records `UniqueViolation`
      for `wait_index_ready` and commits `drop_index` (outside the job's lock), so the index
      stays dropped after a reopen. Non-unique indexes go from the install to `IndexReady`.
    - `index_build_state` gains `upper_bytes` (the tree above its reserved last level) and
      the phases 3 flag and 4 validate (5 is ready).
    - Loom: `build::loom_flag` (a probe loading the flag before or after the builder's
      store; must-fail twin with the flag set outside the hold that notes `F`).
    - Tests (`tests/index_build.rs`): unique builds without and with existing duplicates
      (every storage; the failed index stays dropped after a reopen, writes unaffected, NULL
      tuples never duplicates); a duplicate committed during the scan (LSM storages: the
      oracle's probe refuses it at once); a writer probed before the flag retries with
      `SchemaChanged` while one taking no tuple commits; a `Backfilled` unique index resumes
      at the flag after a reopen. The test plan's `RIZZDB_LSM_TINY` build across many
      compactions with a step counter is not separate: the picker rule has its direct test
      (item 8) and the CI job runs these tests with tiny settings.
13. **Item 9.** `Scan::OrderedIndex { index, range, eq, lower, upper, keep }` (its
    `AccessPath` is `Index`), chosen in `plan` after the primary-key point and range rules and
    before the bitmap rule (a forced `Index` path tries the bitmap rule first). The planner
    considers only indexes the snapshot can read (`Reader::index_readable`: ready at it, not
    dropped since); the `NotCovered` fallback stays for a plan run after a drop. The residual
    filter is the whole filter (an index read is a superset of the matches).
    - **`keep`** is `rizzdb_txn::IndexKeep::{All, First { n, tie }, Last { n, tie }}`, read by
      `Txn::index_range_keep` (`Reader::index_range_keep`): the overlaid entries are walked
      without rows, the cut and its tie group on the `ORDER BY` columns (`tie`, decoded from
      the entries) are kept, and only their rows are fetched. `First` reads `n + 1` entries
      and doubles while the entry after the cut ties; `Last` reads the range (decision 10).
      The pushdown also requires no conjunct on a `Float64` column (its SQL equality is not
      the index's order) and exactly one equality per prefix column.
    - `explain`: `OrderedIndex {name} eq=(…) range=…, … keep=all|first(n)|last(n)`.
      `Trace::rows_fetched` counts the rows an ordered read materialized.
    - `try_index_range` is not added (agreed): ordered reads never wait (they answer
      `NotCovered` at once), so `index_range_keep` serves forced and automatic plans.
    - **Errors** (agreed): a forced `Index` query whose only candidate is an ordered index the
      snapshot cannot read (not ready, or dropped since) is `AccessPathUnavailable`, since the
      planner skips unreadable indexes; a plan made while the index was readable and run after
      its drop answers `NotCovered` (and an automatic run falls back to the row store).
    - Tests (`rizzdb-query/tests/ordered_planner.rs`): the choices and `explain` on three
      storages; 300 random queries per storage (equality prefix, ranges, `ORDER BY` of one or
      two later index columns in either direction, limits 0–11, ties at the cut that differ in
      the later columns) equal to the forced row-store plan (a test with the tie extension
      disabled fails it); a dropped index is not chosen, and an earlier plan run after the
      drop answers `NotCovered`.
14. **Item 10.** The model (`tests/model/src/model.rs`) keeps ordered indexes as
    `ModelIndex { table, columns, unique, created, ready, dropped }` in catalog versions; the
    reference storage stays the oracle of the engine's entries.
    - **Ops** (`tests/model/src/history.rs`): `CreateOrdered { slot }` (create, then
      `wait_index_ready`; a unique build over committed duplicates is `UniqueViolation`),
      `DropOrdered { slot }`, `DropItemsProjection`, `IndexRead { eq, lower, upper, limit, rows }`
      (the spec's `IndexRange` with `rows`, `IndexEntries` without) and `GetByUnique`, over four
      slots: unique `items(value)` (nullable `Float64`), `items(category, value)`,
      `lines(day, sku)` (`Date`, `Text`) and unique `codes(n)` (nullable `Int64`). The DDL is
      auto-commit, so the spec's `WaitIndexReady` is part of `CreateOrdered`.
    - **Rules the model states** (none new; review of items 10–11, L-a): the write-time probe
      checks the snapshot's committed rows and the own rows, and skips the committed probe of
      an index dropped since the snapshot (ADR-0030 decision 7, "a uniqueness probe of a
      dropped index is skipped": the probe is the snapshot read; the own-row check of ADR-0029
      decision 4 is not a probe and stays); at commit, the order of "Write path" step 3 (row,
      primary-key, index-key conflicts, then the `index_version` rule beside the shape rule);
      a commit records the tuples of the indexes of its catalog only ("Write path" steps 3.4
      and 4: by the `index_version` rule the snapshot's set is the latest, so a commit after a
      drop records none).
    - **An independent oracle** (review of items 10–11, M-2): the model evaluates index reads
      on values, never on the key encoding: `history::IndexBounds` holds `eq` and the bounds;
      an entry matches when its first components equal `eq` and its next component is
      non-NULL (unless `eq` covers every column) and within the bounds under `Value`'s total
      order (NULL first; one NaN above +∞, no −0.0: `Value::float` is canonical); entries are
      sorted by `(tuple, RowId)`. The bounds' errors (`ArityMismatch`, then `NullViolation`
      of `eq`, then of a bound) are stated on values too. Uniqueness compares value tuples;
      only an index-key conflict's reported key is encoded. The engine target encodes the
      bounds with `KeyRange::index` from its own definition.
    - `HistoryConfig::ordered_ratio` drives the reads (as a share of generated scans), a
      sixteenth of it the DDL per step, and narrows `items.value` to `-8..8` (most values) so
      unique tuples collide; with `query_ratio` a share of the queries is shaped for the
      ordered-index rule (`gen_ordered_query`). With 0 the generator draws as before.
    - Tests: `rizzdb-txn/tests/differential.rs`
      `ordered_index_histories_match_the_model_on_every_storage` (300 histories per storage,
      half with projections, the bitmap index and `items` DDL; every result kind — creates,
      failed unique builds, drops, entries, rows, reads of a dropped index, unique hits,
      `UniqueViolation`, index-key conflicts — seen at least 5 times per storage) and
      `rizzdb-query/tests/differential.rs` `ordered_index_queries_match_the_reference_on_every_storage`
      (200 histories per storage; every query on every path equals the reference evaluator,
      with ordered-index plans and pushed-down limits counted). `gen_ordered_query` also
      draws NaN, −0.0 and ±∞ literals and `Float64` equality conjuncts (L-b).
    - **Not modelled** (L-b, stated gap): a read at a snapshot where the index exists but is
      not ready (`NotCovered`), and duplicates committed during a unique validation. Both need
      a create that returns before its build in the model, so the model's creation would stop
      being atomic and the history would depend on the build's timing. Engine tests cover them:
      `index_build.rs` (`a_build_with_writes_and_compactions_equals_a_fresh_build` reads
      `NotCovered` before `IndexReady`; `a_duplicate_committed_during_the_build_fails_it`).
15. **Item 11.** The crash loop (`crates/rizzdb-bench/src/crash.rs`) and a build crash-point
    sweep; one engine fix.
    - **Workload:** the setup creates and waits for a non-unique `items(category, value)`
      (nullable `value`) and a unique `lines(price)`; a separate stream (so the driver's
      choices stay) creates or drops a run-time index named `run_time` with probability 0.01
      per step: non-unique `items(value)`, unique `lines(order, price)` (it always holds), or
      unique `side(v)`, which refuses the side inserts of a repeated `v` while it builds
      (the driver goes on without them, `unique_refusals`) and fails its validation (dropped,
      `unique_build_failures`). The builds advance in `maintain()`; LSM sort buffers are 4 KiB.
      DDL commits, a build's `IndexReady` and a failed build's drop are commits that change no
      row: the prefix bookkeeping takes them as empty commits (`catch_up`), and a halt in a
      maintenance round ends the run with an empty in-flight commit.
    - **Checks after every recovery:** every ready ordered index of the three tables equals a
      fresh build of its recovered table (the multiset of `(tuple, RowId)` entries, NULLs
      included, and no repeated non-NULL tuple in a unique index); the setup's two are ready.
      The run-time index is found again by name (an unknown create outcome, a failed build).
    - **Crash points in every build step** (`build_crash_points`, test `crashes_in_every_build_step`):
      the random halts of the loop rarely land in a build's few operations, so a sweep halts
      at every operation of one build (400 rows, scan chunks of 16 rows, 1 KiB sort buffer,
      a commit changing indexed values between steps), unique (failing over two duplicates)
      and not, on the three storages: each recovery resumes to a ready index equal to a fresh
      build, or to the unique build's failure; after a re-persist no id-named file is left
      outside the manifest except those the recovery reports it left (newer than the chosen
      manifest, or orphans kept beside a newer manifest), so the crashed builds' spills and
      uninstalled runs are deleted by the orphan scan (about 12 000 deletions). Halts per step
      (seed 23): scan with spills 1 026, install with the merge 77, flag 1, validation 9,
      `IndexReady` 1; the reference storage's index is complete when added (flag, validation
      and `IndexReady` only).
    - **Fix (recovery):** the open dropped an entry's index tree whose index the
      checkpoint's catalog does not list, as if dropped at or below the checkpoint; an index
      created after the checkpoint whose tree a flush installed is such a tree too, and the
      re-persist then met a run without a handle (`engine bug: run … installed unopened`; in a
      release build the flushed entries would have been lost). Now only an index the catalog
      lists as dropped loses its tree; one it does not list keeps it for the replayed
      `CreateIndex`, which the end of replay requires (`StorageCorrupted` otherwise). Test
      `index_build.rs` `a_tree_flushed_after_a_create_past_the_checkpoint_survives_recovery`
      (fails without the fix).
    - The test plan's other recovery tests exist from items 6b–8 (`ordered_indexes.rs`
      above `replay_from`, `index_build.rs` restart from each persisted state and the
      `Backfilled` unique resume, `drops.rs` reopen after drops); the orphan-scan deletion of
      backfill files is the sweep's check above.
    - Pinned seeds moved (the workload's operation counts), searched again with
      `release-checked` `rizzdb-experiment crash`: `crash_loop_recovers_every_time` 29 → 31,
      `SEED_LSM` 584 → 597, async pins reference 32 → 19, reference preallocated 11 → 5, LSM
      72 → 81, LSM preallocated 21 → 26 (each the first qualifying seed of its search); the
      two long pins also assert creates, drops and the per-recovery checks.
    - **Campaign (exit 9, local, `release-checked`):** seeds 1000–1199 of `crash --rows 300
      --iterations 2` per storage, `Sync` and 50 % `Async`: 1 200 runs, all pass. Per storage
      (reference / LSM / column-primary, both modes): 2 451 / 1 133 / 1 171 run-time index
      creates, 1 750 / 826 / 861 drops, 429 / 71 / 70 failed unique builds, 170 / 395 / 399
      recoveries that resumed a build, 1 768 / 1 634 / 1 631 ready indexes compared with a fresh
      build; `Sync` runs recovered 23 / 2 / 0 times at `A + 1`, the 50 % runs lost an `Async`
      suffix 141 / 96 / 90 times and recovered torn groups 6 / 1 / 0 times (the build
      crash-point sweep covers the build steps the random halts rarely reach).

16. **Review of items 10 and 11** (commit `phase-23/review-fixes-10-11`).
    - **M-1:** `create_ordered_index` attached the index to the table's storage before its
      `CreateIndex` append, so a flush installing the table during the section could list a
      tree of an id whose append then failed, and the next open refused it. The DDL now checks
      `ApplySink::supports_ordered_indexes` before the append and calls `index_added` after
      it (the section is drained: nothing commits in between; a failure there poisons, the
      record being in the log). Index ids stay dense and are not persisted as a next-id: the
      meta rules check them dense at replay, and an id appears outside the log only after
      its record's append, so a refused or unknown append (the engine is poisoned) leaves no
      trace a later create of the same id could meet. Tests (`index_build.rs`):
      `an_undone_create_racing_a_flush_reopens_cleanly` (a test hook flushes from another
      thread inside the section; it fails with the old order) and
      `an_entry_listing_an_unknown_index_tree_is_corrupt`.
    - **L-c:** an entry tree of an index the checkpoint's catalog holds but not as an ordered
      index of this table is `CheckpointCorrupted`; only a dropped index's tree leaves
      silently (same test).
    - **L-d:** `KeyRange::index_prefix(cols, eq)` (NULLs of the next column included), used by
      the planner for an equality prefix alone; documented against `index(eq, Unbounded,
      Unbounded)`, which starts above them.
    - M-2, L-a, L-b: note 14.

17. **Item 12.** `rizzdb-memory larger-than-memory --ordered` (`LtmOptions::ordered`):
    - after the load (in the build stage, before the representations when both are on), the
      ordered index `big_ver_k (ver, k)` is built by backfill to `IndexReady`. `(ver, k)` and
      not `(ver)`: an entry then names its key, so the verification checks every entry
      against the digest without reading rows;
    - an **index reader** thread reads `ver = v` with `k` in a range of 100 keys through the
      index (`Txn::index_range`) twice: the second read's rows are in key order, have
      version `v`, the content of `(k, v)` and their key's digest bounds, and a key the first
      read found at `v` whose digest state did not change must be found again (a writer
      stores its new state before it commits; a single read cannot require presence, the
      state may be one in flight);
    - the reopen must find the index ready with no build (its tree is the table's authority);
    - the **verification** walks the whole index per version in ranges of 65 536 keys: every
      entry's `(ver, k)` equals its key's digest state, and the entries count the present
      keys; the ceiling is `budget + 96 MiB`.
    - **Exit 7, run 2026-11-17** in this container (the developer VM; Intel Xeon @ 2.10 GHz,
      4 vCPUs, 15.7 GiB RAM, Linux 6.18), release build of `9238101` plus this item,
      `--budget-mib 64 --seconds 300 --ordered`: load 1 186 000 rows (256 MiB of live rows)
      in 35 s; backfill 2.9 s; heap maxima load / build / workload / reopen / verify 20.1 /
      56.8 / 69.6 / 20.1 / 45.3 MiB against the 160 MiB ceiling, **0 of 421 samples above**;
      run metadata 8.7 of 16 MiB; workload 599 960 commits, the index reader 657 132 range
      reads with 11 048 397 rows checked; reopen 0.73 s, index ready without a build;
      verification 1 213 794 index entries = the 1 213 794 present keys (1.2 s), 1 319 450
      keys checked. Verdict "within bounds". The small-scale harness test runs it with the
      representations too (`tests/experiments.rs`).

18. **Item 13.** E-shop and bench.
    - **E-shop** (`eshop.rs`): `setup` builds `orders_customer_created (customer, created)`
      by backfill after the load (waits for `IndexReady`) in place of the bitmap
      `orders_customer`; `history` runs `history_of`, the query `customer = c ORDER BY created
      DESC LIMIT 20` (`execute_traced`; rows fetched from `Trace::rows_fetched`), planned as
      `OrderedIndex … keep=last(20)`. `EMULATIONS` has no `history` entry. The facet indexes'
      attach wait uses the timestamp after the create (the create's `T0` lies below their
      coverage once `IndexReady` committed).
    - Tests (`tests/eshop.rs`): the smoke test (`check_stock` passes, every operation runs);
      `history_equals_a_client_side_sort`: after a 200-operation run, every customer's history
      equals a scan sorted by `created` descending (ties in `RowId` order) cut at 20, with at
      most 20 plus the cut's ties fetched; an unknown customer returns nothing.
    - **Exit 8's deterministic line, locally** (release, 200 000 products, 60 s): paced at 180
      ops/s, `history rows fetched/op: mean 9.3, max 20` (2 198 history samples); closed loop,
      mean 9.0, max 20 (5 303 samples, 441 ops/s). Both ≤ 21.
    - **`lsm-reads` index kinds** (`experiments.rs`): after the existing kinds, the database is
      reopened, `items_category_id (category, id)` is built by backfill (time reported:
      `ReadsReport::index_build`), checkpointed and settled, and three kinds run cold and warm
      on reopened engines like the others: `index point (category, id)` (the full tuple, one
      entry and its row), `index 100 rows of a category`, `index 100 entries of a category`
      (key-only). Their cache and Bloom counts stay out of the run's totals (exit 10 compares
      those with pre runs). **Deviation:** the spec's unique `(category, id)` is refused (a
      unique list with every primary-key column, ADR-0029), so the index is non-unique and
      the point kind reads the full tuple through `index_range` (one seek and one entry, the
      same work as `get_by_unique`).
    - **Fix found by the kinds:** a limited index read asked the storage for a whole work
      batch of entries per chunk (1 024), so 100 entries cost ~10 × their blocks (local warm
      LSM: 252 µs, 1.9 × the key range of 100). `index_read` now asks for the entries it still
      needs (`ordered.rs`); test `ordered_indexes.rs`
      `a_limited_index_read_reads_only_what_it_returns` (fails without it).
    - Local figures after the fix (`lsm-reads --rows 1000000 --ops 20000`, release, this
      container; the gates are the post runs'): warm LSM point by key 10.1 µs, unique point
      10.4 µs (1.0 ×; gate 4 ×); `multi_get of 100 RowIds` 219 µs, 100 rows of a category 104
      µs (0.48 ×; gate 1.5 ×); key range of 100 132 µs, 100 entries 58.8 µs (0.45 ×; gate
      0.5 ×). Backfill of 1 M rows: 1.9 s LSM, 0.73 s reference.

19. **Review of items 12 and 13** (commit `phase-23/review-12-13`).
    - **M1:** `eshop::history_of` asserts the history query ran on the ordered-index path
      without a fallback (`Trace::rows_fetched` counts only ordered-index reads, so any other
      plan would pass the rows-fetched gate trivially); the bench fails otherwise.
    - **M2:** since the item 13 fix, a limited read's `max` bounded the keys the storage
      walks, not the visible entries, so each short chunk re-seeked every level: a unique
      point read over a churned tuple did one seek per dead key. After a short chunk the ask
      now doubles, up to the work batch. Test `ordered_indexes.rs`
      `a_point_read_over_a_churned_tuple_does_not_seek_per_dead_key` (300 dead owners over 6
      runs: 1 057 blocks touched before, under 150 now).
    - **Lows:** the `ltm` verification walks the whole index (`KeyRange::all` in pages of
      65 536 entries, any version), checks each entry's digest state and its `RowId` against
      the key's row, and compares the count with the present keys (rerun 2026-11-17, same
      host and options as note 17: heap maxima 20.2 / 56.0 / 70.5 / 20.3 / 48.5 MiB, 0 of 412
      samples above 160 MiB; the index reader 787 578 reads, 11 460 437 rows; 1 213 804
      entries, every one matched to its row's `RowId`, = the present keys, in 6.5 s); the history
      cost model corrected (the `Last` keep holds a `Key` per entry); recovery drops silently
      only a dropped *ordered index of this table*; the model generates NULL in `eq` and in
      bounds (3 % per value), so `NullViolation` is compared (about 400 reads per storage).

20. **Item 13b** (requested by the coordinator after item 13; P2 decision log row 16 carried
    Phase 22's warm point-by-key miss here with decision 16's inline-key remedy).
    - **Inline short keys:** `Key` holds up to `Key::INLINE` = 22 bytes inline (an `Int64`,
      `Date` or `Timestamp` key, a composite of two, an index entry of one fixed-width
      column) and a longer key in one shared `Arc<[u8]>`; equality, hashing and order are the
      bytes', whichever form (a unit test over lengths around 22); `size_of::<Key>()` stays
      ≤ 24 bytes.
    - **The profile** (callgrind, deterministic; no `perf` in the container), `lsm-reads
      --rows 50000 --ops 5000`, release: an encoded `Key` costs about 314 instructions per
      point read (`Key::encode`, its allocation included) of about 32 000 for an LSM
      `get_by_key`, so the inline key saves at most about 1 %. The cost was the key log's
      tail scan (`KeyLogRoot::newest_at`): every point probe of a memtable walks its unsorted
      tail (up to a chunk, 1 024 entries) and `Arena::get` **cloned each entry**, an `Arc`
      increment and decrement per entry since Phase 22 made the entries `Arc<[u8]>` keys,
      then `memcmp`'d it. The scan now borrows the entries chunk by chunk
      (`Arena::for_each_in`, `SetOnce::with`) and rejects on the first eight bytes:
      `newest_at` 3 173 M → 1 014 M instructions, the LSM `get_by_key` 32.0 k → 25.2 k per
      call. In a callgrind `latency --storage lsm` run the same scan (the insert's duplicate
      check) fell from 30.1 % to 12.2 % of all instructions (`Txn::insert` 51 % → 35 %).
    - **Wall clock, locally** (release, this container; median of three interleaved runs,
      before = `a58f629`): with the inline key alone, `lsm-reads --rows 1000000 --ops 20000`
      LSM warm point by key 5.26 → 5.16 µs (0.98 ×), point by `RowId` 2.09 → 2.18 µs (1.04 ×),
      cold point by key 11.7 → 11.2 µs (0.96 ×); with both changes warm point by key 5.40 →
      5.60 µs (1.04 ×), point by `RowId` 2.90 → 2.01 µs (0.69 ×), cold point by key 12.2 →
      15.5 µs (1.26 ×, one of three runs at 12.2), key range of 100 warm 0.93 ×. `latency
      --storage lsm --seconds 60` single-row commit p50: 67.1 → 63.5 µs (inline key), 61.2 →
      65.0 µs (both). The runs spread ±10–20 % between repetitions, more than the changes,
      as in Phase 22 note 54: the local clock does not resolve them, the instruction counts
      do. The gate stays exit 10's in the post runs (point by key cold and warm ≤ 1.05 ×
      pre), where the warm pass reads after the reopen with the memtables the tail scan
      walks.
    - Tests: `rizzdb-core` key tests (inline/shared equality, hash, order); `rizzdb-column`
      `arena_tests::borrowed_reads_equal_get` (chunk boundaries, empty ranges); the key-log
      tests and the full suite unchanged.

21. **Item 14, the measurement** ([results](../experiments/phase-23-results.md)). Post runs
    `p23-post-1..3` at `1c57e7c`, all on kernel `6.1.0-56` like the pre runs, so no control
    run.
    - **Met:** history rows fetched 9.2 mean, max 20, in every post run (pre 208, max 4 381);
      paced history service-time p99 3.48 ms against 44.9 ms (0.077 ×, 4 327 samples per
      run); checkout, cart and price_stock p50 0.86 / 1.00 / 1.06 × (service time); closed
      loop 441 against 370 ops/s (1.19 ×); point by key cold and warm 1.00 / 1.01 ×; key
      range blocks 4.27 against 4.33; commit p50 1.095 × (one post run at 50 µs); analytics
      Q1–Q3 1.00 / 1.00 / 0.96 × with equal checksums; the index read kinds 1.90 ×, 0.61 ×,
      0.37 × against gates of 4 ×, 1.5 ×, 0.5 ×.
    - **Missed:** paced history p50, 396 against 184 µs service time (2.15 ×; from the
      scheduled start 1.59 ×), gate 1.5 ×. Most customers hold one or two orders, and the
      query layer's fixed cost (plan, seek, batch build) replaces a bitmap probe and a
      one-row `multi_get`. Recorded, not moved (P2 decision log row 18); carried to Phase 24's
      planner work and to the end-of-P2 review as P3 query-engine input.
    - **Item 13b on the gateway:** warm point by key 4.14 → 4.17 µs, so the instruction
      savings do not show at this host's warm pass. Phase 22's regression (1.13 × its
      control) is not recovered and is carried to Phase 25 with Phase 21's row
      materialization.
    - Cost: six runs, about $2.5.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (H1) | Deltas at the snapshot's catalog version miss rows of transactions with a snapshot before `T0` that commit in `(T0, F]` after the scan snapshot; `CreateIndex` does not move the shape version (`txn.rs:1536`); replay computed deltas at the latest version, so recovered trees could differ from live ones | Per-table `index_version` (latest create or drop of an ordered index); a write from an older one is `SchemaChanged` in validation; replay uses the index set at the record's timestamp; apply skips deltas of detached indexes (ADR-0029 decision 5; "Write path" 3.4 and 6; exit 3 test) |
| spec | agent review round 1 (H2) | The pin is held only for the scan; `at_base` (`compact.rs:132–150`) elides a tombstone with no deeper overlap, and the reserved last level is empty, so a tombstone at `c > S` of a scanned tuple can vanish before the install | A `Building` tree's compactions elide no tombstone (`at_base` false, `droppable` counts none); test with compactions before the install (ADR-0030 decision 3; build step 4; exit 4) |
| spec | agent review round 1 (M3) | `WriteOp::Update/Delete/Patch` (`txn.rs:24–35`) and `Prev` (`authority.rs:74`) hold no old values, so `prepare` cannot build old entries | The write set records `old_entries` when the write reads the superseded version, only for tables with ordered indexes; no re-read in `prepare` ("Write-path types", change table) |
| spec | agent review round 1 (M4) | `ORDER BY` covering part of the remaining columns orders ties by later columns, not `RowId`; the ascending stop-at-`n` was also wrong | The tie group at the cut is kept in both directions, and the executor re-sorts ("Planner" 3); query and property tests with such ties |
| spec | agent review round 1 (M5) | `indexes_of` filters by the snapshot's version, so an old snapshot lists a dropped index whose tree is gone | Availability checks the latest catalog / tree set (`NotCovered`); open reads keep their root; probes of dropped indexes skipped (ADR-0030 decision 7; "Read path"; exit 5 tests) |
| spec | agent review round 1 (M6) | Create arrived in 7b and drops in 8, but items 4–5 needed uniqueness, build and drop tests; replay deltas were in no item; an LSM index between 6b and 7a had no restart rule | Test-only `create_ordered_index_empty` in item 4; LSM indexes only through it until 7a; replay deltas in item 4; each item lands the recovery rule of the state it introduces |
| spec | agent review round 1 (M7) | The closed-loop history p99 is queueing behind facet operations | History p99 gated in the paced run (≤ 0.5 ×), the closed-loop ratio reported, rows fetched ≤ 21 the main deterministic gate (exit 8; cost model) |
| spec | agent review round 1 (L8) | The memory bound could count the block cache's fill | Measured with the block cache disabled, against the level just before the build (exit 4) |
| spec | agent review round 1 (L9) | The completion-flag check sat inside the `latest != snapshot` branch | Checked on every commit, only for writes that take a tuple of the index ("Write path" 3.5; ADR-0030 decision 4) |
| spec | agent review round 1 (L10) | Own-write uniqueness was quadratic; the crash loop did not compare ready indexes with fresh builds; NaN semantics unstated; a unique list containing the primary key not refused; index trees' authority status and corruption handling unstated; `ColumnInUse` cite | `own_tuples` hash; crash-loop equality check after every recovery; NaN equals NaN (ADR-0029 decision 3); unique lists including every primary-key column refused; trees are authority, corrupt runs `StorageCorrupted` (decision 16, "Recovery"); cite fixed to `ddl.rs:342` |
| spec | agent review round 1 (open questions 1–5) | The draft's five open questions | Decided: decisions 11–15 |
| spec | agent review round 2 (1, medium) | `overlaid_with_prev` returns the own image once a row is in the write set (`txn.rs:845–848`), so update-after-update, patch-after-patch (merge at `txn.rs:1066`) and delete-after-update would record the own image as the old entry; `own_tuples` kept a deleted own insert (`txn.rs:1163`) | `old_entries` recorded only in the committed-version branch at first touch, never overwritten; `own_tuples` follows updates and deletes, including the delete of an own insert ("Write-path types"); first-touch tests |
| spec | agent review round 2 (2, medium) | With the last level reserved, `score()` (`compact.rs:114`) keeps picking `LEVELS − 2` of a building tree: a busy loop, or unbounded growth | The picker skips that level while `Building`; `index_build_state` reports the upper bytes; `RIZZDB_LSM_TINY` test of a build across several compactions (build step 4; ADR-0030 decision 3) |
| spec | agent review round 2 (3, medium) | Item 4 needed `index_added`/`index_dropped` and the reference maps (item 5); the "empty table" check was undefined | Those move into item 4. Empty means the row sequence was never allocated, one atomic load in the drained section, no scan (ADR-0019) |
| spec | agent review round 2 (4, low) | Attachment depended on meeting the `CreateIndex` record, which can lie below the table's `replay_from` | Attachment by the catalog's `T0` against `replay_from` ("Recovery") |
| spec | agent review round 2 (5, low) | The planner text did not say fetched rows are re-sorted by `RowId` before `order_rows` | Stated ("Planner" 3; `exec.rs:43`) |
| spec | agent review round 2 (6, low) | The paced scheduled-start p99 includes a client's earlier operations; sample size unchecked | Item 0 records the service time from execution start, pre and post; the gate is its p99 ≤ 0.5 ×; scheduled-start p99 and sample count reported; ≥ 2 000 samples per run (≈ 4 300 expected), else a longer run; cost unchanged |
| 1–5 | review of items 1–5 (H1, high) | `validate_commit_rows` clears `old.row` for every non-patch mutation (`rizzdb-log/src/recovery.rs:314`) and `EngineReplay::apply` takes the old image from it (`rizzdb-txn/src/recovery.rs:382`), so replayed updates had only the new entry and deletes no delta; hidden on reference storage, stale entries on LSM | `RowLookup::keep_row`, true for tables with ordered indexes (note 7); also attachment of indexes above `replay_from` at their `T0` (commit `phase-23/review-1-5`) |
| 1–5 | review of items 1–5 (M2, medium) | No test compared applied deltas with the versions they replace, which hid H1 | `RefAuthority::apply` debug check of every delta against the chain; first-touch test with a delete of an own insert and kept tuples, replayed after a reopen (fails without the H1 fix) (commit `phase-23/review-1-5`) |
| 1–5 | review of items 1–5 (L3, low) | `Txn::index_entries` panicked on an undecodable entry | `StorageCorrupted` (commit `phase-23/review-1-5`) |
| 1–5 | review of items 1–5 (L4, low) | `create_ordered_index_empty` attached the index before `ddl_append` (`ddl.rs:510`): a failed append left it attached | A failed append calls `index_dropped` (commit `phase-23/review-1-5`) |
| 1–5 | review of items 1–5 (L5, low) | The completion-flag rule ran before the `index_version` rule (spec steps 3.4/3.5) | Reordered (commit `phase-23/review-1-5`) |
| 1–5 | review of items 1–5 (L6, low) | `index_read` checked availability, then read: a racing drop could answer `UnknownIndex` | The storage's `UnknownIndex` maps to `NotCovered` (commit `phase-23/review-1-5`) |
| 6a | review of 0812972 and 89801a3 (M1, medium) | The pending-attach path (`RecoveredTable::pending`) was untested and invisible to the M2 check (the reference `index_added` builds from every stored version) | Test `an_index_above_replay_from_attaches_at_its_creation` (later writes and none, reopen twice). A full-state table's checkpoint always raises `replay_from`, so on reference storage the index attaches at open; only an LSM table keeping its WAL takes the pending path: item 6b runs the test on LSM storage. The drop-after-checkpoint variant needs `drop_index` (item 8) (commit `phase-23/review-6a`) |
| 6a | review (L1, low) | No check that replay kept the superseded rows of a table with indexes | Debug assertion in `EngineReplay::apply` (commit `phase-23/review-6a`) |
| 6a | review (L2, low) | `check_index_deltas` compared vectors in order | Both sorted by index first (commit `phase-23/review-6a`) |
| 6a | review (L3, low) | Two trees still fixed: `LsmStatus` fields, `LsmEntry::empty`/`trees`/`tree_mut`, the creating entry's `expect`, `trees()` read before the manifest lock | Item 6b (index trees) |
| 6b, 7a | review of 364a978 and 28407f6 (1, must-fix) | A failed create's undo (`index_dropped`) was the default no-op on LSM: the orphan tree, key log and state stayed, and the next create (same id) took the orphan's `Backfilled` state and skipped the backfill | Item 8's real LSM `index_dropped` undoes it; regression test `a_failed_create_leaves_no_tree` (`TransactionTooLarge` from a 16 MiB name) (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (2) | A replayed `CreateIndex` with `T0 ≤ replay_from` whose tree the LSM entry lacks got an empty tree | Refused at open (`RecoveredTable::entry_indexes`); test `an_entry_missing_a_replayed_index_tree_is_corrupt` with a rewritten manifest (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (3) | `wait_index_ready` spun on `yield_now` | Sleeps on the storage progress generation, bumped by `IndexReady`, drops and build failures (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (4) | Every build error was retried forever; `build_failures` was never filled | Only `Io`, `SnapshotTooOld` and `WriteStalled` retry; any other error ends the build and `wait_index_ready` returns it (no test: no permanent error can be injected without a fault hook; the index stays `Building` until dropped) (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (5) | Backfill files retired twice (spill handles' retire hook plus `retire_files`; install errors plus the builder's) | The merge opens spills without the retire hook; `install_backfill` retires its runs on every error and the builder forgets them (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (6, 7) | A misplaced doc comment; magic `2..` slices | Moved; `rizzdb_lsm::version::PRIMARY_TREES` and `Version::index_trees` (commit `phase-23/review-6b-7a`) |
| 6b, 7a | review (question) | Can `DROP COLUMN` of an indexed column land between `T0` and the scan? | No: `ColumnInUse` counts every index not dropped, `Building` ones included, in the drained section; test `a_building_index_keeps_its_columns` (commit `phase-23/review-6b-7a`) |
| 8, 7b, 9 | review of fd7b7d3..f4fbdbc (H1, high) | After item 8 a plain flush after a drop leaves the tree out of the entry and raises `replay_from`; both recovery checks ("no tree in the entry": open-time and replayed `CreateIndex`) refused the valid database | The checks are deferred to the end of replay (`RecoveredTable::missing_trees`), and a replayed `DropIndex` clears them; test `a_flush_after_a_drop_reopens` (created below and above the checkpoint, LSM and column-primary; fails without the fix) (commit `phase-23/review-8-7b-9`) |
| 8, 7b, 9 | review (H2, high) | An equality prefix alone used `KeyRange::index` with unbounded sides, which starts above a nullable next column's NULLs: `customer = 1` missed `(1, NULL)` | The prefix alone is the plain prefix range; ranges keep `KeyRange::index` (a range conjunct excludes NULL, as SQL). The random planner test has nullable non-leading columns with 30 % NULLs (fails without the fix) (commit `phase-23/review-8-7b-9`) |
| 8, 7b, 9 | review (M1, medium) | A drop racing `install_backfill` re-attached the tree (`index_states.insert`) | Under the manifest mutex an unattached index installs nothing (`UnknownIndex`, runs retired by their handles); the state is set with `get_mut`. A drop after that check leaves the tree in the entry until the next edit; versions keep only attached trees. Unit test `a_backfill_install_after_the_drop_installs_nothing` (commit `phase-23/review-8-7b-9`) |
| 8, 7b, 9 | review (L1, low) | An undone empty create could have `(id, Backfilled)` persisted by a concurrent flush, and the next create (same id) would inherit it | The empty create marks the index backfilled and complete only after its `CreateIndex` append succeeded, so no undone create was ever `Backfilled`; ids stay dense (the catalog's rule). No test: the window needs a flush inside the drained section (commit `phase-23/review-8-7b-9`) |
| 8, 7b, 9 | review (L2, low) | `set_index_complete` could re-add a dropped index's flag | The LSM sets it only for an attached index; the builder re-checks the drop inside the flag's section hold; tested in the M1 unit test (commit `phase-23/review-8-7b-9`) |
| 6b, 7a | review (4), follow-up | A fault hook for a permanent build error | Not added: no cheap hook point (the errors come from storage reads and installs); remains documented |
| 10, 11 | review (M-1) | `index_added` before the `CreateIndex` append: a flush in the section could list a tree of an undone create, and the next open refused it (`ddl.rs:553`; `recovery.rs:239`, `:279`) | Capability check before the append, `index_added` after it; ids stay dense (meta rules), none escapes the log before its append; two tests (note 16) |
| 10, 11 | review (M-2) | The model filtered index reads with the engine's `KeyRange::index` encoding (`history.rs:2366`, `model.rs:942`) | Reads and uniqueness evaluated on values (`IndexBounds`), errors stated on values (note 14) |
| 10, 11 | review (L-a) | Commit error order and the dropped-probe rule added in the model commit without a source | Sourced in note 14: "Write path" step 3, ADR-0030 decision 7, ADR-0029 decision 4; no new rule |
| 10, 11 | review (L-b) | Float64 literals in ordered queries; not-ready reads and duplicates during validation unmodelled | NaN, −0.0, ±∞ and equality conjuncts generated; the two gaps stated with the engine tests that cover them (note 14) |
| 10, 11 | review (L-c) | An entry tree of a catalog-known id not of this table was dropped silently (`recovery.rs:228`) | Corrupt unless the catalog lists it dropped (note 16) |
| 10, 11 | review (L-d) | The planner built the NULL-including prefix range by hand | `KeyRange::index_prefix`, documented against `index(eq, Unbounded, Unbounded)` (note 16) |

## Retro

- **What worked:** writing the cost models and the deterministic gate (rows fetched) before
  any data. The gains landed where the models put them, and the one miss was the case the
  p50 gate was written to catch. Pacing the e-shop at a fixed rate made the write-path p50s
  comparable at equal load, which Phase 21 could not do (decision log row 14).
- **Reviews paid for themselves.** Five read-only review rounds over the implementation found
  three serious bugs that every test had passed (two rated high, one low but treated as
  must-fix): a database refused at open after a drop,
  a flush and a crash; an equality-prefix scan that dropped NULL rows; and a reused index id
  that skipped a backfill. Each fix came with the test that had been missing. Most findings
  came from interactions between items (a drop meeting a flush, a failed create meeting a
  concurrent flush), not from one item alone. A review after every 3–4 items, pinned to their commits, is worth
  keeping.
- **Instruction counts are not wall clock.** Item 13b's profile was right about where the
  local instructions went but did not move the gateway's warm point read. A local change
  should be gated by the host's runs, as here, and not claimed from callgrind.
- **For next phases:** the query layer's fixed cost now shows in the e-shop's light queries.
  Phase 24's facet queries go through the same planner, so its spec should give the fixed
  per-query cost its own measure (a one-row query through the planner, against the direct
  call).
