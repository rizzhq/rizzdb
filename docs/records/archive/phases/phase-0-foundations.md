# Phase 0 — Foundations and the reference model

- **Status:** Implemented (2026-11-01; approved 2026-10-31)
- **Plan section:** [`docs/prototype-plan.md` → Phase 0](../prototype-plan.md#phase-0--foundations-and-the-reference-model-1-week)
- **ADRs accepted with this spec:** 0004 (identifiers), 0005 (SI and PK rules), 0010 (data
  types).
- **Rules relied on from ADRs accepted in later phases** (quoted here; if those ADRs change,
  this spec is revisited):
  - ADR-0003: `commit_ts` is assigned at commit as `last_commit_ts + 1`; timestamps are dense;
    DDL consumes a `commit_ts`.
  - ADR-0006: a transaction's `read_ts` is the `visible_ts` at `begin`.
  - ADR-0004: a `RowId` sequence is allocated at insert time, before the commit section, and is
    consumed even if the transaction aborts. (ADR-0003's commit step 1 prepares buffers and
    the encoded record; it does not allocate `RowId`s.)
  - ADR-0011: randomized tests take their seed from `RIZZDB_SEED`; engine code must not use
    `std::fs` or spawn threads (enforced by clippy).
  - ADR-0012: DDL is auto-commit; P0 has no `alter_table` or `drop_table`; a transaction binds
    tables against its snapshot's catalog.

## Goal and exit criteria

Phase 0 builds the ground every later phase stands on: the workspace and CI, the shared core
types, and the **reference model**, a deliberately naive, single-threaded MVCC oracle that
later phases compare the engine against.

Exit criteria:

1. CI on `main` runs fmt, clippy (`-D warnings`), the disallowed-methods fixture check, tests
   and docs, and is green.
2. `rizzdb-core` provides the identifier, snapshot, schema, value and row types defined below,
   with `Value` semantics covered by property tests.
3. The reference model implements the semantics section exactly.
4. The **anomaly catalogue** (see Test plan) passes: every listed case has a test asserting the
   expected outcome, including write skew being *allowed*.
5. At least 10 000 seeded random histories pass the **independent** checks in the test plan,
   and the run reaches the outcome-coverage minimums. A failing history prints its own seed
   and is reproducible with `RIZZDB_SEED`.
6. `AGENTS.md` lists the setup, build and test commands.

## Scope

**In scope:** workspace skeleton, toolchain, lints, CI; `rizzdb-core` types; reference model
crate; history generator and executor; anomaly catalogue; value property tests.

**Out of scope:**
- Anything with I/O (Vfs, WAL: Phase 1).
- The engine's transactions and concurrency, `TxnId` usage and mirroring engine-assigned
  `RowId`s into the model (`insert_as`): Phase 2.
- GC and snapshot pins. The model keeps all versions forever.
- Batches and `ColumnVec`. ADR-0009 is accepted with the first spec that needs them.
- Aggregates and their overflow rules (Phase 6; the ADR-0010 aggregate section is accepted
  now and implemented then). ORDER BY null placement (Phase 6).

## References studied

- `refs/toydb/src/storage/mvcc.rs`: compact MVCC with SI over a KV store. toydb assigns the
  version at *begin* and tracks an active set. RizzDB assigns `commit_ts` at commit (ADR-0003),
  so the model needs no active set. Its comments are a good checklist of visibility cases.
- `refs/toydb/src/storage/testscripts/mvcc/anomaly_*`: dirty read/write, fuzzy read, lost
  update, phantom, read skew, write skew. Starting point for the anomaly catalogue.
- `refs/postgres/src/test/isolation/specs/`: insert-conflict and write-skew scenarios
  (`classroom-scheduling.spec`) informed the PK cases.

## Design

### Workspace

```text
rizzdb/
├── Cargo.toml              # [workspace], members, [workspace.lints], [workspace.dependencies]
├── rust-toolchain.toml     # channel = "1.99.1", components = ["rustfmt", "clippy"]
├── clippy.toml             # disallowed-methods (ADR-0011)
├── .github/workflows/ci.yml
├── scripts/check-disallowed.sh
├── crates/
│   └── rizzdb-core/
└── tests/
    ├── model/              # crate `rizzdb-model`
    └── fixtures/disallowed/  # tiny crate outside the workspace that must fail clippy
```

Only the crates Phase 0 needs are created. The other crates from the plan are added by the
phase that first needs them.

- Edition 2024, `workspace.resolver = "3"`. `publish = false` on every crate (no license
  chosen yet).
- Workspace lints: `unsafe_code = "forbid"`, `missing_docs = "warn"`, `clippy::all = "deny"`,
  `clippy::dbg_macro`, `clippy::todo`, `clippy::unwrap_used` (all deny).
  `clippy.toml` sets `allow-unwrap-in-tests = true`. `rizzdb-model` is test infrastructure
  whose panics are assertion failures, so it allows `clippy::unwrap_used` at crate level.
  Engine crates never do.
- `clippy.toml` `disallowed-methods`, each with the reason "use Vfs / Executor (ADR-0011)":
  `std::fs::File::open`, `std::fs::File::create`, `std::fs::OpenOptions::open`,
  `std::fs::read`, `std::fs::read_to_string`, `std::fs::write`, `std::fs::rename`,
  `std::fs::remove_file`, `std::fs::remove_dir_all`, `std::fs::create_dir`,
  `std::fs::create_dir_all`, `std::fs::read_dir`, `std::fs::metadata`, `std::fs::copy`,
  `std::thread::spawn`, `std::thread::Builder::spawn`, `std::thread::scope`.
- `scripts/check-disallowed.sh` runs `cargo clippy -- -D warnings` on
  `tests/fixtures/disallowed/` and succeeds only if clippy **fails** and its output mentions
  `disallowed_methods`. The fixture uses `std::fs::read_to_string` and `std::thread::spawn`.
  Its manifest has an empty `[workspace]` table so it is not part of the main workspace, and
  clippy picks up the root `clippy.toml` from the parent directory. Its `target/` and
  `Cargo.lock` are gitignored. CI runs the script, so the lint setup keeps being checked.
- Dependencies (workspace-level, versions locked in `Cargo.lock`): `thiserror`, `serde_json`
  (default features; see `Json`), `rand`, `rand_chacha`, `proptest` (dev).
- Tooling: `cargo-nextest`. Installed locally with `cargo install cargo-nextest --locked`,
  in CI with `taiki-e/install-action`. `AGENTS.md` lists both.
- CI (GitHub Actions), on push to `main`: `cargo fmt --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`, `scripts/check-disallowed.sh`,
  `cargo nextest run --workspace`, `cargo test --doc --workspace` (nextest skips doctests),
  `cargo doc --workspace --no-deps` with
  `RUSTDOCFLAGS=-D warnings`. Cache with `Swatinem/rust-cache`.

### Types and interfaces (`rizzdb-core`)

All identifiers are `Copy` newtypes with `Debug`, `Eq`, `Ord` and `Hash`. Raw integers appear
only as fields inside identifier types (ADR-0004).

```rust
pub struct Timestamp(u64);          // Timestamp::ZERO = before any commit; first commit is 1
pub struct TxnId(u64);              // defined now, used from Phase 2
pub struct CatalogVersion(u64);     // CatalogVersion::ZERO = empty catalog
pub struct PartitionId(u32);        // P0 always PartitionId::ZERO
pub struct TableId(u32);            // assigned sequentially from 0
pub struct ColumnId(u16);           // index into TableDef::columns

pub struct RowId { pub partition_id: PartitionId, pub sequence: u64 }

pub struct Snapshot { pub read_ts: Timestamp, pub catalog_version: CatalogVersion }
```

Each `(TableId, PartitionId)` has its own sequence counter, starting at 0.

Schema:

```rust
pub enum DataType { Int64, Float64, Bool, Text, Json }

pub struct ColumnDef { pub name: String, pub data_type: DataType, pub nullable: bool }

pub struct TableDef {
    pub id: TableId,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub primary_key: ColumnId,      // single column
}
```

`TableDef::validate()` rejects: an empty table name; no columns; an empty column name;
duplicate column names; more than `u16::MAX` columns; `primary_key` out of range; a PK column
that is nullable or of type `Float64` or `Json`.

Values (ADR-0010):

```rust
pub enum Value {
    Null,
    Int64(i64),
    Float64(F64),
    Bool(bool),
    Text(Arc<str>),
    Json(Json),
}

pub struct F64(f64);     // only constructible through F64::new, which canonicalizes
pub struct Json(Arc<str>);
impl Json { pub fn parse(s: &str) -> Result<Json, Error>; pub fn as_str(&self) -> &str }
```

- `F64::new` maps `-0.0` to `+0.0` and every NaN to the canonical NaN with bits
  `0x7ff8_0000_0000_0000`. `Eq`, `Ord` and `Hash` use `f64::total_cmp` and the bits after
  canonicalization. Result: `NaN == NaN`, NaN sorts after `+inf`, `-0.0 == 0.0`.
- `Json::parse` parses with `serde_json` and stores `serde_json::to_string` of the result.
  With default features, object keys are sorted. The `preserve_order` feature must stay off;
  a test pins sorted key order so feature unification cannot silently change it. Equality is
  equality of the normalized text. Documented limits: numbers are not normalized (`1` and
  `1.0` differ), duplicate keys keep the last value, and integers outside the `i64`/`u64` range
  become `f64` and lose precision.
- **Two comparison notions:**
  - `Value: Eq + Ord + Hash` is a **total, internal** order for keys, grouping and
    deterministic iteration. `Null` sorts first. Values of different types order by a fixed
    type rank (`Null < Bool < Int64 < Float64 < Text < Json`); queries never see that order,
    because P0 has no implicit casts. `Text` and `Json` compare by bytes (C collation).
  - `Value::sql_eq(&self, &Value) -> Option<bool>` and `sql_cmp(...) -> Option<Ordering>`
    implement SQL three-valued logic: `None` if either side is `Null`. Comparing two non-NULL
    values of different types is a programming error and always panics; the query builder
    rejects mismatched types before execution (ADR-0010).

Rows:

```rust
pub struct Row(Arc<[Value]>);       // values in TableDef column order
impl TableDef {
    pub fn check_row(&self, row: &Row) -> Result<(), Error>;
    pub fn key_of<'a>(&self, row: &'a Row) -> &'a Value;
}
```

`check_row` enforces arity, types and nullability, and returns `ArityMismatch`,
`TypeMismatch` or `NullViolation`.

Errors:

```rust
#[non_exhaustive]
pub enum Error {
    WriteConflict { table: TableId, target: ConflictTarget },
    DuplicateKey { table: TableId },
    RowNotFound { table: TableId, row: RowId },
    PrimaryKeyChanged { table: TableId, row: RowId },
    UnknownTableName { name: String },
    UnknownTable { table: TableId },
    TableExists { name: String },
    TypeMismatch { column: ColumnId },
    NullViolation { column: ColumnId },
    ArityMismatch { expected: usize, actual: usize },
    InvalidJson { message: String },
    InvalidSchema { message: String },
}

pub enum ConflictTarget { Row(RowId), Key(Value) }
```

Later phases add variants (`CommitOutcomeUnknown`, `NotCovered`, …). `#[non_exhaustive]` keeps
that additive.

### Reference model (`rizzdb-model`)

The model is the oracle. It is **single-threaded and naive on purpose**: clarity beats speed,
and it must be obviously correct by reading. It keeps every version forever and has **one
source of truth**, the row version chains. Everything else, including key lookups and PK
conflicts, is derived from them.

State:

```rust
pub struct Model {
    visible_ts: Timestamp,
    catalog: Vec<CatalogEntry>,                  // append-only: (commit_ts, CatalogVersion, TableDef)
    tables: BTreeMap<TableId, TableState>,
}

struct TableState {
    next_sequence: u64,                          // partition 0
    rows: BTreeMap<RowId, Vec<Version>>,         // strictly ascending commit_ts
}

struct Version { commit_ts: Timestamp, row: Option<Row> }   // None = tombstone
```

Because a row's PK never changes (an update that changes it is rejected), every `RowId` has
one fixed key, `key(r)`.

API. A transaction is a value owned by the caller, so many transactions can be open and
interleaved:

```rust
impl Model {
    pub fn new() -> Model;
    pub fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error>;
    pub fn begin(&self) -> ModelTxn;
    pub fn commit(&mut self, txn: ModelTxn) -> Result<Option<Timestamp>, Error>; // None = read-only
    pub fn abort(&mut self, txn: ModelTxn);
    pub fn visible_ts(&self) -> Timestamp;
    pub fn scan_at(&self, table: TableId, ts: Timestamp) -> Result<Vec<(RowId, Row)>, Error>; // catalog at ts
    pub fn check_invariants(&self);              // panics on violation
}

impl ModelTxn {
    pub fn snapshot(&self) -> Snapshot;
    pub fn table(&self, m: &Model, name: &str) -> Result<TableId, Error>;
    pub fn insert(&mut self, m: &mut Model, t: TableId, row: Row) -> Result<RowId, Error>;
    pub fn update(&mut self, m: &Model, t: TableId, id: RowId, row: Row) -> Result<(), Error>;
    pub fn delete(&mut self, m: &Model, t: TableId, id: RowId) -> Result<(), Error>;
    pub fn get(&self, m: &Model, t: TableId, id: RowId) -> Result<Option<Row>, Error>;
    pub fn get_by_pk(&self, m: &Model, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>, Error>;
    pub fn scan(&self, m: &Model, t: TableId) -> Result<Vec<(RowId, Row)>, Error>;
}
```

`TableDefInput` is a `TableDef` without `id`. `insert` takes `&mut Model` only to advance the
table's sequence counter.

#### Semantics (normative; the engine must match them in Phase 2)

**Snapshot and tables**

- `begin` takes `Snapshot { read_ts: visible_ts, catalog_version: <version at visible_ts> }`.
- Every operation that takes a `TableId` first checks that the table exists in the snapshot's
  catalog, otherwise it returns `UnknownTable`. `table(name)` returns `UnknownTableName` for a
  name not in the snapshot's catalog.

**Write set**

The write set is a map `(TableId, RowId) → WriteOp`, `WriteOp = Insert(Row) | Update(Row) |
Delete`, always holding the **net effect** of the transaction's successful writes:

| Existing entry | New write | Result |
| --- | --- | --- |
| none | insert | `Insert(row)` |
| none | update | `Update(row)` |
| none | delete | `Delete` |
| `Insert(_)` | update | `Insert(new row)` |
| `Insert(_)` | delete | entry removed (the sequence stays consumed) |
| `Update(_)` | update | `Update(new row)` |
| `Update(_)` | delete | `Delete` |
| `Delete` | update or delete | not reachable: the row is not visible, so `RowNotFound` |

**Reads**

- `scan()` is the normative read. Start from the committed state at `read_ts` (for each row,
  the newest version with `commit_ts <= read_ts`, skipped if none or a tombstone), then apply
  the write set: `Insert`/`Update` set the row, `Delete` removes it. The result is ordered by
  `RowId`.
- `get(id)` = the row with that `RowId` in `scan()`, if any.
- `get_by_pk(k)` = the row in `scan()` whose key equals `k`, if any. There is at most one.
- Reads never change the transaction.

**Writes**

A failed write has **no effect**: the write set is unchanged and the transaction stays usable.
Writes never return `WriteConflict`; conflicts are detected only at commit.

- `insert(row)`: `check_row`. If `get_by_pk(key_of(row))` finds a row → `DuplicateKey`.
  Otherwise allocate `RowId { partition_id: 0, sequence: next_sequence }`, increment
  `next_sequence` (even if the transaction later aborts), and record `Insert(row)`.
- `update(id, row)`: if `get(id)` is `None` → `RowNotFound`. `check_row`. If `key_of(row)`
  differs from the current row's key → `PrimaryKeyChanged`: storage-level `update` never
  changes a key. A caller that wants to change a key performs delete plus insert, which gives
  a new `RowId` (ADR-0005). Otherwise record per the table.
- `delete(id)`: if `get(id)` is `None` → `RowNotFound`. Otherwise record per the table.
- Delete followed by insert of the same key creates a **new** `RowId`.

**Commit**

1. If the write set is empty, the transaction is read-only: return `Ok(None)`; no timestamp
   is consumed. This includes a transaction whose only writes cancelled out.
2. **Row conflicts:** for each entry whose op is `Update` or `Delete`, in ascending
   `(TableId, RowId)` order: if the row has a version with `commit_ts > read_ts`, return
   `WriteConflict { target: Row(id) }` for the first such entry.
3. **Key conflicts:** for each entry whose op is `Insert`, in ascending `(TableId, key)` order:
   if any row in that table with `key(r) == key` has a version with `commit_ts > read_ts`,
   return `WriteConflict { target: Key(key) }` for the first such key.
4. Otherwise `commit_ts = visible_ts + 1`. For each entry, append one version to the row:
   `Insert`/`Update` → `Some(row)`, `Delete` → `None`. Set `visible_ts = commit_ts` and return
   `Ok(Some(commit_ts))`.

Step 2 runs before step 3, so a transaction with both kinds of conflict reports the row
conflict. A failed commit leaves the committed state unchanged (sequences already consumed
stay consumed). `abort` discards the write set.

**DDL**

`create_table` is auto-commit: it validates, rejects an existing name with `TableExists`,
assigns the next `TableId`, consumes `commit_ts = visible_ts + 1`, increments the catalog
version and appends to the catalog history. It never conflicts with open transactions;
they keep their snapshot's catalog.

**Invariants** (`check_invariants`, called after every commit in tests):

- every version chain has strictly ascending `commit_ts <= visible_ts`, and no version of a
  table predates the table's creation,
- every row's live versions have the same key,
- at every committed timestamp, each key is held by at most one live row.

### History generator and executor

```rust
pub struct HistoryConfig {
    pub transactions: usize,      // default 50
    pub max_open: usize,          // concurrently open transactions, default 4
    pub ops_per_txn: Range<usize>, // default 1..6
    pub key_space: i64,           // small for contention, default 16
    pub abort_ratio: f64,         // default 0.1
    pub read_only_ratio: f64,     // default 0.2
}

pub struct RowSpec { pub category: Arc<str>, pub value: Option<f64>, pub payload: Option<String> }

pub enum Op {
    Begin { txn: u32 },
    Insert { txn: u32, key: i64, row: RowSpec },
    Update { txn: u32, key: i64, row: RowSpec },
    Delete { txn: u32, key: i64 },
    GetByPk { txn: u32, key: i64 },
    Scan { txn: u32 },
    Commit { txn: u32 },
    Abort { txn: u32 },
}

pub enum OpResult {
    Begun { snapshot: Snapshot },
    Inserted(RowId),
    Done,                                   // successful update or delete
    KeyNotVisible,                          // update/delete of a key that get_by_pk cannot see
    Failed(Error),                          // DuplicateKey, PrimaryKeyChanged, ...
    Row(Option<(RowId, Row)>),
    Rows(Vec<(RowId, Row)>),
    Committed(Option<Timestamp>),
    CommitFailed(Error),
    Aborted,
}

pub fn generate(seed: u64, cfg: &HistoryConfig) -> Vec<Op>;
pub fn execute(model: &mut Model, ops: &[Op]) -> Vec<OpResult>;
```

- Every history starts with `create_table` of `items(id Int64 PK, category Text NOT NULL,
  value Float64 NULL, payload Json NULL)`. The executor maps `key` to `id` and `RowSpec` to a
  row. `Update`/`Delete` resolve the `RowId` with `get_by_pk` and yield `KeyNotVisible` when
  the key is not visible.
- `RowSpec` distributions: `category` from a fixed set of 6 values including non-ASCII text;
  `value` NULL 10 %, then special values (`NaN`, `-0.0`, `+0.0`, `±inf`) 10 %, otherwise a
  random finite `f64`; `payload` NULL 30 %, otherwise a small random JSON object (up to 3
  keys, random key order and whitespace).
- **Op mix.** Each transaction is chosen up front as read-only (`read_only_ratio`) or
  writing. A writing transaction draws its ops with weights Insert 30, Update 25, Delete 15,
  GetByPk 20, Scan 10; a read-only one with GetByPk 70, Scan 30. Keys are uniform over
  `0..key_space`. It ends with `Abort` with probability `abort_ratio`, otherwise `Commit`.
- **Interleaving.** At each step, if fewer than `max_open` transactions are open and not all
  `transactions` have begun, the generator emits `Begin` with probability 0.3 (always if none
  is open). Otherwise it emits the next op of a uniformly chosen open transaction. A history is
  one fully deterministic sequence.
- `OpResult` is fully comparable, including `RowId`s. Phase 2 runs the same `Op`s through the
  engine on the deterministic executor in the same order, so allocation order is identical.
- **Seeds.** `RIZZDB_SEED` is always the seed of **one** history. Without it, the run picks a
  random master seed and history `i` uses `splitmix64(master ^ i)`. On failure the test
  prints the failing history's seed. With `RIZZDB_SEED` set, the test runs exactly that one
  history. The helper lives in `rizzdb_model::seed` and is reused by later phases.
- Property tests use proptest. The same helper builds their `Config` with
  `rng_seed = RngSeed::Fixed(RIZZDB_SEED)` when it is set. proptest's regression files
  (`proptest-regressions/`, committed) are kept as well.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 2 | **`F64`**: canonicalization (including the NaN bit pattern); `Ord` total and consistent with `Eq` and `Hash`. **`Value`**: for same-type pairs, `sql_eq` returns `None` iff a side is NULL, and `sql_cmp` agrees with `Ord` on non-NULL values. **`Json`**: generate `serde_json::Value` trees, serialize with random key order and whitespace; all variants parse to the same `Json`, and `Json::parse(j.as_str()) == j`. A fixed test pins sorted key order. **Schema**: unit tests for every `validate` and `check_row` rule. |
| 3, 4 | **Anomaly catalogue**, one test each. Isolation: dirty read prevented; dirty write → `WriteConflict`; fuzzy read prevented; lost update → second committer `WriteConflict`; phantom prevented (`scan` stable at snapshot); read skew prevented; **write skew allowed** (both commit). Own writes: read-your-writes for `get`, `get_by_pk` and `scan`; update or delete after own delete → `RowNotFound`; insert → delete → re-insert of one key in one transaction gives a new `RowId` and commits one row; insert + delete in one transaction is read-only at commit. Commit: aborted writes invisible; atomic multi-row visibility; read-only commit returns `None` and never conflicts; a failed write followed by commit commits only the successful writes. Keys: concurrent insert of one key → second committer `WriteConflict(Key)`; insert of a visible key → `DuplicateKey`; key inserted and deleted by others after `read_ts`, then inserted here → `WriteConflict(Key)`; delete + re-insert of `k` here while another transaction updates the old row and commits first → `WriteConflict(Row)`; PK change → `PrimaryKeyChanged`; own insert + delete of `k` while another transaction commits `k` → commits as read-only, no conflict. DDL: a table created after the snapshot is `UnknownTableName` by name and `UnknownTable` by id, for reads and writes. Sequences: not reused after aborts. |
| 5 | Over ≥10 000 histories, the test re-derives every expected result from the `Op`/`OpResult` log **without using model internals**: it keeps a list of committed write sets (by key, built from the ops of committed transactions) and per-transaction pending writes. (a) Every `Row`/`Rows` result equals the shadow view: commits with `commit_ts <= read_ts` replayed in order, then the transaction's successful writes in order. (b) Every `Failed`/`KeyNotVisible` is justified by the shadow view, and every successful write would be allowed by it. (c) Every `CommitFailed(WriteConflict)` is justified by a commit after `read_ts` that touched a key in this transaction's net write set (writes that cancelled out do not count), and every successful commit has no such commit. (d) Commit timestamps are dense, and the reported conflict target is the first one by the commit-step order. (e) `check_invariants` passes after every commit and abort. (f) Every `Begun` snapshot has `read_ts` equal to the latest commit timestamp (DDL included) before it in op order, and the matching catalog version. (g) Successful `Inserted` sequences increase by exactly 1 across all transactions, aborted ones included. (h) `Committed(None)` occurs exactly when the shadow's net write set is empty. **Coverage minimums** over 10 000 histories with default config (initial values; work item 6 sets them to about 25 % of the observed counts and records those in Implementation notes): writing commits 40 000; `KeyNotVisible` 50 000; `DuplicateKey` 15 000; aborts 10 000; transactions chosen read-only 20 000; `WriteConflict(Row)` 2 000; `WriteConflict(Key)` 1 000; write sets that cancel out completely 500; delete followed by re-insert of one key in one transaction 200. |
| 1, 6 | CI run on the commit that closes the phase. |

Net write set at key level: an insert of a key that was **absent** from the transaction's
snapshot, later deleted again, cancels out. A key that was present at the snapshot and is
deleted, re-inserted and deleted again still nets to a delete.

Check (c) works at key level. That is equivalent to the model's row-level rule, because a row's
key never changes: if a key this transaction updated or deleted was touched after `read_ts`,
then the row that held it at `read_ts` has a newer version.

## Open questions

None. Resolved on 2026-10-31:

1. **Toolchain:** pin the exact stable `1.99.1` in `rust-toolchain.toml`; bump deliberately.
2. **Primary key:** a single NOT NULL column of type `Int64`, `Text` or `Bool` in P0.
   Composite keys are deferred.
3. **CI:** GitHub Actions on push to `main`.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-0/<#>`.
"Implemented, agent-reviewed" means the agent review round is done and its findings are fixed;
`Reviewed` follows the human review.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Workspace with `rizzdb-core` (one smoke test), toolchain, lints, `clippy.toml`, fixture check, CI, `AGENTS.md` commands | CI green; `scripts/check-disallowed.sh` passes because the fixture fails clippy | — | Implemented, agent-reviewed | cbbb833, 681b77b |
| 2 | `rizzdb-core` identifiers, `Snapshot`, `Error` | Types as specified; unit tests for `Timestamp` ordering and increment | 1 | Implemented, agent-reviewed | 2a65c68 |
| 3 | Schema, `Value`, `F64`, `Json`, `Row`, validation | Exit criterion 2 tests pass | 2 | Implemented, agent-reviewed | d919163, 957d9fb |
| 4 | Reference model: catalog, write set, reads, writes, commit/abort, invariants | Semantics section implemented; a unit test for each write-set transition and commit step | 3 | Implemented, agent-reviewed | a456d27, 504cc57 |
| 5 | Anomaly catalogue | Every case in the test plan has a passing test | 4 | Implemented, agent-reviewed | b6c65f5, b41ca6b |
| 6 | History generator, executor, seed helper, independent shadow checks, coverage minimums | Exit criterion 5 | 4 | Implemented, agent-reviewed | b5b96ab, dad09d9 |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

- **Coverage minimums (item 6).** Observed over 10 000 default histories on 2026-10-31:
  writing commits ≈ 207 500, `KeyNotVisible` ≈ 276 000, `DuplicateKey` ≈ 153 000,
  aborts ≈ 50 000, no-write transactions ≈ 134 000, `WriteConflict(Row)` ≈ 16 500,
  `WriteConflict(Key)` ≈ 13 100, cancelled write sets ≈ 1 030, delete then re-insert ≈ 1 850.
  The test's minimums are about 25 % of these (52 000, 69 000, 38 000, 12 500, 33 000, 4 100,
  3 200, 250, 450). "Cancelled write sets" is 250, below the spec's initial 500, because 25 %
  of the observed count is what the rule prescribes.
- **No-write transactions (item 6).** The coverage counter counts transactions without write
  ops (chosen read-only, or writing ones that drew only reads), so it cannot detect a broken
  read-only choice on its own. A statistical unit test of the generator
  (`history::tests::generator_distributions`) checks the op mix, the no-write share
  (0.2 + 0.8 × mean(0.3ⁿ, n = 1..5)), the abort ratio, ops per transaction and the `RowSpec`
  NULL/special/payload ratios to within 1 percentage point.
- **Finite floats (item 6).** Drawn from random bit patterns (non-finite rejected), so all
  magnitudes and subnormals occur. The special-value set is `NaN, -0.0, +0.0, +inf, -inf`.
- **Invariant hook (item 6).** `check_invariants` runs after every commit (successful, read-only
  or failed) and every abort. The history test takes about 45 s in a debug build.
- **Seeding proptests (item 3).** `rizzdb-core` has a test-only dev-dependency on
  `rizzdb-model` for `seed::proptest_config()`. Cargo allows this cycle; the test build
  contains two copies of the core types, which is harmless because only the proptest
  `Config` crosses the boundary.
- **`create_table` order (item 4).** Validation runs before the duplicate-name check, so an
  invalid definition with an existing name returns `InvalidSchema`.
- **Unwrap in test code.** `rizzdb-model` and the integration test files allow
  `clippy::unwrap_used` at crate level, because `allow-unwrap-in-tests` does not cover helper
  functions outside `#[test]`.

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent round 1 | H1 `insert_as` monotonic assert contradicts ADR-0004 and commit-order replay | `insert_as` removed from Phase 0; mirroring engine IDs is designed in Phase 2 |
| spec | agent round 1 | H2 effect of a failed write undefined | A failed write has no effect and the transaction stays usable; `TransactionClosed` removed |
| spec | agent round 1 | H3 write-set net effect undefined (read-only detection, key conflicts, same-ts key versions) | Write set defined as net-effect map with a transition table; commit steps defined on it |
| spec | agent round 1 | H4 self-consistency checks validate the model against itself and one-directionally | Shadow state re-derived from the op log; checks justify failures and successes; coverage minimums; invariant check after every commit |
| spec | agent round 1 | M1 ADRs relied on but not accepted; ADR-0004 field names differ | Spec accepts 0004/0005/0010 and quotes the rules it needs from 0003/0006/0011/0012; process gate updated; ADR-0004 aligned |
| spec | agent round 1 | M2 sequence counter scope and initial values ambiguous | Per `(table, partition)`, starting at 0; first commit is ts 1; spec and ADR-0004 |
| spec | agent round 1 | M3 conflict reporting and `OpResult` not deterministic | Step order and lowest-id-first rule; `ConflictTarget`; `KeyNotVisible`; full `OpResult` comparison |
| spec | agent round 1 | M4 ops on a table outside the snapshot catalog undefined | Every op checks the snapshot catalog; reads return `Result`; `UnknownTable` by id |
| spec | agent round 1 | M5 op row content underspecified | `RowSpec` with explicit distributions |
| spec | agent round 1 | M6 `get_by_pk` overlay unspecified; redundant PK map | PK map removed; all reads defined via the overlaid `scan()` |
| spec | agent round 1 | M7 seed semantics and proptest unclear | Master seed with per-history seeds; proptest regression files are its repro mechanism |
| spec | agent round 1 | M8 empty workspace, nextest, `unwrap_used` scope | Item 1 includes `rizzdb-core` with a smoke test; nextest install documented; `rizzdb-model` allows `unwrap_used` |
| spec | agent round 1 | M9 anomaly catalogue gaps | Seven cases added |
| spec | agent round 1 | M10 vacuous JSON property | Generate JSON trees with permuted key order and whitespace |
| spec | agent round 1 | L1 incomplete disallowed list, one-off check | List extended; permanent fixture check in CI |
| spec | agent round 1 | L2 PK index bounds, "empty column names" | Bounds check added; empty-name cases spelled out |
| spec | agent round 1 | L3 JSON relies on serde_json features | Test pins sorted keys; number limits documented |
| spec | agent round 1 | L4 NaN bits, mixed-type property, text order | Bits named; property limited to same-type pairs; byte order stated |
| spec | agent round 1 | L5 `TxnId`, `insert_as` not needed in Phase 0 | `TxnId` type only; `insert_as` moved to Phase 2 |
| spec | agent round 2 | H1 PK rules contradict ADR-0005 wording (PK change, `DuplicateKey` after own delete) | ADR-0005 reworded: `DuplicateKey` uses the overlaid view; storage `update` rejects key changes, callers do delete plus insert |
| spec | agent round 2 | M1 shadow checks trust the model's snapshots, `RowId`s and read-only detection | Checks (f), (g), (h) added; (d) also checks the conflict target |
| spec | agent round 2 | M2 seed rules contradictory; proptest not seeded from `RIZZDB_SEED` | `RIZZDB_SEED` is a per-history seed; proptest seeded from it when set |
| spec | agent round 2 | M3 `RowId` allocation timing ambiguous between ADR-0003 and ADR-0004 | Rule quoted (allocated at insert time); ADR-0003 step 1 reworded |
| spec | agent round 2 | M4 op mix unspecified; minimums too low and missing for rare paths | Op weights, key distribution and interleaving specified; minimums raised and added for key conflicts, cancellations and delete-then-reinsert |
| spec | agent round 2 | M5 fixture crate, `-D warnings`, resolver, toolchain components | Settings stated in the workspace section (verified by the reviewer with clippy 1.99.1) |
| spec | agent round 2 | L1 `sql_eq` mismatched types differ between debug and release | Always panics; the query builder rejects mismatches earlier |
| spec | agent round 2 | L2 CI skips doctests | `cargo test --doc` added to CI |
| spec | agent round 2 | L3 key-level net write set underspecified | Cancellation rule stated |
| spec | agent round 2 | L4 `scan_at` catalog, conflict target unchecked, no DDL in histories | `scan_at` uses the catalog at `ts`; target checked in (d); DDL in histories left out of P0 histories (covered by the catalogue) |
| 1–4 | agent code review | M1 commit step 4 not tested directly | `commit_step_4_applies_and_publishes` (504cc57) |
| 1–4 | agent code review | M2 `check_invariants` never shown to fire | `should_panic` test per invariant (504cc57) |
| 1–4 | agent code review | L1 typo in `clippy.toml` passes CI; script passes if any one method is flagged | Fixture calls all 17 methods; script requires 17 flags and fails on unresolvable paths (681b77b) |
| 1–4 | agent code review | L2 `create_table` checks name before validating | Validate first (504cc57); recorded in Implementation notes |
| 1–4 | agent code review | L3 `Json` missing from the same-type `Value` property | Added (957d9fb) |
| 1–4 | agent code review | L4 no positive Text/Bool PK test; none→update/delete transitions not asserted | Added (957d9fb, 504cc57) |
| 1–4 | agent code review | L5 proptests not seeded from `RIZZDB_SEED` | Seeded via `rizzdb_model::seed::proptest_config()` (957d9fb) |
| 5–6 | agent code review | M1 read-only minimum counts no-write transactions; broken read-only choice undetected | Counter renamed; statistical generator test added (dad09d9) |
| 5–6 | agent code review | M2 minimums and observed counts not recorded; work-item table stale | Recorded in Implementation notes; table updated |
| 5–6 | agent code review | L1 invariant hook only after writing commits | Hook after every commit and abort (dad09d9) |
| 5–6 | agent code review | L2 generator distributions untested | `generator_distributions` (dad09d9) |
| 5–6 | agent code review | L3 finite floats only in ±1e9; extra `-NaN` special value | Random bit patterns; special set per spec (dad09d9) |
| 5–6 | agent code review | L4 DDL and read-your-writes cases partly covered | Assertions added (b41ca6b) |
| 5–6 | agent code review | Nit: failure message prints a placeholder test name | Prints the current test name (dad09d9) |

## Retro

- Two spec review rounds (29 findings) paid off: the code review found no design-level issue, only test and API gaps.
- Coverage counters alone cannot prove a generator branch works (no-write transactions); pair them with a statistical unit test of the generator. Keep that pattern for every new generator knob.
- The "minimum = about 25 % of observed" rule is simple and held up through Phase 7; keep it, and record the observed counts with a date in the spec.
