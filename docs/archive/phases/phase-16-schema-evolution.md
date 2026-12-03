# Phase 16 — Schema evolution

- **Status:** Implemented (2026-11-14; approved by agent judgment after agent reviews 1, 2 and
  3; the user delegated the rest of P1 on 2026-11-13, decisions in
  [p1-decision-log.md](../p1-decision-log.md); results in
  [phase-16-results](../experiments/phase-16-results.md))
- **Plan section:** [`docs/p1-plan.md#phase-16--schema-evolution`](../p1-plan.md)
- **ADRs:** 0020 (schema-evolution part accepted with this spec), 0012 (amended by ADR-0020), 0013,
  0015, 0022
- **Size:** L (the plan's M; the memtable generations and the recovery rule of review 1 add
  work)

## Goal and exit criteria

`ADD COLUMN` with a default, `RENAME COLUMN` and `DROP COLUMN` as catalog records (ADR-0020):
metadata-only DDL on every storage (reference, LSM, column-primary), data written before an
`ADD` reads the default, a dropped column disappears from every read at and after the drop and
its data leaves the LSM runs as compactions rewrite them (P1 adds no compaction trigger for it;
decision 8), old snapshots keep reading the schema they started with, and recovery replays DDL
like every other catalog record.

Every measured criterion carries an estimate made before implementation (13b retro); work item
5 measures each once before the campaign.

1. **Records.** `AddColumn`, `RenameColumn` and `DropColumn` round-trip through the WAL codec
   (proptest over random definitions, defaults of every type) and the system file; golden
   bytes pin the encoding; a Phase 15 binary rejects them (unknown change tag), and a Phase 15
   database opens unchanged.
2. **Semantics (model differential).** The model differential suite with DDL operations in the
   histories (add, rename, drop on the history's table, with writers whose snapshots straddle
   them) passes on reference, LSM and column tables (tiny settings), with reopens and crashes:
   every read equals the model, `SchemaChanged` exactly where the model raises it, and every
   snapshot reads its own schema (the query differential binds names and `SELECT *` per
   snapshot). Rules: a read at a snapshot whose catalog version predates an `ADD` returns rows
   without the slot; at or after it, rows written earlier hold the default; a dropped slot reads
   `Null` and is invisible to names and `SELECT *` at and after the drop, visible with its
   values before it; a renamed column binds by its new name at and after the rename.
3. **Old data under a new schema.** On every storage and every read path (`get`,
   `get_by_key`, `scan_chunk`, `scan_key_range`, `retained_values`, `column_scan`, the query
   paths `Row`, `TableColumns`, projection, index) a row stored before an `ADD` returns the
   default; a column run holds blocks of different slot counts after flushes and compactions
   across an `ADD` (rule C2 relaxed), each decoding with the defaults; every new decode rule
   is violated once by a crafted block and rejected naming it.
4. **Drop removes data.** After a `DROP COLUMN`, `checkpoint_flushing` and
   `Engine::lsm_compact_all` (a rewrite of every run, no trivial moves) at a version horizon
   past the drop, no put in the table's row-tree runs holds a non-`Null` value in the slot
   (checked by reading the runs); a snapshot older than the drop keeps reading the values
   until it is released (the horizon rule). **Measured** (`rizzdb-experiment drop-column --rows
   1000000`, the L1 table: load, `checkpoint_flushing`, `lsm_compact_all`, bytes "before";
   `DROP COLUMN payload`, `checkpoint_flushing`, `lsm_compact_all`, bytes "after"; both after the same forced rewrite, so version
   GC and level shape do not enter the ratio): row-tree bytes after / before, LSM and column. *Estimate:* an L1 row entry
   is ≈ 75 B, of which the payload is ≈ 13 B on average (50 % `Null`, ≈ 25 B JSON text); a
   dropped payload leaves a 1-byte `Null` tag: LSM ≈ 0.84×. A column entry is ≈ 22 B, of which
   the payload is ≈ 10 B; a dropped slot keeps only its validity bitmap: column ≈ 0.55×.
   Targets: LSM ≤ 0.95×, column ≤ 0.75× (the data must leave; the exact share is reported).
5. **Representations.** `DROP COLUMN` of a column a projection or an index references fails
   with `ColumnInUse` and changes nothing; a projection or index created after an `ADD` on the
   new column builds over rows stored before it (the default), persists and loads across a
   reopen (`builds` 0, Phase 14 criterion 3 at small scale); a projection or index on other
   columns keeps working across every DDL kind, and its persisted files keep loading (their
   `schema_columns` is at most the table's slot count).
6. **Crash safety.** A `SimVfs` crash at every operation of a DDL commit, of a checkpoint after
   DDL, of a compaction that removes dropped data, and of a recovery that replays DDL in the
   WAL tail (spilling into an LSM and a column table) recovers to the model; the crash loop
   `rizzdb-experiment crash --storage column --iterations 20` (without DDL steps) still passes
   20/20 for seeds 1–3. *Amended in item 4* (decision log row 26): the crash loop's model
   comparison stores fixed-shape rows, so DDL steps there would rewrite its checker; the DDL
   crash coverage is the SimVfs crash at every operation of `ADD`, commits at the new schema,
   a flush, `DROP` and a checkpoint on LSM and column tables (each recovery checked, written
   to and recovered again) and the differential's reopens.
7. **No regression.** Every existing test passes, also with `RIZZDB_LSM_TINY=1` and
   `RIZZDB_STORAGE=column`; a DDL commit's lock holds are bounded (`tests/work_bound.rs` with
   DDL between commits: every class but `Commit` within its `N`, the work bound of ADR-0019);
   the latency run
   (`latency --seconds 60 --storage column`) is unchanged within noise (no DDL in it: the read
   paths' conform step is the cost). *Estimate:* the conform step is a length check per row
   (no copy when the row has the snapshot's slot count, the common case): no measurable change.

## Scope

**In:** the three DDL kinds on tables of every storage; catalog versions per table definition;
`SchemaChanged`; reads of short rows (written before an `ADD`) with defaults; the column format's
mixed slot counts; data removal by LSM compaction; DDL in the model, the differential suites,
the crash suites and the crash loop; ADR-0020's schema-evolution part accepted.

**Out:** type changes (ADR-0020); `DROP PROJECTION` and `DROP INDEX` (P2: a column a
representation references cannot be dropped in P1; decision 3); dropping or renaming tables;
DDL inside a transaction (DDL is an engine call that commits on its own, as `create_table`);
removing dropped data from the reference authority (a test authority) and from projection
segments (a projection never holds a dropped column, by criterion 5); defaults for `CREATE
TABLE` columns (every slot of a table's first definition is present in every row); a
compaction trigger for dropped data (decision 8); `ADD COLUMN` on a table of
`columnar_tables` (the append-only test authority keeps one column vector per slot and
returns `Unsupported`); exact `live_bytes` after nulling (decision 9).

## Design

### Overview

A table has one definition per catalog version that changed it. `TableDef` gains its
**evolution**: the default of every added slot and the drop timestamp of every dropped slot.
Rows stay positional over slots (ADR-0020): a row written at catalog version `v` has exactly
the slot count of the definition at `v` (writers whose snapshot predates an `ADD` or `DROP` of
a table they write fail with `SchemaChanged`), and a dropped slot holds `Null` in rows written
after the drop. Storage keeps rows as written, so a row stored before an `ADD` is **short**.
One function, `TableDef::conform(row)`, turns a stored row into the row of a definition: it
pads missing trailing slots with their defaults, cuts slots the definition does not have yet
(a row cannot be longer than its reader's definition, see "Snapshots", but conform is total),
and replaces dropped slots with `Null`. It is applied where a row leaves the storage for a
reader that indexes slots: `Txn` reads (with the snapshot's definition), representation
builds and the authority-internal positional reads (with the definition they were handed).

The LSM authority learns each new definition through `Authority::schema_changed`, called
before the DDL's timestamp becomes visible: it publishes a new **schema snapshot** (definition,
column format, memtable segment types, dropped slots) that every flush, compaction and scan
captures once when it starts; on an `ADD` it freezes the active memtable (its `DeltaWriter`
has one column per slot) and starts a new generation over the new types. Until a checkpoint
has made the DDL durable in the system file, the table's flush installs stay in memory (13b's
uninstalled runs, named by the next checkpoint) and its compactions null nothing, so every
manifest names only runs that the definition at its `checkpoint_ts` describes (recovery opens
tables with that definition, review 1 finding 1).

### Decisions taken by agent judgment (delegated 2026-11-13)

1. **Evolution in `TableDef`, `ColumnDef` unchanged.** `ColumnDef` (99 literal sites) keeps
   `name`, `data_type`, `nullable`; `TableDef` gains `evolution: Evolution` (empty for a
   created table). Alternatives: a `default` field on `ColumnDef` (the API would accept
   defaults at `CREATE TABLE`, which mean nothing under ADR-0020), a separate per-table
   schema-version map in the store (two sources of truth for a definition).
2. **Conform at the reading boundary, storage keeps short rows.** No authority rewrites rows on
   `ADD`; compaction does not pad (it would grow every old entry by the default's bytes). The
   alternative, padding inside every authority read, would hand rows of the authority's
   (latest) definition to readers of older snapshots, which then cut them again.
3. **No `DROP PROJECTION` / `DROP INDEX` in P1.** ADR-0020 requires them before a referenced
   column can be dropped; their removal path (detach maintenance, delete files, manifest
   derived entries, recovery) is a phase of its own. P1 refuses the drop (`ColumnInUse`). The
   P1 review brief records the gap.
4. **Names.** A new or renamed name must be unique among the table's **live** slots; a dropped
   slot's name is free for reuse; name binding and `SELECT *` skip dropped slots. The
   primary-key column can be renamed, not dropped.
5. **Defaults.** A constant `Value` of the column's type; `Null` only for a nullable column; a
   NOT NULL `ADD` needs a non-`Null` default.
6. **Data removal by the horizon.** A compaction nulls slot `c` of every put it writes when the
   drop of `c` committed at or below the compaction's version horizon (every reader's snapshot
   is then at or after the drop and reads `Null` there); flushes do not (the memtable's old rows
   may still be visible to older snapshots, and compaction soon rewrites them).
7. **Per-table schema version for `SchemaChanged`.** `SchemaChanged` compares the writer's
   snapshot catalog version with the catalog version of the newest `ADD` or `DROP` of each table
   it wrote (a rename does not count, ADR-0020); creating other objects never invalidates a
   writer.
8. **No compaction trigger for dropped data.** A run's properties do not record whether its
   puts were nulled, so the picker cannot tell a run that still holds dropped values; data
   leaves as compactions rewrite runs (trivial moves do not), and `Engine::lsm_compact_all`
   rewrites every run of a table (the `drop-column` experiment and the tests). A trigger needs a
   run property (P2).
9. **`live_bytes` after nulling.** The LSM authority's `live_bytes` (persisted in its entry)
   overcounts permanently by the bytes nulling removed (the next write of the row subtracts the
   nulled stored length, `lsm.rs:2129, 2149`), bounded by the dropped column's data at nulling
   time; compaction does not see which version is a key's newest across levels, so it cannot
   correct it. Replay recomputes `prev` from the stored (possibly nulled) row
   (`recovery.rs:195`), so the figure can differ across a crash by the same bound; the retained
   log likewise. Retention reporting is the only reader.
10. **DDL makes itself durable soon.** Every DDL call requests a checkpoint (the checkpoint
    task's request, as the WAL bound does); until it is durable, the table's flushes stay
    uninstalled and memtable memory is released by the flush as usual (the uninstalled run
    holds the data), so only the manifest naming waits.

### Types and interfaces

```rust
// rizzdb-core/src/schema.rs
/// Schema changes of a table since its creation (ADR-0020).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evolution {
    /// The default of every slot added after creation (`Null` allowed for nullable slots).
    pub defaults: BTreeMap<ColumnId, Value>,
    /// The commit timestamp of every dropped slot's drop.
    pub dropped: BTreeMap<ColumnId, Timestamp>,
    /// The catalog version of the newest `ADD` or `DROP` (0: none); `SchemaChanged`'s test.
    pub shape_version: u64,
}

pub struct TableDef { /* … */ pub evolution: Evolution }

impl TableDef {
    /// Whether slot `c` is dropped.
    pub fn is_dropped(&self, c: ColumnId) -> bool;
    /// The live slots, in slot order (names, `SELECT *`).
    pub fn live_columns(&self) -> impl Iterator<Item = (ColumnId, &ColumnDef)>;
    /// The value a row without slot `c` holds there: its default, else `Null`.
    pub fn default_of(&self, c: ColumnId) -> &Value;
    /// `row` as a row of this definition: missing trailing slots padded with their defaults,
    /// slots beyond `columns.len()` cut, dropped slots `Null`. Borrows (no copy) when the row
    /// already conforms.
    pub fn conform<'r>(&self, row: &'r Row) -> Cow<'r, Row>;
    /// The definition after `change` (validates: names, defaults, pk, `ColumnInUse` is the
    /// engine's check).
    pub fn evolve(&self, change: &SchemaChange, ts: Timestamp, version: u64) -> Result<TableDef>;
}

/// One DDL change of a table.
#[derive(Clone, Debug, PartialEq)]
pub enum SchemaChange {
    AddColumn { column: ColumnDef, default: Value },
    RenameColumn { column: ColumnId, name: String },
    DropColumn { column: ColumnId },
}
```

`check_row` keeps exact arity (every written row has the slot count of its version) and adds:
a dropped slot must be `Null`, and counts as nullable (its `ColumnDef.nullable` never changes:
`columns_extend`, `store.rs:212-219`). The `.tbl` reader's check and `block_format`
(`lsm.rs:259-271`) take nullability the same way, through `evolution.dropped` (review 1
finding 9). `validate` checks name uniqueness over live slots. `ProjectionDef::validate` and
`IndexDef::validate` (`schema.rs:175-237`) reject dropped slots (`InvalidSchema`), so no
representation is created on a dropped column by `ColumnId` (review 2 finding 6).

```rust
// rizzdb-log/src/record.rs
pub enum CatalogChange {
    CreateTable(TableDef), CreateProjection(ProjectionDef), CreateIndex(IndexDef),
    /// Phase 16: change tag 3, 4, 5.
    AlterTable { table: TableId, change: SchemaChange },
}

// rizzdb-core/src/error.rs
Error::SchemaChanged { table: TableId }          // commit of a writer whose snapshot predates
                                                 // an ADD or DROP of a table it wrote
Error::ColumnInUse { table: TableId, column: ColumnId } // DROP of a referenced column
Error::InvalidSchemaChange(String)               // names, defaults, pk, unknown slot

// rizzdb-txn/src/lib.rs (Engine; each commits like create_table and returns its timestamp)
pub fn add_column(&self, t: TableId, column: ColumnDef, default: Value) -> Result<(ColumnId, Timestamp)>;
pub fn rename_column(&self, t: TableId, c: ColumnId, name: &str) -> Result<Timestamp>;
pub fn drop_column(&self, t: TableId, c: ColumnId) -> Result<Timestamp>;

// rizzdb-txn/src/authority.rs
/// Phase 16: `def` is the table's definition from the next timestamp on; called inside the
/// commit section (the DDL's `before_publish`), before that timestamp becomes visible.
/// Infallible and `O(slots)`. Default: nothing.
fn schema_changed(&self, def: &TableDef) {}
/// `retained_values` takes the caller's definition (the index's), review 2 finding 5:
fn retained_values(&self, def: &TableDef, /* … as today */);
```

`ReplayTarget` gains `alter_table(def, ts)` (called for an `AlterTable` record in the WAL
tail, after the history took it), which calls `schema_changed`.

```rust
// rizzdb-core/src/schema.rs
impl Row {
    /// Slot `c` of a row stored under `def` (or an older definition of the same table): the
    /// stored value, the slot's default if the row is short, `Null` if `def` drops it. The one
    /// accessor for positional slot reads in `rizzdb-txn` and `rizzdb-query` (clippy
    /// `disallowed-methods` on `Row::values` and `Row::get` there, review 1 finding 5).
    pub fn slot<'a>(&'a self, def: &'a TableDef, c: ColumnId) -> &'a Value;
}

// rizzdb-txn/src/lsm.rs
/// What a job captures when it starts (review 1 findings 3, 8).
struct SchemaSnapshot {
    def: TableDef,
    format: BlockFormat,        // column runs: one spec per slot, dropped slots nullable
    types: Arc<[DataType]>,     // the active generation's DeltaWriter columns
    dropped: Vec<(ColumnId, Timestamp)>,
    durable: bool,              // the definition is in a durable checkpoint's system file
                                // (decided again under the manifest mutex at install time)
}
```

### Catalog

- **Store** (`store.rs`): `Catalog.tables` holds one entry per definition version. Fixes:
  `table_def(t, v)` and `table_by_name(name, v)` return the **newest** entry of `t` at or below
  `v` (today the first: `store.rs:173-182`); a new table's id is the count of distinct table
  ids (`lib.rs:1898`); the duplicate-name check of `create_table` looks at each table's newest
  name (`lib.rs:1925`). `add_table`'s `columns_extend` assertion stays (types, nullability and
  pk of existing slots never change; a drop sets nullability in the format only).
- **History** (`history.rs`): the catalog at `ts` is the newest definition of each table at or
  before `ts` (the module doc's append-only rule is restated: objects are never removed,
  definitions are versioned). `table_at`, `meta_at` and `from_meta` follow; `push` validates an
  `AlterTable` with `validate_meta`.
- **Store plumbing:** an `AlterTable` goes through `Catalog::add_table` only (not
  `Store::add_table`, which reinserts the authority and resets `last_mutation`,
  `store.rs:226-232`); `apply_test_commit` takes the newest definition (`store.rs:299-306`);
  `CatalogHistory::from_meta` is P0-only (P0 databases have no DDL) and says so.
- **Meta** (`meta.rs`): `apply` replaces the table's definition; `validate_meta` checks the
  change against the current definition (`TableDef::evolve`) and the referencing
  representations (`ColumnInUse`); a commit record's `catalog_version` still equals the
  current version (`meta.rs:170`), and its Puts are checked with `check_row` against the current
  definition, which a `SchemaChanged`-free writer satisfies.
- **Engine open** (`lib.rs:756-782`): `AlterTable` records rebuild the store's definitions (an
  arm before `other => unreachable!`); `meta.rs` `apply` and `validate_meta` get theirs.

### Snapshots and `SchemaChanged`

A transaction reads with the definitions of its snapshot's catalog version. At commit, inside
the commit section, in `validate_and_assign` (where it reads `latest_catalog_version`,
`txn.rs:1083`), for each table in its write set, if the latest definition's
`evolution.shape_version` is above the snapshot's catalog version, the commit fails with
`SchemaChanged { table }`. `prepare` runs outside the section (`txn.rs:937-995`), so the check
cannot run there: a DDL committing between the two would let a short row reach the WAL (review
1 finding 2). DDL commits through the same section, so a writer that passed the check writes
rows of the current slot count. A deterministic interleaving test (a hook between `prepare` and
the section running an `ADD`) proves it.

**Write sizes.** A write's `Applied::prev.len` is the encoded length of the **stored** row
(before `conform`): the reference authority asserts it against its chain (`reference.rs:182-189`)
and the LSM authority subtracts it from `live_bytes` (`lsm.rs:2129, 2149`); replay computes it
from the stored row (`recovery.rs:195`) alike (review 1 finding 4). `Txn` keeps both forms of
the rows it reads for a write.

A reader's snapshot at catalog version `v` sees rows committed at or before its timestamp;
every such row was written at a catalog version at most `v`, so its slot count is at most the
definition at `v`'s: conform only pads (the cut is for internal callers holding an older
definition, e.g. a build that started before an `ADD`).

### Reading paths

Two mechanisms, so that no site is kept by hand (review 1 finding 5):

- **Whole rows** returned to users are conformed by `Txn` with the snapshot's definition
  (`get`, `get_by_pk`, `scan*`, `scan_range`, `index_lookup`, `scan_chunk`).
- **Positional slot reads** everywhere else use `Row::slot(def, c)`, and
  clippy's `disallowed-methods` rejects `Row::values` and `Row::get` in `rizzdb-txn` and
  `rizzdb-query` (crate-level `clippy.toml` files repeating the workspace list, which clippy
  does not merge), with `#[allow(clippy::disallowed_methods, reason = "whole row")]` at the
  whole-row sites and on test modules; `scripts/check-disallowed.sh` gains a fixture for it.
  The known sites converted (Explore map and review 1): `projection.rs` (`project_into` and
  the build paths, :273, :321-330, :488-500, :973-990, :1097); `index.rs` (:665, :922, the
  replay settle `settle_loaded` :998 and :1017, `merge_batch` :1795, `committed_matches`
  :1892, `fetch_from_store` :2032, `facet_counts_unguarded` :2058-2073,
  `lookup_by_scan_unguarded` and `facets_by_scan` :2099-2102, :1746, :1517); `authority.rs`
  default `column_scan` (:440, :446); `reference.rs` `column_value` (:83) and `retained_values`;
  `lsm.rs` `retained_values` (:2363); `txn.rs:604, 676, 682, 723, 748, 758, 792, 823`,
  `index.rs:1925`, `exec.rs:49`, `colscan.rs:363` (review 2). `def` is the definition the
  caller holds (a build's, a snapshot's, the index's for `retained_values`, which gains a `def`
  parameter: the reference authority's `def` never changes, `reference.rs:259`).
- The `.tbl` reader (`components.rs:612`) accepts rows with at most the slot count of the
  table's definition at the checkpoint and runs `check_row` on the conformed row.
- `table_columns_scan` (`plan.rs:224`) decodes live slots only; `exec.rs:43` types columns from
  live slots.

The column scan (`colscan.rs`) does not conform rows: a slot `c` that a block does not hold
(`c ≥ s`) yields the default of the `def` it was handed for every put of the block, and its
zone is the default's (`Zone::of` over one value); a dropped slot yields `Null`.

### Column format (rule changes)

Every check site restated (review 1 finding 7), each with a crafted test:

- **C2** becomes: `s ≤` the run's `schema_columns` `≤` the format's slot count (the format is
  the authority's current definition; types never change, so the run's slots are a prefix):
  `run.rs:1407` (open, `==` today), `run.rs:1574` (`read_raw`) and `colblock.rs:1290`
  (`CheckedBlock::check`) compare a block's `s` with `schema_columns`, not the format.
- **Zones** (`run.rs:1421`, C11 at open): each block's zone entry has its own `s` (at most
  `schema_columns`); `zone_of` (`colscan.rs:420-430`) takes offsets from the block's `s` zoned
  slots; a slot `c ≥ s` has the default's zone; `decode_column` is never called for `c ≥ s`
  (`colscan.rs:293, 376` yield the default instead).
- **Charge:** `materialized_heap` (`run.rs:964`) charges `s` values per row.
- **`schema_columns` of outputs:** a flush writes its schema snapshot's slot count
  (`lsm.rs:1167, 1486`); a compaction the maximum of its inputs' (`compact.rs:486-494`), at most
  its snapshot's.
- The writer **closes a block when a row's slot count differs** from the block's (Phase 15
  spec, "Schema changes"); a block's slot count is its rows' count; `ColumnBlockBuilder::push`
  accepts `values.len() ≤ specs.len()` and fixes `s` at the first push.
- **C8** (NOT NULL) applies to the slots a block holds, with the format's nullability: a dropped
  slot's spec is nullable, so blocks written after the drop (holding `Null`) and before it
  both check.
- **C11** zones are per held slot (`s`), unchanged.
- **New C13** (open): a run's `schema_columns` above the format's slot count is
  `StorageCorrupted` (as the other open checks, `run.rs:1407`). Valid databases never fail it,
  by "Durability of a schema change" below. Must-fail crash tests: `ADD`, commits, a flush
  install, a crash before the checkpoint, a reopen; and `ADD` with a non-empty active
  memtable, a checkpoint captured while the frozen memtable is unflushed, a crash, a reopen.
- `CheckedBlock::row` materializes the block's `s` slots (a short row; readers conform).

Entries runs (13b format) already store rows of any slot count (`get_row`); the column scan's
entries-run path (`colscan.rs:363`, `row.values()[c]`) reads slots with `Row::slot`.

### Durability of a schema change

Recovery opens a table with its definition at the manifest's `checkpoint_ts` (`recovery.rs:101,
123`) and passes catalog records at or below `checkpoint_ts` to replay only as a history check
(`rizzdb-log/src/recovery.rs:796-802`), so the definition at `checkpoint_ts` must describe every
run the manifest names and every WAL record replay feeds the table. Flush installs write
manifest edits at any time (`AddL0Runs`, `lsm.rs:1606-1626`). Rules (review 1 finding 1, review
2 findings 1, 2, 4):

- **The schema travels with the memtable.** Each frozen memtable carries the `SchemaSnapshot`
  current when it was frozen (its rows are all at or below that definition), and its flush job
  uses that snapshot, not the one current when the job is created (flush jobs are created
  lazily, `lsm.rs:1477-1491`). An `ADD` freezes the active memtable (below), so no memtable
  mixes slot counts.
- **Install by durability, decided at install time.** Under the manifest mutex, a flush whose
  snapshot's definition is newer than the definition in the newest durable system file takes
  13b's in-memory path (step 0, `lsm.rs:1607-1640`, today taken while a table has no entry or
  storage is off); the next checkpoint names it. A compaction nulls only drops that are durable
  (its snapshot's `dropped` filtered by the durable definition), and compactions wait while
  runs are uninstalled anyway (`lsm.rs:1295`).
- **A checkpoint never keeps the WAL for a non-durable definition.** `begin_checkpoint`'s
  choice to keep a small active memtable in the WAL (`lsm.rs:2408-2418`) is not taken for a
  table whose current definition is newer than the durable one, so the first checkpoint at or
  after the DDL raises the table's `replay_from` to its capture. The keep branch's assertion
  (`lsm.rs:2487`, "a table with an entry gains no uninstalled runs") no longer holds: between a
  keeping capture at C and `write_checkpoint`, an `ADD` and a step-0 flush can add an
  uninstalled run; it is restated as "every uninstalled run has `freeze_ts > C`" (the release
  behaviour is already right: such a run is not named, and the next capture cannot keep), and
  that interleaving joins the crash and interleaving tests (review 3 finding 2).
- **Invariant, checked at open:** no `AlterTable` record of table `t` with a shape change lies in
  `(t.replay_from, checkpoint_ts]` (`CheckpointCorrupted` otherwise): replay feeds the table
  only records after its definition at `checkpoint_ts`.
- **Durability is a timestamp** (review 3 finding 3): each LSM authority keeps
  `durable_through`, the capture timestamp of the newest installed checkpoint (`installed()`,
  `lib.rs:2972`, under the manifest mutex; at open, `checkpoint_ts`; recovery's re-persist sets
  it like any checkpoint). A schema snapshot is durable iff its definition's last change
  timestamp is at most `durable_through`; this is decided at flush install, at the keep choice
  and at compaction creation (`SchemaSnapshot::durable` is that test, not a stored flag). A
  replayed tail `AlterTable` (via `alter_table`, which also updates `RecoveredTable.def`) is
  above `checkpoint_ts`, so non-durable until the re-persist installs.
- **Checkpoint requests:** the DDL requests a checkpoint (decision 10); the storage task's
  request rule (`storage.rs:443`, today entry-less tables only) also fires for a table with a
  non-durable definition or with `l0_trigger` uninstalled runs. The task clears the request
  before its capture (`storage.rs:524`), so a request raised while the durable-making
  checkpoint is still being written adds one more checkpoint per DDL; accepted (DDL is rare).
- **Level-0 bound while non-durable** (review 3 finding 1): the existing level-0 stall stays
  on installed runs and gated by `compactable` (`storage.rs:620-630`); uninstalled runs have
  their own stall at `uninstalled >= l0_stop` (`storage.rs:772-774`), which help clears with
  a checkpoint, also without an executor. Level 0 of the version (installed plus uninstalled,
  step 0 adds to its front, `lsm.rs:1641-1648`) is thus below `2 × l0_stop`, and the column
  scan's source bound (`colscan.rs:20`) becomes `1 + max_frozen + 2 × l0_stop + 6`, documented
  there. An executorless test fills both kinds and checks that commits resume.

### Data removal

`Compaction` gains `dropped: Vec<(ColumnId, Timestamp)>`: the drops of its schema snapshot
whose timestamps are at most `durable_through` (captured with the format, so a nulled NOT NULL slot is always written under a
spec that has it nullable, review 1 finding 8). Writing a put whose version is kept, the job
sets slot `c` to `Null` for every dropped slot whose drop timestamp is at or below the plan's
horizon. The output is a normal run (its blocks
hold the same slot count). Because a dropped slot of a row written after the drop already holds
`Null`, a full compaction of every level after the horizon passed leaves no value of the slot.
The picker gains no new trigger (decision 8); `Engine::lsm_compact_all(table)` (public, as
`lsm_drain_level0`) rewrites every run once, level by level at the current horizon, with no
trivial moves: a level's runs merge into the next level, the last non-empty level's runs are
rewritten in place (a merge with no overlaps); it takes the tree's compaction slot as
`lsm_drain_level0` does, so the storage task's compactions wait. Callers make the drop durable
and the memtables flushed first (`checkpoint_flushing`: a plain checkpoint may keep pre-drop
rows in the WAL, review 2 finding 9).

### Data formats

WAL catalog change tags (`codec.rs:431-536`), `KIND_VERSION` unchanged:

| Tag | Change | Payload |
| --- | --- | --- |
| 3 | `AddColumn` | `table: u32` \| column (`name`, type tag, nullable, as `put_table_def`'s columns) \| default (`put_value`) |
| 4 | `RenameColumn` | `table: u32` \| `column: u16` \| `name` |
| 5 | `DropColumn` | `table: u32` \| `column: u16` |

The system file stores catalog payloads, so it needs no change. `CreateTable` keeps its
encoding (a created table has an empty evolution). Run, segment and index files: unchanged
(runs and representation files record `schema_columns` already).

### Concurrency

DDL commits through the commit section like `create_table` (its timestamp, catalog version and
WAL record). Before taking the section, a DDL call runs the stall and help check a commit runs
(`Txn::prepare`), so it never waits inside the section. After the durable commit, in the
`before_publish` closure of `apply_ddl_and_publish` (inside the section, `lib.rs:1976-1994`,
`store.rs:349-361`, not under the store write lock), it calls the table's `schema_changed`,
which is infallible (review 2 finding 3): a commit at the next timestamp must already append to
the new generation.

- the LSM authority builds the new `SchemaSnapshot` (`O(slots)`) and publishes it behind the
  install mutex (lock class `Lsm`, as root publication); on an `ADD` it freezes the active
  memtable if it holds entries and opens a new generation whose `DeltaWriter` has the new
  types (`rizzdb-column/src/log.rs:478-490` asserts the column count; `fresh_writer`,
  `lsm.rs:1170-1180`, takes the snapshot's types). An empty active memtable is replaced, not
  frozen, so DDL in a row adds no frozen memtables; the freeze may exceed `max_frozen` by one,
  as `begin_checkpoint`'s freeze does (the pre-section stall check bounds it);
- readers of memtables (point reads, `scan_chunk`, the column scan's memtable cursors,
  `copy_entry`) take each generation's rows with its own column count (short rows of older
  generations; conform or `slot` as above); replay applies records to the generation of its
  position, `alter_table` switching like `schema_changed`;
- a flush uses its frozen memtable's snapshot ("Durability of a schema change"); a compaction or
  scan captures the current snapshot once when it is created;
- the DDL then requests a checkpoint (decision 10).

`work_bound` counts the freeze and the snapshot build within `N` (both `O(slots)`).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| Codec round trip of the three changes (random definitions, defaults of every type), golden bytes, a Phase 15 decoder rejecting tags 3–5; system file round trip | proptest + unit | 1 |
| `TableDef::evolve` and `conform` (names, defaults, pk, dropped `Null`, pad, cut, no copy) | proptest + unit | 2, 3 |
| Store and history: newest definition at a version, ids and names after renames, `meta_at` after DDL | unit | 2 |
| Model differential with DDL ops (reference, LSM, column; tiny; reopens, crashes); query differential with DDL (names and `SELECT *` per snapshot) | proptest | 2 |
| `SchemaChanged`: writers straddling `ADD`, `DROP` (fail), `RENAME` and other DDL (commit); a DDL between `prepare` and the commit section (hook; must-fail: the check in `prepare`) | unit | 2 |
| Memtable generations: commits right after an `ADD` (must-fail: one `DeltaWriter`), reads across generations, DDL in a row adds no frozen memtables, replay across an `ADD` | unit | 3 |
| `prev.len` of a write after an `ADD` equals the stored row's (reference assertion, LSM `live_bytes`) | unit | 3 |
| `check-disallowed.sh` rejects `.values()[` in `rizzdb-txn/src` and `rizzdb-query/src` | script | 3 |
| Index and projection suites with an index and a projection on an added column, including the replay settle over old rows | integration | 3, 5 |
| Every read path returns defaults for pre-`ADD` rows, per storage | unit | 3 |
| Column runs with mixed slot counts across flush and compaction; crafted C2/C8/C13 violations; zones of a missing slot (filter on the default) | unit + proptest | 3 |
| Drop: data gone from runs after a horizon-passing compaction; an old snapshot reads the values until released (must-fail: nulling below the horizon) | unit | 4 |
| `drop-column` experiment | measurement | 4 |
| `ColumnInUse`; projection and index on an added column: build over old rows, persist, reopen loaded; `CREATE PROJECTION` / `CREATE INDEX` on a dropped slot rejected | integration | 5 |
| Crash at every operation: DDL commit, checkpoint after DDL, compaction removing data, recovery replaying DDL (LSM and column, with spill); `ADD`, commits, flush install, crash before the checkpoint, reopen (must-fail: the install named before the DDL is durable) | crash | 6 |
| Crash loop with DDL steps `--storage column` 20/20 × seeds 1–3 | crash | 6 |
| `work_bound` with DDL; latency run; full DoD with tiny and column settings; Phase 15 database opens | regression | 7 |

## Open questions

None. Decided by agent judgment (delegated 2026-11-13): decisions 1–10.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-16/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Catalog: `Evolution`, `SchemaChange`, `evolve`, `conform`, `check_row`/`validate` changes, `CatalogChange::AlterTable` and codec tags 3–5, meta and history per version, store fixes, `Engine::{add,rename,drop}_column`, `SchemaChanged`, `ColumnInUse`, replay and open | Exit 1; unit tests of 2 (store, history, `SchemaChanged`) | — | Reviewed | commit "Phase 16 item 1"; review: commit "item 1 review fixes" |
| 2a | Reading paths: `Txn` conform with stored `prev.len`, `Row::slot` at every positional site and the `check-disallowed.sh` rule, the `.tbl` reader, query binding (live slots, `SELECT *`, `table_columns_scan`), `ColumnInUse`, the reference authority; `columnar_tables` refuses `ADD` | Exit 3 (reference, row interface), 5 | 1 | Reviewed | commit "Phase 16 item 2a"; review: commit "item 2a review fixes" |
| 2b | LSM: `SchemaSnapshot`, `schema_changed` and `alter_table`, memtable generations, the durability rule (uninstalled installs, no nulling, the checkpoint request), column-format rule changes (C2, zones, charge, C8, C13, writer block closing, missing-slot defaults in `colscan`) | Exit 3 (LSM, column), 6 (the must-fail crash test) | 2a | Reviewed | commit "Phase 16 items 2b and 3"; review fixes |
| 3 | Data removal: `Compaction::dropped`, the horizon rule, `Engine::lsm_compact_all` | Exit 4 (functional) | 2b | Reviewed | commit "Phase 16 items 2b and 3"; review fixes |
| 4 | Model and suites: DDL ops in the model and history generator (rename any column, drop `payload` or a column added earlier: the history's projection and index use id, category, value), the differential suites (txn, query, index), crash at every operation, the crash loop's DDL steps, `work_bound` with DDL, mixed storages | Exit 2, 6 (SimVfs), 7 | 2b, 3 | Reviewed | commits "Phase 16 item 4 (part 1)", "Phase 16 item 4"; review fixes |
| 5 | `drop-column` experiment; first measurement with the estimate comparison; campaign (crash loop × seeds 1–3); final measurements ×3; results file; ADR-0020 accepted (its "segments and runs record their schema version" amended: runs and representation files record the slot count `schema_columns`, the drop state lives in the catalog); retro, P1 plan, README | Exit 4, 6, 7 measured; phase closed | 4 | Implemented | `bbc8d21`; review fixes; commit "Phase 16 item 5" |

## Implementation notes

**Item 1** (catalog). `Evolution`, `SchemaChange`, `TableDef::{evolve, conform, is_dropped,
accepts_null, live_columns, live_column_named, default_of}`, `Row::slot` in `rizzdb-core`;
`CatalogChange::AlterTable` with change tags 3–5 (golden test); `validate_alter` and `altered`
in `meta.rs` (shared by the meta and full states); `CatalogHistory` keeps every definition
version per table (`table_at`, `meta_at` by timestamp); the store's `table_def` takes the newest
entry, table ids come from `table_count`; `Engine::{add,rename,drop}_column` through one
`alter_table` (`schema_changed` in `before_publish`, a default no-op until item 2b);
`SchemaChanged` in `validate_and_assign`; `ReplayTarget::alter_table`; the open loop's arm.
Choices (decision log row 25): definition errors reuse `InvalidSchema` (no
`InvalidSchemaChange`); until item 2b, `add_column` on LSM and column tables and `drop_column`
on column tables return `Unsupported` (the memtable's column count and the column format's
nullability are item 2b's). `check_row` treats a dropped slot as one that must hold `Null`
(`TypeMismatch` otherwise); `ProjectionDef` and `IndexDef` validation reject dropped slots.

**Item 2a** (reading paths). `Txn::conformer` conforms committed rows to the snapshot's
definition in `get`, `get_by_pk`, `scan`, `scan_range`, `scan_chunk` and the index read paths
(`committed_matches`, lookups, facet counts, the scan-based fallbacks); a table without schema
changes at the snapshot takes a no-copy path. `prev.len` is the stored row's. Indexes and
projections capture their columns' defaults at creation (`IndexShared::default`,
`ProjectionShared::defaults`) and read stored rows with `Row::get_or` (builds, the replay
settle, commit and replay maintenance); `retained_values` takes the index column's default
instead of a definition (the index knows its default, not the table's later definitions; a
deviation from the spec's `def` parameter with the same effect). The default `column_scan` and
the LSM column scan read slots with the reader's definition (defaults, dropped slots `Null`);
`exec.rs` reads with `Row::slot`; `table_columns_scan` pushes down on live slots. Enforcement
(review 2 finding 7): `scripts/check-disallowed.sh` greps positional `.values()[` reads in the
non-test sources of `rizzdb-txn` and `rizzdb-query`, allowed only after a `// slot:` marker (the
grep variant review 2 offered; a crate-level clippy list would need an `allow` at every whole-row
use and a second `clippy.toml` the fixture cannot count).

**Item 2b** (LSM). `SchemaSnapshot` (definition, row-tree format with dropped slots nullable,
an empty segment of the definition's types, `changed_at`) replaces the authority's fixed format
and segment; `schema_changed(def, ts)` (the trait method takes the DDL's timestamp, which
`SchemaSnapshot::changed_at` needs) builds the next snapshot under the writer lock and, when the
column types change (`ADD`), freezes a non-empty active memtable with the old snapshot and
starts the next generation (an empty one is replaced). Each `Frozen` carries its snapshot, and
its flush writes with it. `durable_through` is raised by the new `Authority::checkpoint_installed(c)`
(called after `installed` for every captured table, with the checkpoint's capture timestamp);
a snapshot is durable iff `changed_at ≤ durable_through`. Flush installs of a non-durable
snapshot take step 0; `begin_checkpoint` does not keep the WAL for a non-durable current
definition; the keep branch's assertion now reads "every uninstalled run has `freeze_ts > C`".
`StorageView::schema_pending` drives the checkpoint request (non-durable definition, or
uninstalled runs at `l0_trigger`), and a table with an entry stalls at `l0_stop` uninstalled
runs (help checkpoints clear it). Recovery checks the open-time invariant (no shape change of an
LSM table in `(replay_from, checkpoint_ts]`). Column format (`rizzdb-lsm`): the builder fixes a
block's slot count at its first put and the writer closes a block when a put's count differs;
a run writer truncates the format to its `schema_columns`; `encode_zones` takes the block's
`s`; C2 is `s ≤ schema_columns`; C13 rejects `schema_columns` above the format's; a
`RunHandle` keeps the run's own prefix of the format (so `read_raw`, block checks and the
charge, now per held slot, see the run's slots). The column scan reads slots a block or a
memtable generation does not hold as the default (no decode), dropped slots as `Null` (no
decode; review of item 2a finding 6), and decides a block's zone exclusion on that constant.
Deviation: the DDL call has no pre-section stall check (decision 10's freeze may exceed
`max_frozen` by one per DDL; DDL is rare and a stalled writer still waits at its commit).

**Item 3** (data removal). `Compaction::with_nulled(slots)` writes `Null` in those slots of
every kept put (`WriteStats::values_nulled`); the authority passes the dropped slots whose drop
is at or below the plan's horizon and at or below `durable_through`. `Picker::rewrite(level)`
is an in-place GC rewrite of every run of a level (never a trivial move);
`LsmAuthority::compact_all` drains level 0 of the row tree into level 1, then rewrites levels
1… in place (outputs split at the run target), re-planning a stale install;
`Engine::lsm_compact_all` runs it (the key tree holds no row values).
`testing::lsm_run_rows` reads every stored put of the durable manifest's row-tree runs.

**Item 4** (model and suites). The model versions definitions, conforms reads, raises
`SchemaChanged` after the conflict checks (the engine's order) and binds queries at the
snapshot; the history generator's `ddl_ratio` draws `AlterItems` (add, rename, drop of
`payload` and added columns; rows built for the writer's definition by
`RowSpec::to_row_for`); `HistoryTarget::{table_def, alter_table}` default to "no DDL". Suites:
the txn differential with DDL on reference, LSM and column tables and a reopen (300 seeds
each; > 100 DDL ops and > 10 `SchemaChanged` asserted); the query differential with DDL on
every path (900 histories); `ddl_crashed_at_every_operation`; `work_bound`'s
`ddl_holds_are_bounded` (LSM and column, with a reopen); the engine target's index cross-check
reads every slot of the snapshot's definition. The crash loop keeps no DDL steps (exit 6
amended, decision log row 26).

**Item 5** (measurements and close; [results](../experiments/phase-16-results.md)). Binaries
of `a23d0da`. Criterion 4: LSM 0.832, column 0.489 (targets 0.95 / 0.75; estimates 0.84 /
0.55), no payload value left of ≈ 500 000; criterion 6: crash loop 60/60 (seeds 1–3), the DDL
crash at every operation in every definition of done; criterion 7: holds ≤ 64 µs, `commit()`
p99 187–250 µs. ADR-0020 accepted with this phase (its schema-version sentence amended: runs
and representation files record `schema_columns`, the drop state lives in the catalog).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 16-1 (high) recovery opens tables with the definition at `checkpoint_ts`, but flush installs name runs at any time (`lsm.rs:1606-1626`): C13 would reject a valid database after `ADD`, flush, crash | Durability rule: installs stay in memory and nothing is nulled until a checkpoint made the definition durable; DDL requests a checkpoint (decision 10); must-fail crash test |
| spec | agent review 1 | 16-2 (high) the `SchemaChanged` check before the section races DDL (`txn.rs:937-995, 1083`) | Checked in `validate_and_assign`; interleaving test |
| spec | agent review 1 | 16-3 (high) the memtable's `DeltaWriter` has a fixed column count (`log.rs:478-490`, `lsm.rs:985, 1170`): the first commit after `ADD` panics; the columnar test authority alike | Memtable generations under `SchemaSnapshot`; `columnar_tables` refuses `ADD` (Scope) |
| spec | agent review 1 | 16-4 (high) `prev.len` of a conformed row breaks the reference assertion and LSM `live_bytes`; `live_bytes` after nulling | Stored row's length ("Write sizes"); decision 9 |
| spec | agent review 1 | 16-5 (high) conform sites missing (index recheck, fetch, facets, settle, `merge_batch`, reference `column_value`); `retained_values` has no `def` | `Row::slot` everywhere plus a `check-disallowed.sh` rule; sites listed; `retained_values` uses the current definition |
| spec | agent review 1 | 16-6 (medium) trivial moves and no trigger leave dropped data in deep levels | Decision 8 (no trigger in P1, Goal reworded); `lsm_compact_all` rewrites without moves |
| spec | agent review 1 | 16-7 (medium) existing checks not restated (`run.rs:1407, 1421, 1574`, `colblock.rs:1290`, `run.rs:964`, `colscan.rs:293, 376, 420-430`, flush `schema_columns`) | Each restated under "Column format" with a crafted test |
| spec | agent review 1 | 16-8 (medium) flush jobs are created lazily; format and `dropped` read at different times could null a NOT NULL slot | One `SchemaSnapshot` per job |
| spec | agent review 1 | 16-9 (medium) dropped NOT NULL slots: `check_row`, `.tbl` reader and `block_format` take nullability from `ColumnDef` | Dropped slots count as nullable through `evolution.dropped` |
| spec | agent review 1 | 16-10 (low) catalog plumbing (`Store::add_table`, `unreachable!`, meta arms, `apply_test_commit`, `from_meta`, `table_columns_scan`) | Listed under "Catalog" and "Reading paths" |
| spec | agent review 1 | 16-11 (low) `compact_all` must be public; `N` unnamed; model drops; "before" bytes; item 2 too large | `Engine::lsm_compact_all`; ADR-0019's `N`; model note in item 4; "before" after the same rewrite; item 2 split into 2a/2b; size L |
| spec | agent review 2 | 16-12 (high) a checkpoint keeping the WAL (`lsm.rs:2408-2418`) leaves `replay_from` below an `ADD`; replay then feeds pre-`ADD` rows to the new generation | "Durability of a schema change": no WAL keep for a non-durable definition; open-time invariant; `lsm.rs:2487` restated; crash test |
| spec | agent review 2 | 16-13 (high) lazily created flush jobs take a later `ADD`'s snapshot, so a checkpoint names a run its definition does not cover | The snapshot travels with the frozen memtable; durability decided at install under the manifest mutex |
| spec | agent review 2 | 16-14 (high) `schema_changed` runs inside the section (`lib.rs:1976-1994`), and the DDL stall came after the WAL write | Inside `before_publish`, infallible; stall and help check before the section; freeze may exceed `max_frozen` by one |
| spec | agent review 2 | 16-15 (medium) uninstalled runs of tables with an entry get no checkpoint request and no level-0 stall (`storage.rs:443, 620-630`) | Request rule and level-0 stall extended; bound stated |
| spec | agent review 2 | 16-16 (medium) `retained_values` with the authority's definition fails for the reference authority (`reference.rs:259`) | `retained_values` takes the caller's `def` |
| spec | agent review 2 | 16-17 (medium) projections and indexes can be created on a dropped slot by `ColumnId` (`schema.rs:175-237`) | Both validations reject dropped slots; test |
| spec | agent review 2 | 16-18 (medium) `check-disallowed.sh` has no text grep; more sites (`txn.rs`, `index.rs:1925`, `exec.rs:49`, `colscan.rs:363`) | Clippy `disallowed-methods` on `Row::values` / `Row::get` in `rizzdb-txn` and `rizzdb-query`, allowed at whole-row sites; sites listed |
| spec | agent review 2 | 16-19 (low) decision 9 misstated (the overcount is permanent; replay differs) | Restated |
| spec | agent review 2 | 16-20 (low) a plain checkpoint may keep pre-drop rows; `lsm_compact_all` on the last level | `checkpoint_flushing` first; last level rewritten in place; compaction slot |
| spec | agent review 2 | 16-21 (low) decisions count, ADR wording, C13 error kind, `durable` initialization, `RecoveredTable.def` | Fixed: 1–10; ADR amendment in item 5; `StorageCorrupted`; `durable` rules; `alter_table` updates `RecoveredTable.def` |
| spec | agent review 3 | Verdict: the durability rule holds (capture and freeze in the section, ADD freeze installs at D, several DDLs, clean tickets, recovery spills with storage off, retry, lock order) | — |
| spec | agent review 3 | 16-22 (medium) an un-gated level-0 stall over uninstalled runs cannot be cleared by help without an executor (`storage.rs:625, 772-774, 800-803`) | Installed stall unchanged; uninstalled runs stall at `l0_stop`, which help clears; source bound restated; executorless test |
| spec | agent review 3 | 16-23 (low) the assertion at `lsm.rs:2487` is the keep branch's, and an interleaving breaks it | Restated: every uninstalled run has `freeze_ts > C`; interleaving test |
| spec | agent review 3 | 16-24 (low) durability as a flag misses a definition made durable before a later DDL; `dropped` described twice | `durable_through` timestamp; one rule (filter by `durable_through`) |
| spec | agent review 3 | 16-25 (low) the extended request rule adds a checkpoint per DDL | Accepted and stated |
| 1 | agent code review | 1 (high) the `.tbl` reader checked stored rows against the current definition: pre-`ADD` (short) and pre-`DROP` rows failed a reopen (`components.rs:612`) | Fixed (commit "item 1 review fixes"): arity at most the slots, `check_row` of the conformed row; test |
| 1 | agent code review | 2 (high) `Query::bind` bound dropped slots and a reused name to the dropped slot (`query.rs:343`) | Fixed: live slots only, `SELECT *` over live slots; test |
| 1 | agent code review | 3 (high) positional reads of short rows panic after a reference `ADD` (`exec.rs:49`, `reference.rs:83`, `index.rs:1517`, `projection.rs:329`) | Item 2a's scope ("Reading paths"); until then a reference `ADD` is reachable only through the engine API, which no suite drives before item 4 |
| 1 | agent code review | 4 (medium) replay of commits in `(replay_from, checkpoint_ts]` across an `AlterTable` never signals the authority | Not changed: for LSM tables the open-time invariant of "Durability of a schema change" (item 2b) excludes it; a reference authority stores rows of any slot count and replay validates each record at its own version |
| 1 | agent code review | 5 (medium) delete-only writers failed with `SchemaChanged` | Fixed: only puts count; test |
| 1 | agent code review | 6 (low) `FullStateTarget::alter_table` ignored an unknown table | Fixed: `CheckpointCorrupted`, as the engine target |
| 1 | agent code review | 7 (low) the P0 checkpoint encoding drops `evolution` | Fixed: asserted empty (the P0 format has no ALTER; P1 writes P0 checkpoints only in tests) |
| 1 | agent code review | 8 (low) the engine repeats `validate_alter`'s checks | Not changed: the engine returns typed errors (`ColumnInUse`); the durable layer re-validates every record, as for every DDL |
| 1 | agent code review | 9 (low) a change is evolved three times per record | Not changed: DDL is rare; the copies are of one definition |
| 1 | agent code review | 10 (low) `changes_shape` and `accepts_null` unused | Fixed: `evolve` and `check_row` use them |
| 2a | agent code review | 1 (high) the slot-read check stopped at a file's first `#[cfg(test)]` item (a `use`, an `impl`), skipping most production code | Fixed (commit "item 2a review fixes"): only an inline test module ends the check; one marker moved onto its line |
| 2a | agent code review | 2 (medium) the derived-file checks of `testing.rs` and `write_fixture_derived_file` projected stored rows positionally | Fixed: `Row::slot` with the table's definition |
| 2a | agent code review | 3 (medium) `scan_chunk` cloned every row before conforming | Fixed: `Conformer::in_place` replaces only short or dropped rows |
| 2a | agent code review | 4 (medium) `get` took the store lock twice per row | Fixed: the conformer comes from the same `resolve` |
| 2a | agent code review | 5 (low) index rechecks conform whole rows | Not changed: allocation only for rows stored before an `ADD`; one mechanism in `Txn` |
| 2a | agent code review | 6 (low) dropped slots are decoded before being nulled; the override loop ran per candidate | Partly: the loop runs only when a slot is dropped (`any_dropped`); not decoding dropped slots is left to item 2b's column-format work |
| 2a | agent code review | 7 (medium) no test of the LSM read paths | Fixed: `DROP` on an LSM table (runs and memtable, appended filter column) |
| 2a | agent code review | 8 (low) `slot_id` and a `types` list in `ChunkedColumnScan` | Fixed: it keeps the `ColumnId`s and reads types from its definition |
| 2a | agent code review | 9 (low) several mechanisms for what a slot reads | Not changed: representations reference live slots only, so `get_or` with their creation default is exact; `Row::slot` where a definition is at hand |
| 2b, 3 | agent code review | 1 (high) `compact_all` could overwrite a storage task's job taken between two locks (`lsm.rs:1896`) | Fixed (commit "items 2b and 3 review fixes"): it runs a job in progress to its install and plans again; it never sets a job while one exists |
| 2b, 3 | agent code review | 2 (high) a stale rewrite install (`Ok(false)`) was ignored, leaving a level with dropped data | Fixed: the level is planned again (at most 16 times, then `Unsupported`) |
| 2b, 3 | agent code review | 3 (high) `durable_through` started at 0 at open, so no compaction nulled a drop made durable before the reopen | Fixed: it starts at the opening definition's newest drop (that definition is the catalog's at `checkpoint_ts`); test |
| 2b, 3 | agent code review | 4 (medium) the zone entry's slot count was not compared with the block's on the raw-read path (C11) | Fixed: `RunHandle` keeps each block's zone slot count; `read_raw` checks it |
| 2b, 3 | agent code review | 5 (low) freezes forced by a non-durable definition counted as WAL-bound freezes | Fixed: counted only for a durable definition |
| 2b, 3 | agent code review | 6 (medium) a whole-level GC rewrite produced one unbounded run | Fixed: a GC rewrite of several inputs splits at the run target; level 0 is drained into level 1 first (a merge), levels 1… rewritten in place |
| 2b, 3 | agent code review | 7 (low) `lsm_compact_all` also rewrote the key tree | Fixed: the row tree only |
| 2b, 3 | agent code review | 8 (low) `storage_view` locked the schema mutex on every commit's stall check | Fixed: `schema_changed_at` atomic |
| 2b, 3 | agent code review | 9 (low) a convoluted checkpoint-request condition | Fixed: `uninstalled >= l0_trigger || schema_pending` |
| 2b, 3 | agent code review | 10 (low) two inserted functions took their neighbours' docs | Fixed |
| 4 | agent code review | 1 (high) `compact_all` counted any installed compaction as the level's rewrite | Fixed (commit "item 4 review fixes"): a level is done only when the planned runs left it; the plan selects the runs still pending |
| 4 | agent code review | 2 (medium) C11's zone slot check only on `read_raw`'s uncached path | Fixed: also in `read_block` (every cached block passes it) |
| 4 | agent code review | 3 (medium) a corrupt tree made `compact_all` spin and report `Unsupported`, leaving its job | Fixed: the corruption is returned, the planned job retired |
| 4 | agent code review | 4 (low) `schema_changed_at` stored after the schema | Fixed: stored first |
| 4 | agent code review | 5 (low) `EngineTarget::table_def` swallowed errors | Fixed: `expect` |
| 4 | agent code review | 6 (low) the keep predicate repeated for the WAL-bound counter | Fixed: `eligible` once |
| 4 | agent code review | 7 (low) the drain's merge and the level-1 rewrite rewrote level 1 twice | Fixed: only runs from before the drain are rewritten (a trivially moved run keeps its id) |
| 4 | agent code review | 8 (low) `versions_at` resolved the definition twice | Fixed |
| 4 | agent code review | 9 (low) the model's `table_def` allocated per call | Fixed: a reverse search |
| 4 | agent code review | 10 (low) the bind-error assertion counted every query error | Fixed: `bind_errors` counts `UnknownColumnName` |
| 5 | agent code review | 1 (medium) the "no payload left" check had no baseline and passed for short rows | Fixed (commit "item 5 review fixes"): the puts holding a payload before the drop are counted (> 0 asserted) |
| 5 | agent code review | 2 (medium) the spec's targets were not asserted | Fixed: the small-scale test asserts LSM ≤ 0.95, column ≤ 0.75 |
| 5 | agent code review | 3 (medium) the runs were read while storage tasks ran | Fixed: read with the engine dropped (reopened for the drop) |
| 5 | agent code review | 4 (low) the dropped column by position | Fixed: looked up by name |
| 5 | agent code review | 5 (low) setup copied from `column_scan_side` | Not changed: the sequences differ after the load; a shared helper would hide that |
| 5 | agent code review | 6 (medium) the two byte counts followed different steps | Fixed: one `rewrite_settled` before and after |
| 5 | agent code review | 7 (low) an unused `Default` | Fixed: removed |

## Retro

- **What went well.** Three spec review rounds found the hard part before any code: the
  recovery rule (a manifest may name runs newer than its system file) and the fixed memtable
  column count would both have been crash-loop failures. The durability rule reuses 13b's
  in-memory install path instead of a new format. The data-removal measurement matched its
  estimate within 1–6 %.
- **What cost more than planned.** The positional slot reads (about 60 sites) needed a
  choke point (`Txn::conformer`, `Row::slot`/`get_or`) and an enforcement check; the first
  version of that check silently skipped most production code (review of item 2a). The size
  estimate (M) was low: the phase was L.
- **What is left for P2.** `DROP PROJECTION` / `DROP INDEX` (so a referenced column can be
  dropped), a compaction trigger for dropped data (a run property), exact `live_bytes` after
  nulling, a pre-section stall check for DDL, DDL steps in the crash loop.
