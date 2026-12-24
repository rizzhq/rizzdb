# Phase 22 — Keys and types: encoded composite keys, decimal/date/timestamp, partial-column updates

- **Status:** Done (2026-11-17; four exit 8 rows missed and recorded, note 55,
  [results](../experiments/phase-22-results.md)). Approved 2026-11-15 (two review rounds): round 1, 13 findings (4 high, 6
  medium, 3 low) on 620e4bd; round 2, 11 findings (1 high) on 3255341, "approve after these
  fixes"; all resolved in the Review log
- **Plan section:** [`docs/p2-plan.md#phase-22--keys-and-types`](../p2-plan.md)
- **ADRs:** [0025](../../adr/0025-encoded-keys-and-composite-primary-keys.md) (new, Accepted:
  encoded keys, composite primary keys, `RowId` without a partition),
  [0026](../../adr/0026-decimal-date-timestamp-and-one-type-dispatch.md) (new, Accepted: the three
  types and the dispatch point; extends 0010),
  [0027](../../adr/0027-partial-column-update-records.md) (new, Accepted: the `Patch` record);
  relies on 0024 (table traits), 0023 (publish step), 0022 (persisted representations), 0020
  (schema evolution), 0017 (recent-change table), 0005 (first-committer-wins); 0010, 0014 and
  0024 get amendment notes when 0025–0027 are accepted
- **Problems:** architecture review P7 (single-column key, `PartitionId::ZERO` everywhere, `Value`
  dispatched in about eight places, full-row update images); Phase 18 emulations of checkout
  and price_stock; P2 exit criterion 3's second half for patch writes; P2 exit criterion 5's
  composite-key and type part
- **Depends on:** Phase 21 closed (its item 9, the measurement, was still Pending when this
  draft was written)
- **Size:** L

## Goal and exit criteria

Keys are one order-preserving byte encoding, composite, used everywhere the engine compares or
hashes a key. Money and time have types, handled through one dispatch point at the cost of
`Int64`. An update that changes a few columns logs only those columns, and representations
learn which columns changed. The e-shop benchmark drops its checkout and price_stock
emulations.

The targets below are fixed in this draft, before the `p22-pre` runs (P2 decision log row 6).

1. **Encoded keys (ADR-0025).**
   - `rizzdb_core::Key` and `KeyRange` over encoded bounds are the only key representation in
     the engine. `rg -w 'encode_pk|decode_pk' crates tests` finds nothing.
     `TableReader::get_by_key` and `key_owner` take `&Key`, `ConflictTable` keys by `Key`,
     `WriteOp::Delete` and `Prev::key` hold a `Key`.
   - **Order property** (proptest, every key type, arities 1–4, text with embedded NULs and
     shared prefixes): `Key` byte order equals the lexicographic `Value` order of the tuples;
     prefix encodings are byte prefixes; `decode(encode(t)) == t`; decoding arbitrary bytes
     never panics.
2. **Composite primary keys.** `TableDef::primary_key: Vec<ColumnId>` (1–16 columns). Insert,
   `get_by_pk`, `scan_range` with full and prefix bounds, uniqueness (`DuplicateKey`), key
   conflicts (`WriteConflict` with `ConflictTarget::Key`) and the "key must not change" rule
   work on composite keys on reference, LSM and column-primary tables. The model differential
   proves it (exit 7).
3. **No partition id.** `rg -w 'PartitionId|partition_id' crates tests` finds nothing.
   `RowId { sequence }` is built with `RowId::new(sequence)` and encoded in 8 bytes.
4. **Types (ADR-0026).**
   - `Decimal(p, s)` (p ≤ 18), `Date` and `Timestamp` work as table columns (all three
     storages, row and column-primary), as key columns and as bitmap-index columns, in filters,
     `GROUP BY`, `ORDER BY`, `MIN`/`MAX`/`SUM`/`AVG`/`COUNT` with ADR-0026's result types.
     Projections reject them with `InvalidSchema`.
   - **One dispatch point:** outside the two files that define the types
     (`crates/rizzdb-core/src/types.rs` and `crates/rizzdb-core/src/value.rs`) and the tag
     functions of `crates/rizzdb-log/src/codec.rs`, no non-test code under `crates/` except
     `crates/rizzdb-bench` names a variant `Decimal`, `Date` or `Timestamp` of `Value`,
     `DataType` or `TypeKind`. The check matches `Value::`, `DataType::`, `TypeKind::` and
     `Self::` forms, glob imports of those enums (`use …::{Value,DataType,TypeKind}::*`) and
     braced imports naming the variants (`use …::DataType::{Date, …}`). A
     new `check-disallowed.sh` check enforces it, and its fixture proves that it fires on each
     form (see "Dispatch check" below).
5. **Partial-column updates (ADR-0027).**
   - `Txn::update_columns` logs `MutationOp::Patch`. **Deterministic size:** the eshop stock
     decrement (one `Int64` slot of a product row) encodes as a mutation of **≤ 40 bytes**
     (36 by the layout in "Data formats": table 4, row id 8, tag 1, `base_ts` 8, count 4, slot
     2, value 9), against the `Put` of the same row (≈ 528 bytes, computed in the test); a
     golden-bytes test pins the encoding.
   - **E-shop WAL bytes per commit** (new counter `Engine::wal_appended_bytes`, added in item 0
     before the pre runs): post median of three **≤ 0.5 × pre** median of three. The estimate
     in ["WAL bytes per commit"](#wal-bytes-per-commit) gives ≈ 0.35 ×; the target is fixed
     here, before any pre or post data.
   - `EMULATIONS` in `crates/rizzdb-bench/src/eshop.rs` has no `checkout` or `price_stock`
     entry; order lines are keyed `(order_id, line)`; stock and price changes use
     `update_columns`.
6. **Facets clean on unrelated patches** (P2 exit criterion 3, second half, for patch writes).
   - Unit: a patch that does not name an index's column changes neither the index's dirty set
     nor its codes; a patch that names it behaves as a `Put` does today.
   - **E-shop:** the new per-index counter `dirty_inserts` (rows entering the dirty set during the
     measured window) is **0 for brand, category, color, size and material** in every post run;
     price_band's is reported (it is > 0: price changes patch `price` and `price_band`).
7. **Correctness:**
   - the full definition of done, including loom and `RIZZDB_LSM_TINY`;
   - the model differential with composite keys, prefix ranges, the three types and
     `update_columns`, on all three storages;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign, with patches, composite keys and the new types in the driver's workload;
   - recovery tests for patches (base in a run, base in the replayed memtable, base under an
     older shape, a missing base and a base with the wrong `base_ts` handled by the row-level
     violation policy as a delete of a missing row is, loaded projections and indexes replaying
     patches with images, derived-only replay of an index, projection rebuilt);
   - a database of the previous format is refused with `Unsupported` at open, and nothing is
     deleted.
8. **No regression** (gateway host, suite `reads`, post median of three against pre median of
   three):
   - `eshop` (NVMe): ops/s ≥ 0.95 × pre; no operation's p50 above 1.1 × pre; checkout and
     price_stock p50 are reported (expected lower), not gated beyond that;
   - `latency --storage lsm --seconds 60`: commit p50 ≤ 1.1 × pre;
   - `lsm-reads`: point by key cold and warm p50 ≤ 1.05 × pre, and key range of 100 blocks per
     op ≤ pre + 0.5 (the bench's keys are `Int64`, whose 8-byte encoding does not change);
   - `eshop-analytics` (10 M lines): Q1–Q3 warm ≤ 1.05 × pre, and Q1–Q3 return the same
     checksums as pre (decimal units are cents, dates are day numbers).

## Scope

**In:** exits 1–8; ADR-0025–ADR-0027; the eshop schema on the new keys, types and patches; the
two bench counters (item 0); the query planner's key-range pushdown for the leading key
column.

**Out:**
- **Secondary ordered indexes, unique secondary indexes, nullable and float key components**
  (Phase 23). ADR-0025 reserves their encodings; nothing implements them.
- **Facet dirtiness for full-row updates** (Phase 24: comparing old and new indexed values in
  `apply_mutation`). Only patches skip unrelated indexes here.
- **Patches in storage** (memtables and runs keep full rows; ADR-0027 alternative 1).
- **Commutative deltas** (`stock -= n` without conflicts), column-level conflicts. Patches
  conflict at row level like any update.
- **Automatic diffing of `Txn::update`** into a patch.
- **Decimals above 18 digits, time zones, intervals, casts and arithmetic expressions** (P3
  with SQL). `Decimal::checked_add` exists only for `SUM`.
- **Partitions.** `PartitionId` is deleted, not hidden.
- **Key-range pushdown on later key columns, and point gets from equality on all key
  columns of a composite key** in the planner (P3).
- **Projection support for the new types** (projections retire in Phase 25, decision D4).

## Design

### Where the current code changes

| Today | Phase 22 | Notes |
| --- | --- | --- |
| `RowId { partition_id: PartitionId, sequence }`, `RowId::new(PartitionId::ZERO, s)` (≈ 140 sites) | `RowId { pub sequence: u64 }`, `RowId::new(s)` | `PartitionId` deleted from `ids.rs`, `lib.rs`; the "partition is not 0" rules in `meta.rs`, `state.rs`, `components.rs`, `segment.rs` go |
| `codec::put_row_id` / `get_row_id` (12 bytes) | 8 bytes (`u64`) | WAL, `.tbl`, index and segment files |
| `TableDef::primary_key: ColumnId`, `TableDefInput::primary_key: ColumnId` | `Vec<ColumnId>` | `validate`, `evolve` (no drop of any key column), `put_table_def`/`get_table_def` |
| `TableDef::key_of(&Row) -> &Value` | `key_of(&Row) -> Key` (encodes) | Callers: `Txn::prepare`, `insert_check`, `update_check`, `delete_check`, `scan_range`, recovery `live`, LSM `apply`, reference and columnar apply, `meta.rs` |
| `rizzdb_lsm::key::{encode_pk, decode_pk}` | `rizzdb_core::Key::{encode, of_row, decode}` | `key.rs` keeps `row_key`, `row_sequence`, `entry_cmp` |
| `KeyRange { lower: Bound<Value>, upper: Bound<Value> }` and `KeyRange::validate` (`crates/rizzdb-core/src/range.rs`) | `KeyRange { lower: Bound<Key>, upper: Bound<Key> }` in the same file, built by `KeyRange::from_values` / `prefix`; `validate` deleted | Encoding validates; `contains(&Key)`, `bounds()`; `Key` itself is in the new `key.rs` |
| `chunked.rs:33` `KeysChunk::resume: Option<Value>`; `chunked.rs:273` key cursor `after: Option<Value>`; `ChunkSource::key_chunk(.., after: Option<&Value>)` with its implementations `reference.rs:502`, `reference.rs:950` and the LSM's (`lsm.rs:2524`, `2563–2572`, which decodes keys back with `decode_pk`) | `Option<Key>` / `Option<&Key>` (resume after the last key's bytes) | The Phase 21 streams (`batch_stream.rs`, `stream.rs`) have no key resume: they stream `RowId` scans and table columns only (checked) |
| `plan.rs:98` `tighter(Bound<Value>, Bound<Value>, lower)`; `plan.rs:135` `pk_range(..) -> Option<KeyRange>` over `def.primary_key`; `plan.rs:157` point read on `def.primary_key` | `tighter` keeps `Bound<Value>` and runs on the leading key column's conjuncts; `pk_range` returns `Result<Option<KeyRange>>` and converts the tightened bounds once with `KeyRange::from_values` (a type error is already rejected at bind, so the `Err` arm is unreachable in practice and propagated, not unwrapped); the point read only for a one-column key | See "Planner" |
| `index.rs:920` `IndexWriter::replay_exact(&CommitRecord)` (matches `MutationOp::Put`) and `index.rs:655` `apply_mutation(ts, &RowMutation)` | both take the mutation with its image (`Applied`) | Patch rule (exit 6) in both |
| `projection.rs:265` `ProjectionWriter::apply_commit(&CommitRecord)` (matches `MutationOp::Put` at `:282`), called live and by `loaded::apply` (`loaded.rs:292`) | `apply_commit(&CommitRecord, images: &[Option<Row>]) -> Result<()>` | `Err` for a patch without an image (derived-only); see "Patch after-images, replay" |
| `rizzdb-log/src/checkpoint/v2_tests.rs` (`PartitionId`, `primary_key: ColumnId::ZERO`, `Value` keys) and every other test fixture building `TableDef`s or `RowId`s | adapted mechanically in items 2 and 7a | |
| `Txn::get_by_pk(t, &Value)` | `Txn::get_by_pk(t, &[Value])` | `ArityMismatch` / `TypeMismatch` for a bad key |
| `TableReader::get_by_key(ts, &Value)`, `key_owner(ts, &Value)` | `&Key` | ADR-0024 signatures amended |
| `ConflictTable.keys: HashMap<TableId, HashMap<Value, Timestamp>>`, `Entry::Key(TableId, Value)`, `record(…, (TableId, RowId, Value))` | `Key` in all three | |
| `ConflictTarget::Key(Value)` | `ConflictTarget::Key(Key)` | `Key::display(&TableDef)` for messages |
| `WriteOp::{Insert(Row), Update(Row, u32), Delete(Value, u32)}` | `+ Patch(Row, Vec<ColumnId>, u32, Timestamp)`; `Delete(Key, u32)` | `Patch` holds the after-image, the changed slots (ascending), the superseded length and its commit timestamp (`base_ts`) |
| `Txn::overlaid_with_prev` (`txn.rs:793`, reads with `TableReader::get`, no version timestamp) | returns the committed version's commit timestamp beside its length; reads through `multi_get(read_ts, &[id], Projection::Rows)`, whose `Fetched::Rows` carries it | |
| `MutationOp::{Put(Row), Delete}` | `+ Patch { base_ts: Timestamp, slots: Vec<(ColumnId, Value)> }` | ADR-0027; `base_ts` is the commit timestamp of the version the patch supersedes |
| `Applied { mutation, prev }`, `Prev { len, key: &Value }` | `Applied { mutation, row: Option<&Row>, prev }`, `Prev { len, key: &Key }` | `row`: the after-image (the `Put`'s row or the resolved patch image); `Applied::changed()` |
| `Pending { record, prevs, tables, durability }` | `+ images: Vec<Option<Row>>` (one per mutation; `Some` for patches) | Built in `prepare`, outside the section |
| `Subscription` queue of `Arc<Record>` | queue of `Arc<Published>` (record + `images`) | Handover catch-up (`handover.rs`) applies the images |
| `recovery::OwnedPrev { len, key: Value }`, `RowLookup::live` | `OwnedPrev { len, key: Key, ts: Timestamp, row: Option<Row> }` (`ts`: the version's commit timestamp; `row` kept for patches) | `validate_commit_rows` checks `base_ts` and returns resolved images |
| `IndexWriter::apply_mutation(ts, &RowMutation)` | `apply_mutation(ts, &Applied)` | Skips a patch without its column (exit 6) |
| `DataType::{Int64, Float64, Bool, Text, Json}` | `+ Decimal { precision, scale }, Date, Timestamp` | ADR-0026 |
| `codec::data_type_tag(t) -> u8` / `data_type_from_tag(u8)` (`codec.rs:361`, `:376`): one byte, cannot carry `p, s`. Callers: `put_table_def` (`codec.rs:404`) and `get_table_def` (`:418`), the `AddColumn` record (`:551`, `:645`), the index file header (`index_file.rs:144`, `:412`), the projection segment file's `(u32, u8)` column tags (`rizzdb-column/src/file.rs:331`, `:820`, `:1271`) and their tests (`file/tests.rs:817`, `index_file_tests.rs:565`, `:832`) | `codec::put_data_type(w, t)` / `get_data_type(r) -> DecodeResult<DataType>` (tag, then `precision`, `scale` for `Decimal`) for the catalog records and index files; projection files keep a one-byte **P0-only** tag, renamed `p0_type_tag` / `p0_type_from_tag`, which refuses the new types (projections reject them, ADR-0026 decision 6) | New in item 3; the old names are deleted |
| `BoundExpr::data_type()` (`query.rs:529–535`, a literal's type from `Value::data_type()`), the comparison rule `x != y` (`query.rs:446`) and the boolean checks (`query.rs:352`, `:432`) | `BoundExpr::data_type()` keeps columns' types and gives a literal `DataType::of_literal(&Value)` (a decimal: precision 18, its own scale); comparisons are legal iff `DataType::comparable(a, b)` (same kind, and for decimals the same scale, precision ignored); the boolean checks compare `kind()` with `TypeKind::Bool` | In `types.rs`; item 5b. `Decimal(12, 2)` compares with `Decimal(14, 2)` and with a literal at scale 2, not with scale 3 |
| `Value::data_type()` (deleted) at `value.rs:165` (`sql_cmp`), `range.rs:32`, `batch.rs:414`, `schema.rs:208`, `schema.rs:304`, `query.rs:533` (a literal's type), `index.rs:1867`, `index_file.rs:463`, `segment.rs:876`, `file.rs:759`, `colblock.rs:232` | `t.admits(&v)` for checks; `Value::kind()` where only the kind is needed (`sql_cmp`'s `same_type`, `colblock.rs:232`, a literal's kind for binding, which then takes the column's `DataType`) | Open question 1 of the draft, settled (decision 15) |
| `Column { data, validity }` (≈ 78 literals) | `Column::new(data, validity)` / `Column::typed(t, data, validity)`; field `data_type` | `Column::data_type()` returns the field |

### Types and interfaces

#### Keys (`Key` in `crates/rizzdb-core/src/key.rs`, new; `KeyRange` stays in `crates/rizzdb-core/src/range.rs`)

```rust
/// An encoded key: the memcomparable encoding of one value per key column (ADR-0025).
/// Byte order equals tuple order under `Value`'s order for keys of one table.
/// One allocation per encoded key; clones share it (decision 16).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(Arc<[u8]>);

impl Key {
    /// The key of `values` (one per key column of `def`, in key order).
    /// # Errors
    /// `ArityMismatch` unless `values.len() == def.primary_key.len()`; `TypeMismatch` (naming
    /// the key column) for a value its column's type does not admit; `NullViolation` for NULL.
    pub fn encode(def: &TableDef, values: &[Value]) -> Result<Key>;
    /// The key of a row that passed `TableDef::check_row` (no checks; `debug_assert`s).
    pub fn of_row(def: &TableDef, row: &Row) -> Key;
    /// The key's values; `None` if the bytes are not a key of `def` (corruption reporting).
    pub fn decode(&self, def: &TableDef) -> Option<Vec<Value>>;
    pub fn as_bytes(&self) -> &[u8];
    /// From stored bytes (key-tree entries); validity is checked by `decode` where needed.
    pub fn from_bytes(bytes: &[u8]) -> Key;
    /// For messages: the decoded tuple, or the hex bytes.
    pub fn display(&self, def: &TableDef) -> String;
}

/// A range of encoded keys (ADR-0025 decision 4). A non-empty range's bounds are valid
/// `BTreeMap::range` bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    pub lower: Bound<Key>,
    pub upper: Bound<Key>,
}

impl KeyRange {
    pub fn all() -> Self;
    /// Bounds on value prefixes of length 1..=arity: `Included(p)` lower → `Included(enc(p))`;
    /// `Excluded(p)` lower → `Included(succ(enc(p)))`, and **the empty range** if `enc(p)` is
    /// all `0xFF` (no key is above every extension of `p`); `Included(p)` upper →
    /// `Excluded(succ(enc(p)))`, and `Unbounded` if `enc(p)` is all `0xFF`; `Excluded(p)` upper
    /// → `Excluded(enc(p))`. A full-length bound is the ordinary bound on that key (its
    /// extensions are itself). The empty range is represented as
    /// `(Excluded(k), Excluded(k))` for any key `k` and reported by `is_empty`.
    /// # Errors
    /// As `Key::encode`, with `ArityMismatch` for an empty or too long prefix.
    pub fn from_values(def: &TableDef, lower: Bound<&[Value]>, upper: Bound<&[Value]>) -> Result<Self>;
    /// All keys starting with `prefix`.
    pub fn prefix(def: &TableDef, prefix: &[Value]) -> Result<Self>;
    pub fn is_empty(&self) -> bool;
    pub fn contains(&self, key: &Key) -> bool;
    pub fn bounds(&self) -> (Bound<&Key>, Bound<&Key>);
}
```

These are the final shapes. The encoding functions take the key columns' types
(`Key::encode_typed(&[DataType], &[Value])`, `decode_typed`, `KeyRange::from_typed_values`)
and the `TableDef` forms above wrap them with `def.key_types()`; work items 6 and 7a build them
in that order, with the range type named `EncodedKeyRange` until item 7d.

`succ(b)` is the shortest byte string above every string with prefix `b`: drop trailing `0xFF`
bytes and increment the last byte. The encoding is defined in ADR-0025 decision 2; it is one
function per physical type (`PhysicalType::I64`, `Bool`, `Text`; ADR-0026), so `Decimal`, `Date`
and `Timestamp` keys need no code of their own.

**Hashing and allocation:** the recent-change table and the reference key map hash and compare
`Key` bytes. `Key` is one `Arc<[u8]>` allocation per encoded key: `prepare` encodes one key
per write, and the recent-change table, `Prev::key` and the key maps share it by reference
count. Decision 16 weighs an inline representation against exit 8's commit p50 gate.

#### Schema (`crates/rizzdb-core/src/schema.rs`)

```rust
pub struct TableDef {
    // …
    /// The primary key: 1..=16 distinct live NOT NULL columns of key types (ADR-0025), in key
    /// order. No key column can be dropped (`evolve`).
    pub primary_key: Vec<ColumnId>,
    // …
}
impl TableDef {
    pub fn key_of(&self, row: &Row) -> Key;               // Key::of_row
    pub fn is_key_column(&self, c: ColumnId) -> bool;
}
pub struct TableDefInput { pub name: String, pub columns: Vec<ColumnDef>, pub primary_key: Vec<ColumnId> }
pub const MAX_KEY_COLUMNS: usize = 16;
```

`validate` errors (`InvalidSchema`): empty or too long key, duplicate or out-of-range key column,
a nullable key column, a key column of a non-key type (`DataType::is_key_type`). `evolve`:
`DropColumn` of any key column fails as the single key column's drop does today.
`IndexDef::validate`: the indexed column must be NOT NULL and `DataType::is_index_type` (the
P0 three plus `Decimal`, `Date`, `Timestamp`). `ProjectionDef::validate`: every column
`DataType::is_projectable` (the P0 five).

#### Types (`crates/rizzdb-core/src/types.rs`, new; ADR-0026)

```rust
pub enum DataType { Int64, Float64, Bool, Text, Json, Decimal { precision: u8, scale: u8 }, Date, Timestamp }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalType { I64, F64, Bool, Text, Json }

/// A data type without its parameters (`Value::kind`, `DataType::kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind { Int64, Float64, Bool, Text, Json, Decimal, Date, Timestamp }

/// A borrowed physical value (what storage, kernels and key encoding dispatch on).
pub enum Physical<'a> { Null, I64(i64), F64(F64), Bool(bool), Text(&'a str), Json(&'a Json) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Decimal { scale: u8, units: i64 }      // field order: same-scale values order by units
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);                              // days since 1970-01-01
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimestampMicros(i64);                   // µs since 1970-01-01T00:00:00

impl DataType {
    pub const fn physical(self) -> PhysicalType;
    /// Whether a non-NULL `v` is a value of this type (type, decimal scale and precision,
    /// date/timestamp range). NULL: `false` (nullability is the column's rule).
    pub fn admits(self, v: &Value) -> bool;
    pub fn is_key_type(self) -> bool;        // Int64, Bool, Text, Decimal, Date, Timestamp
    pub fn is_index_type(self) -> bool;      // same set
    pub fn is_projectable(self) -> bool;     // the P0 five
    pub fn is_orderable(self) -> bool;       // all but Json
    pub fn decimal(precision: u8, scale: u8) -> Result<DataType>; // InvalidSchema unless 1 ≤ p ≤ 18, s ≤ p
    /// Whether values of `a` and `b` may be compared when a query is built: same kind and,
    /// for decimals, the same scale (precision is irrelevant to comparison).
    pub fn comparable(a: DataType, b: DataType) -> bool;
    /// The binding type of a literal (`None` for NULL): its kind's type, a decimal as
    /// `Decimal(18, its scale)`. Only for binding, never for a column check.
    pub fn of_literal(v: &Value) -> Option<DataType>;
    pub const fn kind(self) -> TypeKind;
    pub fn sum_type(self) -> Option<DataType>;   // Int64→Int64, Float64→Float64, Decimal(_,s)→Decimal(18,s)
    pub fn avg_type(self) -> Option<DataType>;   // Int64, Float64, Decimal → Float64
    /// The `SUM` result from the exact `i128` sum of the physical integers of a column of this
    /// type (`Int64`: fits `i64`; `Decimal(_, s)`: at most 18 digits, as `Decimal(18, s)`).
    /// # Errors
    /// `NumericOverflow` beyond the result type.
    pub fn sum_finish(self, sum: i128) -> Result<Value>;
    /// The `AVG` result (`Float64`) from the exact `i128` sum and the count: one conversion
    /// of the sum, divided by `count` and, for `Decimal(_, s)`, by `10^s`.
    pub fn avg_finish(self, sum: i128, count: u64) -> f64;
    pub fn parse_value(self, text: &str) -> Result<Value>; // "12.50", "2024-10-04", "2024-10-04T12:00:00.000001"
}
impl Value {
    pub fn physical(&self) -> Physical<'_>;
    pub fn from_physical(t: DataType, p: Physical<'_>) -> Value;   // debug_assert t.physical() matches
    /// The kind of a non-NULL value (`None` for NULL). Replaces `Value::data_type()`, which a
    /// decimal could not answer (its precision belongs to the column).
    pub fn kind(&self) -> Option<TypeKind>;
    /// Same logical type (for decimals: same scale); used by `sql_cmp`'s assertion.
    pub fn same_type(&self, other: &Value) -> bool;
    pub fn decimal(units: i64, scale: u8) -> Result<Value>;        // InvalidValue above 18 digits or scale > 18
    pub fn date_ymd(y: i32, m: u32, d: u32) -> Result<Value>;
    pub fn timestamp_micros(us: i64) -> Result<Value>;
}
impl Decimal { pub fn units(self) -> i64; pub fn scale(self) -> u8; pub fn parse(text: &str, scale: u8) -> Result<Decimal>; pub fn checked_add(self, o: Decimal) -> Option<Decimal>; }
impl fmt::Display for Decimal / Date / TimestampMicros { … }       // ISO forms; civil dates by Hinnant's algorithm
```

New error `Error::InvalidValue { message }` for constructors and parsers. `Value::data_type()`
is **deleted** (decision 15); its eleven non-test call sites, listed in the change table, use
`DataType::admits` for checks and `Value::kind()` where only the kind matters. `sql_cmp`
asserts `same_type`. `value.rs` keeps the `Value` enum, its derived and hand-written `Ord`,
`kind()` and `same_type()`; everything else type-specific moves to `types.rs`.

**Dispatch check** (`scripts/check-disallowed.sh`, exit 4). It scans `crates/*/src` (not
`crates/rizzdb-bench`, whose workloads define schemas and literals as data) with test code
exempt as in the slot check, and skips `rizzdb-core/src/types.rs`, `rizzdb-core/src/value.rs`
and, in `rizzdb-log/src/codec.rs`, the existing functions `put_value`, `get_value`,
`skip_value` and `value_len` and the functions `put_data_type` / `get_data_type`, which item 3
adds in place of `data_type_tag` / `data_type_from_tag` (see the change table). It flags
`(Value|DataType|TypeKind|Self)::(Decimal|Date|Timestamp)\b`, `(Value|DataType|TypeKind)::\*`
and braced imports `(Value|DataType|TypeKind)::\{[^}]*\b(Decimal|Date|Timestamp)\b`. The
check lands in item 5b, after the tree-wide sweep: items 3–5a add temporary arms for the new
variants (see the work items), which it would flag. `Self::Decimal` is flagged everywhere outside the
exempt files: no other type in the workspace has variants of those names (checked when the
rule lands; a future one would rename or extend the exemption). The two files are exempt
rather than `Value` moved into `types.rs` because `value.rs` is the definition (enum,
derives, `Ord`), and moving it would churn every `use rizzdb_core::value::…` for no gain in
the property the check protects: that **behaviour** per type lives in one file. Building a
decimal type goes through `DataType::decimal(p, s)`, also in the bench.

`Column` (`batch.rs`):

```rust
pub struct Column {
    pub data: ColumnVec,              // physical; ColumnVec::Int64 holds I64 types' integers
    pub validity: Vec<bool>,
    data_type: DataType,              // logical; private, so it stays consistent with `data`
}
impl Column {
    /// The P0 type of `data` (`ColumnVec::Int64` → `Int64`). Only for tests and for columns
    /// that are P0 by construction (counts, row ids); it cannot know that integers are
    /// decimals or dates. Non-test code building a column of a schema type uses `typed`.
    pub fn new(data: ColumnVec, validity: Vec<bool>) -> Self;
    /// `debug_assert!(t.physical()` matches `data`).
    pub fn typed(t: DataType, data: ColumnVec, validity: Vec<bool>) -> Self;
    pub fn data_type(&self) -> DataType;
    // `empty`, `with_capacity`, `push`, `get` dispatch on `t.physical()` and `from_physical`.
}
```

#### Partial-column updates (`crates/rizzdb-txn/src/txn.rs`; ADR-0027)

```rust
impl Txn<'_> {
    /// Replaces the slots in `changes` of a visible row and keeps the others.
    /// The after-image is `def.conform(current)` with `changes` applied, where `current` is the
    /// row as this transaction sees it (its own write, else the committed version at
    /// `read_ts`). Logs a `Patch` unless the row's write is already an `Insert` or `Update`
    /// of this transaction (then the full image is kept, as `update` does).
    ///
    /// # Errors
    /// `RowNotFound`; `PrimaryKeyChanged` if `changes` names a key column; `InvalidSchema` for
    /// an empty `changes`, an unknown, dropped or repeated slot; `TypeMismatch` /
    /// `NullViolation` per slot; `Unsupported` for an insert-only table; the read's errors
    /// (`SnapshotTooOld`, `Io`, `StorageCorrupted`); `ReadOnlyTransaction`.
    pub fn update_columns(&mut self, t: TableId, id: RowId, changes: &[(ColumnId, Value)]) -> Result<()>;
}
```

Write-set merge rules (one `WriteOp` per row, as today):

| Existing write of the row | After `update_columns` | After `update` | After `delete` |
| --- | --- | --- | --- |
| none (committed row) | `Patch(after, changed, prev_len, base_ts)` | `Update(after, prev_len)` | `Delete(key, prev_len)` |
| `Insert(r)` | `Insert(after)` | `Insert(row)` | removed |
| `Update(r, len)` | `Update(after, len)` | `Update(row, len)` | `Delete(key, len)` |
| `Patch(r, c, len, b)` | `Patch(after, c ∪ changes, len, b)` | `Update(row, len)` | `Delete(key, len)` |
| `Delete(key, len)` | `RowNotFound` (the write set is unchanged) | `RowNotFound` | `RowNotFound` |

A patch that writes a slot's current value is still a change: the slot is in `changed` and the
record logs it. Comparing values to drop such slots (or the whole patch) would make the record
depend on data the caller did not ask about; Phase 24's value comparison handles index
dirtiness for that case.

`prepare` encodes a `Patch` write as `MutationOp::Patch { base_ts, slots }` with the
after-image's values of the changed slots (ascending), moves the after-image into
`Pending::images`, and computes the key
from the after-image (unchanged by construction). The conflict check treats `Patch` as a
rewrite (`row_changed_after`), exactly as `Update`.

```rust
/// One mutation as table storage and representations see it.
pub struct Applied<'a> {
    pub mutation: &'a RowMutation,
    /// The full after-image: the `Put`'s row, or the resolved patch image; `None` for a delete.
    pub row: Option<&'a Row>,
    pub prev: Option<Prev<'a>>,
}
impl Applied<'_> {
    /// The slots a patch changed (ascending); `None` for a put or a delete ("all slots").
    pub fn changed(&self) -> Option<impl Iterator<Item = ColumnId> + '_>;
}
```

Every `ApplySink::apply` implementation (`reference.rs`, `columnar.rs`, `lsm.rs`) and every
synchronous writer (`index.rs`, `projection.rs`, via `synchronous.rs`) reads `a.row` instead of
matching `MutationOp::Put`. A patch writes no key-tree entry in the LSM (its key is unchanged,
as for an update today: `lsm.rs` apply writes keys only when `a.prev.is_none()`).

**Index writer rule (exit 6):** `IndexWriter::apply_mutation(ts, a)` (`index.rs:655`) and
`replay_exact` (`index.rs:920`) return at once for a mutation, touching nothing, when it is a
patch whose slots do not contain `self.column`. Otherwise they run as today with the
after-image. A patch naming the column needs no image: the new value is in the record (so an
index replays a patch with or without an image).

### Data formats

No compatibility (decision D2). One format generation for the whole database:

| File | Change |
| --- | --- |
| Manifest | **`MANIFEST_V3_MAGIC = b"NXMAN\0\0\x03"`**; a v2 manifest is refused at open with `Unsupported("… a database written before Phase 22, which this binary no longer reads (decision D2)")`, before any other file is read, and nothing is deleted. The system file's catalog (table definitions) uses the new `TableDef` encoding. |
| WAL segment | `SEGMENT_FORMAT = 4`, payload `FORMAT_VERSION = 3` (frames unchanged from format 3); a format 3 segment is refused. |
| WAL payload | row id `u64`; mutation tag 0 `Put(row)`, 1 `Delete`, **2 `Patch`**: `base_ts: u64`, `count: u32 ≥ 1`, then per slot `column: u16`, value; value tags 6 `Decimal` (`scale: u8`, `units: i64`), 7 `Date` (`days: i32`), 8 `Timestamp` (`micros: i64`); data type encoding: tag (0–4 as today, 5 `Decimal` + `precision: u8` + `scale: u8`, 6 `Date`, 7 `Timestamp`); `CreateTable`: `key_count: u8` (1–16), then the key column ids (`u16` each) in place of today's single `u16`. The catalog `kind_version` 2 rule (storage kind) is unchanged. |
| LSM runs | key-tree keys are `Key` bytes (text escaped and terminated, composite); row-tree keys unchanged (8-byte sequence); row values in the new value tags. No run format version (runs are reachable only through a v3 manifest). |
| Column blocks (`colblock.rs`) | the physical encoding of the column's physical type (`I64` → FOR); zone maps on physical values; the logical type comes from the table definition. |
| Index files (Phase 14) | data type encoding as in the WAL; row ids `u64`. |
| Projection segment and delta files | row ids `u64` (no partition word). |
| Full-state `.tbl` checkpoints | row ids `u64`, new value tags. |

Decoding stays total (Phase 1 rule): a patch with zero slots, a `base_ts` of 0 or not below the
record's `commit_ts`, unsorted or repeated slots, a
decimal above 18 digits or a scale above 18, a date or timestamp out of range, or a key count
of 0 or above 16 is a decode error. `validate_meta` (`meta.rs`) adds, per patch, against the
definition at the record's catalog version: slots in range, live, not key columns, each value
admitted and NOT NULL respected.

Golden-bytes tests pin the new payload (`codec.rs` `golden_bytes_pin_the_format`, a new patch
golden) and the eshop stock-decrement size (exit 5).

### Algorithms

#### Patch after-images, live

1. `update_columns` (outside the section, under the read guard as `update`): resolve the
   table at the snapshot's catalog version; check `changes` against the definition; read the
   current row with `overlaid_with_prev` (own write, or the committed version at `read_ts`
   with its superseded length and commit timestamp); conform it with `def.conform`; replace
   the slots; record the write by the merge table above. `base_ts` is the committed
   version's commit timestamp (kept when patches of one row merge).
2. `prepare`: as today, plus `Patch` → `MutationOp::Patch { base_ts, slots }` (the
   after-image's values of the changed slots) and the after-image into `images[i]`.
3. Sequence step (section): unchanged. Validation against the recent-change table is by row,
   and the schema check (`SchemaChanged` against `section.catalog`, Phase 21 decision 11)
   guarantees that the shape the after-image was conformed to is the shape at `commit_ts`.
4. Publish step: `Applied { mutation, row: images[i].as_ref().or(put_row), prev }` per
   mutation; subscriptions get `Arc<Published>` with the images.

Why the image is right: first-committer-wins makes the version read at `read_ts` the version
superseded at `commit_ts` (a newer committed version would be a `WriteConflict`), so
`after = conform(superseded) ⊕ patch`. This is ADR-0027 decision 2.

#### Patch after-images, replay

`EngineReplay::live` (`crates/rizzdb-txn/src/recovery.rs:201`) already reads the superseded
version at the table's `applied_through` for every mutation (today with `reader.get`). It
reads it with `multi_get(applied_through, &[id], Projection::Rows)` instead, so it also gets
the version's commit timestamp (`OwnedPrev::ts`), and keeps the row in `OwnedPrev::row` when
the mutation is a `Patch`. `validate_commit_rows` (`crates/rizzdb-log/src/recovery.rs:185`)
gains the rules:

- `Patch` of a row not live at `ts − 1`: violation "patch of a missing row";
- `Patch` whose `base_ts` differs from the live version's commit timestamp: violation "patch
  of another version (base_ts B, live version at T)";
- `Patch` of a live row with the matching version: `prev` as for an update, and the resolved
  image `lookup.def(table).conform(base) ⊕ slots` returned beside the prevs
  (`ResolvedRows { prevs, images }`). `lookup.def` is the definition at the record's catalog
  version: `validate_meta` has already required the record's `catalog_version` to equal the
  current one (`meta.rs:173`).

`mutation_at` (`meta.rs:147`) takes a mutation's key only from a `Put`; the patch violations
pass the key of the live version from `OwnedPrev::key` (and the delete-style message without a
key when the row is missing).

Both violations follow the policy for row-level violations, as a delete of a missing row
does. `ReplayTarget::apply(record, &ResolvedRows)` builds `Applied` from the images exactly as
the publish step does.

Why the base is right, and why it is checked: the table's `applied_through` is the last
replayed commit that touched the table, and no commit between it and `ts` touched it, so the
version at `applied_through` is the version at `ts − 1`. That argument rests on the replay
routing, the per-component `replay_from` arithmetic and every storage's `applied_through`
being exact, each of which has had bugs before; a wrong base would silently produce a
different row than the one committed. `base_ts` turns that dependency into a check: the
patch names the version it was computed from, and replay refuses any other (ADR-0027
decision 2). It costs 8 bytes per patch.

**Loaded representations** (Phase 14 recovery step 3, `loaded::apply`, `loaded.rs:292`) get
every record above their own `replay_from`, whether or not the table replays it. They receive
the record **with `ResolvedRows.images`** (`None` per mutation where none was resolved):
`ProjectionWriter::apply_commit(record, images)` and `IndexWriter::apply_replay_commit` /
`replay_exact(record, images)`.

- **Records the table also replays** (its `replay_from < ts`): every patch has an image, so a
  loaded projection applies the after-image as the live path does, and a loaded index applies
  the patch rule.
- **Derived-only records** (the table's `replay_from ≥ ts`, the representation's `< ts`): the
  table's storage already holds the commit, its prevs are `None`, and no image is resolved
  (the table version at `ts` may be compacted away). A loaded **bitmap index** applies a patch
  from the record alone (the index writer rule: its column's value is in the record, or the
  patch does not concern it). A loaded **projection** cannot (it needs the unchanged projected
  slots): `apply_commit` returns `Err("patch in derived replay")` at the first patch without
  an image, and the existing failure path of `loaded::apply` (`failed` → `loaded.remove` →
  `report.rebuilt`, today used for an index's code-limit error) drops it and records the
  reason; Phase 14's rebuild then builds it from the table after recovery. No lookahead is
  needed: replay streams records, and the decision is taken at the record that needs it.
  Records the projection applied before that point are discarded with it.

`rizzdb-log`'s `DurableState` (`state.rs`, the full-state target and test oracle) resolves
patches from its own `rows` map.

#### Key encoding in the LSM key tree

`LsmAuthority::apply` appends `Key::of_row(def, row)` bytes for inserts and `prev.key` bytes for
deletes; `key_owner` / `get_by_key` look up `key.as_bytes()`; `key_range` maps `KeyRange`
bounds to byte bounds directly (no `encode_pk` of `Value` bounds) and resumes a cursor after
the last returned key's bytes (today it decodes keys back to `Value`s with `decode_pk`,
`lsm.rs:2563–2572`). The reference authority's `keys` map becomes `BTreeMap<Key,
BTreeSet<RowId>>`; the columnar test authority's likewise.

#### Planner

`rizzdb_query::plan::pk_range` (`plan.rs:135`) pushes conjuncts on the **leading** key column
into `KeyRange::from_values` with one-component prefixes. The equality shortcut at
`plan.rs:157` (point read) applies only to a single-column key. Other key predicates stay
residual.

### Concurrency

- `update_columns` holds no engine lock between its catalog hold and its single row read
  (ADR-0019), like `update`.
- The section does no extra work: the patch's encoding and image are built in `prepare`.
  `Pending` grows by the moved images; nothing is cloned in the section.
- Readers see a patched row only through the after-image applied in the publish step, at the
  commit's visibility (invariant 2); no storage ever holds a patch.
- Key encoding is pure; the recent-change table stays owned by the section (ADR-0017).
- No new lock, lock class or publication point; the existing loom models must pass unchanged.

### Measurement

- **Item 0** (bench and counters, no format change) adds `Engine::wal_appended_bytes()` (the
  existing `Durable::appended_bytes`, `crates/rizzdb-log/src/lib.rs:220`), an index counter
  `dirty_inserts` (incremented in `apply_mutation` when a row enters D; `Engine::index_dirty_inserts`,
  `#[doc(hidden)]`), and two `eshop` report lines: `wal bytes/commit` over the measured window
  and `facet dirty inserts (brand, category, color, size, material, price_band)`.
- **Runs** (suite `reads`, unchanged, `scripts/bench/gce-startup.sh:66`):
  - `p22-pre-1..3` at item 0's commit, after Phase 21 is closed;
  - `p22-post-1..3` at item 12's commit.

  Every gated figure is a median of three against a median of three, except exit 6, which must
  hold in each post run. About $2.5 in total, within the decision log's limits.
- **Schema change between pre and post:** the post `eshop` uses composite keys, the new types
  and patches; the pre uses Phase 18's emulations. That is the point of the comparison: the
  same logical operations, expressed natively. `eshop-analytics` loads the same lines (same
  seed) with `amount` and `price` as `Decimal(14, 2)` and `day` as `Date`; the CSV for DuckDB
  keeps integer cents and day numbers, so DuckDB's SQL and the cross-check are unchanged, and
  RizzDB's results are compared by decimal units.
- **Results** in `docs/archive/experiments/phase-22-results.md`, with the Phase 21 post medians
  alongside.

#### WAL bytes per commit

`Durable::appended_bytes` counts whole encoded frames: each frame's header (16 bytes in
segment formats 3 and 4: length, CRC, `synced_through`) plus its payload; segment headers are
not counted. Group commit (ADR-0023) changes how often a sync happens, not the bytes framed,
and the framing is identical pre and post, so the header cost is in both sides of the ratio;
the table charges one 16-byte header per commit to both as the worst case.

Encoded sizes per operation (commit header 31 bytes: format, kind, kind version, `commit_ts`,
`txn_id`, `catalog_version`, count; mutation header table 4 + row id 12 pre / 8 post + tag 1;
products ≈ 511-byte rows; carts 1–5 items, mean 3; one line and one stock change per sold
item):

| Commit | Share of commits | Pre bytes | Post bytes | What changes |
| --- | --- | --- | --- | --- |
| checkout | ≈ 19 % (7.1 of 37.1 committing write ops) | ≈ 2 006: 3 stock `Put`s × 528, order 66, 3 lines × 93, cart 46, header 31 | ≈ 505: 3 stock patches × 36, order 63, 3 lines × 87, cart 42, header 31 | patches; row id −4 per mutation; `order_lines.id` dropped and `line` added (same width); `price`/`amount` as decimals (+1 each), `day` as `Date` (−4) |
| cart | ≈ 67 % (25 of 37.1) | ≈ 100: cart `Put` 69, header 31 | ≈ 96: cart `Put` 65, header 31 | row id only; cart rows do not change |
| price_stock | ≈ 13 % (5 of 37.1) | ≈ 559: product `Put` 528, header 31 | ≈ 73: patch of `stock` 36 or of `price`+`price_band` 48 (mean 42), header 31 | patches |
| **mean per commit** (+16 frame header both sides) | | **≈ 544** | **≈ 188** | **ratio ≈ 0.35** |

Shares: of every 100 operations, 10 are checkouts, 25 cart updates and 5 price_stock changes.
A checkout empties its cart (`eshop.rs:635`), and a cart is refilled only by a cart update, so
about 29 % of checkouts find an empty cart, sell nothing and commit nothing (`Outcome::Skipped`):
7.1 committing checkouts per 100 operations.

Confounders, all part of what is measured (the workload expressed natively, not a
microbenchmark of the patch record): the dropped `order_lines.id` column (replaced by `line`, so no net width), the decimal tag byte
and the `Date` width, the shorter row id on every mutation, `base_ts`, and stock-outs (a
checkout skips sold-out items, which shortens checkouts on both sides alike; a checkout of an
empty cart, or of one with no item in stock, commits nothing). The 0.5 × target leaves room for the estimate's error (cart
JSON length, name length, item count) and is fixed before any data (decision log row 6).

### References

Read for this design (the local `refs/` checkout held only part of DuckDB's `src/storage` when
this draft was written; the reviewer should fetch the rest with `./scripts/fetch-refs.sh`
and check the citations):

- **Key encoding:** toydb `src/encoding/keycode.rs` (memcomparable keys, `0x00 → 0x00 0xFF`
  escape and `0x00 0x00` terminator); DuckDB `src/include/duckdb/common/radix.hpp` (sign-flipped
  big-endian integers).
- **Decimals:** DuckDB `src/include/duckdb/common/types/decimal.hpp` (decimal width chooses the
  physical integer; `int64` up to 18 digits); PostgreSQL `src/backend/utils/adt/numeric.c` (the
  arbitrary-precision alternative).
- **Dates and timestamps:** DuckDB `src/common/types/date.cpp`, `timestamp.cpp` (days and
  microseconds since the epoch); Howard Hinnant's `days_from_civil` for the civil conversion.
- **Partial updates:** PostgreSQL `log_heap_update` in `src/backend/access/heap/heapam.c`
  (prefix/suffix compression of full tuples in the WAL); DuckDB
  `src/storage/table/update_segment.cpp` (per-column update storage, the rejected
  alternative); TiFlash `dbms/src/Storages/DeltaMerge/` (delta layers).

## Test plan

- **Keys** (`rizzdb-core`, exit 1): the order property, prefix property, round trip and
  never-panic decode as proptests over random definitions (1–4 key columns of every key type)
  and tuples, with text drawn to include `\0`, `\0\xFF`-like sequences, shared prefixes and
  the empty string. `KeyRange::from_values`: every bound kind × prefix length against a
  brute-force filter over sorted tuples; `succ` of all-`0xFF` prefixes; an all-`0xFF` prefix
  (an `Int64` key of `i64::MAX`, whose encoding is eight `0xFF`) as `Excluded` lower bound gives
  the empty range and as `Included` upper bound gives `Unbounded`; `is_empty`.
- **Types** (`rizzdb-core`, exit 4): `admits` boundaries (±(10^p − 1), scale mismatch, the date
  and timestamp limits); `Display`/`parse_value` round trips; civil-date conversion against a
  table of known dates (leap years, 1970, 0001-01-01, 9999-12-31); `Value` order within each
  type equals numeric order; `from_physical(t, v.physical()) == v`.
- **Codec** (`rizzdb-log`): round trip and never-panic proptests extended with the new values,
  data types, composite keys and patches; rejection of every non-canonical form listed in
  "Data formats"; golden bytes for a patch record and for a `CreateTable` with a composite key
  of new types; the eshop stock-decrement size (exit 5).
- **Format gate:** a v2 manifest and a format 3 WAL segment (fixtures written by the test from
  the old magic and header) make `open` return `Unsupported`, and the directory listing is
  unchanged afterwards (exit 7).
- **Engine, per storage** (`crates/rizzdb-txn/tests/`, new `keys.rs` and `patch.rs`):
  - composite keys: insert/get/delete, `DuplicateKey`, key conflict between concurrent
    inserts of one composite key, prefix and full ranges, `PrimaryKeyChanged` on `update` and
    on `update_columns` naming a key column (exit 2);
  - `update_columns`: each merge-table cell; own-write overlay; conflict with a concurrent
    `update` and with a concurrent `update_columns` of another slot (row-level conflict); a
    patch after `ALTER TABLE … ADD` on a row stored in the old shape (the image carries the
    default); `SchemaChanged` for a patch from a snapshot before an `ADD`; `Unsupported` on the
    insert-only columnar authority;
  - the index rule (exit 6): with six indexes, a patch of an unindexed slot leaves every
    index's dirty length and `dirty_inserts` unchanged and lookups correct; a patch of an
    indexed slot moves the row's code;
  - a commit-stream subscription (index build handover) during a stream of patches builds an
    index equal to a fresh build.
- **Recovery** (`recovery_v2.rs`, `lsm_checkpoint_wal.rs`, `persisted_recovery.rs`):
  - a patch whose base is in a run (flushed before the patch), in the replayed memtable, and
    under an older shape;
  - a WAL with a patch of a missing row, and one whose `base_ts` names an older version of a
    live row (hand-built records): the row-level violation policy applies to each;
  - **loaded projection and index across patches the table also replays**: a persisted
    projection and a persisted bitmap index with `replay_from` below the table's, then patches
    (naming and not naming the projected/indexed slots) above both; after recovery both are
    loaded (not rebuilt) and equal to fresh builds;
  - a persisted bitmap index whose derived-only range holds patches (one naming its column,
    one not) loads and replays, equal to a rebuild;
  - a persisted projection whose derived-only range holds a patch is dropped at that record
    through `loaded::apply`'s failure path and rebuilt, with the reason
    `"replay error (record at T): patch in derived replay"` in the report, and records before
    the patch are not left applied anywhere.
- **Model differential** (`tests/model`, `crates/rizzdb-txn/tests/differential.rs`, exit 7):
  - the model gains a second table `lines(order_id Int64, line Int64, sku Text, qty Int64,
    price Decimal(12,2), day Date, at Timestamp)` keyed `(order_id, line)` beside `items`
    (keys in `-2..4`, negative ones included), and (code review of item 10) a third table
    `codes(code Text, day Date, n Int64)` keyed `(code, day)` (texts with NULs, shared prefixes,
    `ÿ` and U+10FFFF; dates before the epoch), so `Text` and `Date` key components are stored
    end to end on every storage;
  - operations `Insert`/`Update`/`Delete`/`GetByPk` on composite keys, `UpdateColumns { slots }`,
    `ScanPrefix { order_id }` (and a `Text` prefix of `codes`), ranges over one- and
    two-component bounds, included and excluded;
  - the model orders keys by `Vec<Value>` (its own definition, not `Key`), so the differential
    also tests the encoding's order;
  - queries with filters, `GROUP BY day`, `SUM(price)`, `MIN/MAX(at)`;
  - all three storages and `RIZZDB_LSM_TINY`.
- **Crash loop** (`crates/rizzdb-bench/src/crash.rs`): the workload gains a composite-key table
  with the new types and `update_columns` on both tables; the campaign of exit 7.
- **Query** (`rizzdb-query`): aggregate result types and `NumericOverflow` for `SUM(Decimal)`;
  `AVG(Decimal)` within the float tolerance of ADR-0010; build-time rejection of `SUM(Date)`
  and of a decimal literal at another scale; `Decimal(12, 2)` against `Decimal(14, 2)`
  accepted (`DataType::comparable`); leading-key-column pushdown on a composite key
  equals the residual plan (property test over random filters).
- **Column-primary** (`column_tables.rs`): a table with all three new types and a composite key;
  zone-map exclusion on a `Date` filter; column scans equal row reads.
- **check-disallowed** (exit 4): the dispatch check reports exactly the fixture lines marked
  `// VIOLATION:`: one per form (`Value::Decimal`, `DataType::Date`, `TypeKind::Timestamp`,
  `Self::Decimal` inside an `impl`, a glob import, a braced import `use DataType::{Date}`),
  and no line of a `#[cfg(test)]` module.
- **Work bound:** `update_columns` reports one read per call (`tests/work_bound.rs`).
- **Measurement:** the suite `reads` runs of exits 5, 6 and 8.

## Decisions

Taken by agent judgment under the P2 delegation; to be summarized in a P2 decision log row on
approval.

1. **One encoded `Key` everywhere** (ADR-0025), rather than `Vec<Value>` in memory and bytes in
   the LSM: one order by construction, byte hashing in the recent-change table.
2. **Text components are escaped and always terminated with `0x00 0x00`** (ADR-0025 decision 2),
   as toydb's keycode does; the single-column text key pays two bytes. The terminator's second
   byte must be below the escape's: a bare `0x00` terminator misorders `("a", n)` against
   `("a\0", m)` (the ADR has the example).
3. **`PartitionId` is deleted, not hidden** behind a private field: nothing reads it, and every
   validator's "partition is not 0" rule goes with it.
4. **`Decimal` is a scaled `i64`, precision ≤ 18** (ADR-0026), so the new types are physically
   `I64` and share FOR blocks, zone maps, kernels and the key encoding. Wider decimals wait for
   SQL (P3).
5. **Columns carry a logical `DataType`; `ColumnVec` stays physical**, instead of new
   `ColumnVec` variants: this is what makes the dispatch point single, enforced by a
   `check-disallowed` rule.
6. **Projections reject the new types** (ADR-0026 decision 6): they retire in Phase 25, and
   supporting them would touch five `rizzdb-column` modules for nothing.
7. **`update_columns` is explicit; `update` keeps logging `Put`** (ADR-0027 alternative 3).
8. **Storage keeps full versions; after-images are resolved before `apply`**, live in
   `prepare` and in replay from the base that row validation already reads (ADR-0027
   decision 2). `apply` stays infallible and free of I/O.
9. **The patch rule for bitmap indexes lands here, not in Phase 24.** The changed-slot list is
   in the mutation already, and the skip is one comparison; it closes P2 exit criterion 3's
   second half for patch writes (the e-shop's only product writes after this phase). Phase 24
   keeps the general rule (full-row updates, by value comparison).
10. **Loaded representations get the resolved images; a loaded projection is rebuilt only at
    a patch without one** (a derived-only record), through `loaded::apply`'s existing failure
    path (review findings 1 and 2). A projection needs unchanged slots that the record does
    not carry, and the table version at `ts` may already be compacted away; bitmap indexes
    need no base. The writer fails at the record itself, so streaming replay needs no
    lookahead.
11. **One format generation gated by the manifest magic**, plus WAL segment format 4 so a
    stray segment is refused on its own. Runs and block formats are not versioned separately:
    only a v3 manifest names them.
12. **The planner pushes down only the leading key column.** It covers the e-shop's prefix
    reads (lines of an order) through `scan_range`, and the general rule belongs to P3's
    planner.
13. **Measurement as in Phase 21:** three gateway runs pre and post, deterministic counters for
    the gains (mutation size, WAL bytes per commit, dirty inserts), no-regression gates for
    latencies. Item 0 adds the counters before the pre runs, so the WAL-bytes criterion
    compares like with like.
14. **The e-shop adopts the types** (prices and amounts `Decimal(14, 2)` in units of cents,
    `created`/`updated` `Timestamp`, `day` `Date`). The analytics checksums stay comparable
    because a decimal's units are the old cents.
15. **`Value::data_type()` is removed; `Value::kind()` replaces it** (draft open question 1,
    review finding 8). A decimal value cannot know its column's precision, so any
    `data_type()` answer for it would be a guess that a comparison could mistake for the
    column's type. With `kind()` the compiler finds every call site (eleven, listed in the
    change table), and each becomes either `DataType::admits` (a check) or a kind comparison.
16. **`Key` is an `Arc<[u8]>`, not an inline small-key representation** (review finding 13).
    A commit encodes one key per write in `prepare` (outside the section) and shares it by
    reference count with the recent-change table, `Prev::key` and the key maps; an allocation
    and free cost tens of nanoseconds against the ≈ 57 µs LSM commit p50 of the `latency`
    run (Phase 19's regression check), well inside exit 8's 1.1 × gate even for a 100-write
    transaction. Today's `Value` keys allocate nothing for `Int64` but clone `Arc<str>` for
    text, so the change is small either way. **Alternative recorded:** an inline
    representation for keys of up to 22 bytes (an enum of `[u8; 22]` plus length, or the
    heap `Arc`) avoids the allocation for every `Int64` and two-integer key; it is a local
    change behind `Key`'s API, to be taken if exit 8's commit p50 or a profile shows the
    allocation.
17. **`Patch` carries `base_ts`** (review finding 3; ADR-0027 decision 2): replay checks that
    it read the version the patch was computed from, at 8 bytes per patch.
18. **Loss reports need no gate** (draft open question 3, review finding 9): `encode_report`
    (`rizzdb-log/src/recovery.rs:887`) writes the report magic, `first_lost`, `last_lost`,
    `records_lost` and two strings (a record description and a rule), no record bytes and no
    row ids; nothing in it changes format.

## Open questions

None. The draft's three were settled in the review round: 1 by decision 15, 2 by the table in
["WAL bytes per commit"](#wal-bytes-per-commit) (the target kept), 3 by decision 18.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-22/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately
and listed in the item's notes; one that grows past it is split again and the split recorded in
the implementation notes.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Counters: `Engine::wal_appended_bytes`, index `dirty_inserts` and `Engine::index_dirty_inserts`; eshop report lines; runs `p22-pre-1..3` | Full DoD; the two report lines in a developer-VM run; pre runs in the bucket | Phase 21 closed | Implemented (pre runs `p22-pre-1..3` at `978a74b`: WAL bytes/commit median 587, facet dirty inserts 3 887 per index, 368 ops/s) | `978a74b` |
| 1 | Format generation first, so old databases are refused before any format changes: `MANIFEST_V3_MAGIC`, `SEGMENT_FORMAT = 4`, payload `FORMAT_VERSION = 3`, refusal of v2 manifests and format 3 segments with `Unsupported`; fixtures | Format-gate tests; nothing deleted on refusal; full DoD | 0 | Implemented | `0079a97` |
| 2 | `RowId { sequence }`, `RowId::new(s)`, `PartitionId` deleted; 8-byte row id in the codec; partition rules removed from `meta.rs`, `state.rs`, `components.rs`, `segment.rs`, `file.rs`, `log.rs`; every crate and test adapted, `checkpoint/v2_tests.rs` included (mechanical) | Exit 3 (`rg`); golden bytes updated; full DoD | 1 | Implemented | `5b48b79` |
| 3 | `types.rs` (`Decimal`, `Date`, `TimestampMicros`, `DataType` variants, `DataType::decimal`, `PhysicalType`, `Physical`, `TypeKind`, `admits`, `comparable`, `of_literal`, predicates, `sum_type`/`avg_type`/`sum_finish`/`avg_finish`, parse/display); `Value` variants, constructors, `kind`, `same_type`; `Error::InvalidValue`; `Value::data_type()` deleted and its eleven call sites switched; **codec**: value tags 6–8 in `put_value`/`get_value`/`skip_value`/`value_len`, `put_data_type`/`get_data_type` with every caller of the change table, `p0_type_tag` for projection files. **Temporary arms** for the new variants in every other exhaustive match (`colblock.rs`, `run.rs`, `rizzdb-lsm/src/key.rs`, `rizzdb-column` `segment.rs`/`view.rs`/`file.rs`/`delta.rs`/`log.rs`, `index.rs`, `batch.rs`, `plan.rs`): `unreachable!("phase-22/5: …")`, made unreachable by a gate: `TableDef::validate` and `evolve` refuse columns of the new types (`InvalidSchema`) until item 5b removes it. Size: ≈ 450 non-mechanical lines (types ≈ 250, codec ≈ 100, call sites ≈ 100) plus the temporary arms | Type unit and property tests; codec proptests and goldens with the new tags; the gate test; full DoD | 2 | Implemented | `932fcf7` |
| 4 | `Column { data_type }` with `Column::new` (P0 only, documented) and `Column::typed` (non-test literals replaced, mechanical); `push`/`get`/`empty` through `physical`/`from_physical` | Batch tests on every type; full DoD | 3 | Implemented | `da8b792` |
| 5a | New types through storage: `colblock` physical encodings and zone maps, `run.rs`, key encoding of `I64` types, bitmap index types (`is_index_type`, index file data types); projections reject; the storage crates' temporary arms replaced | Column-primary new-type tests; index tests on a `Date` and a `Decimal` column; projection rejection test | 4 | Implemented (schema gate removed here, note 22) | `ed957af` |
| 5b | New types through queries and the sweep: binding (`BoundExpr::data_type` with `of_literal`, `comparable` at `query.rs:446`, `kind` at `:352`/`:432`), kernels (`SUM`/`AVG` through `sum_finish`/`avg_finish`, `MIN`/`MAX`, `SUM(Date)` rejected); the remaining temporary arms replaced; the schema gate removed; the dispatch check in `check-disallowed.sh` with its fixture (every form, braced imports included) | Query tests of the test plan; dispatch check fires on the fixture and passes on the tree; exit 4 | 5a | Implemented | `f372cbe` |
| 6 | `Key` in `rizzdb-core/src/key.rs` over key-column types (`Key::encode_typed(&[DataType], &[Value])`, `of_values`, `decode_typed`, `succ`, display); a new range type over `Key` in `range.rs` under the temporary name `EncodedKeyRange` (`from_typed_values(&[DataType], ..)`, `prefix_typed`), beside today's `KeyRange`, whose callers are untouched; not yet wired | Key proptests (exit 1 order property); range tests including the all-`0xFF` cases | 3 | Implemented | `36935ae` |
| 7a | Composite `TableDef::primary_key: Vec<ColumnId>`, `TableDefInput`, `validate`, `evolve`, `is_key_column`, `key_types()`, `key_of -> Key`; the `TableDef` wrappers `Key::encode(def, ..)`, `Key::decode(def)`, `EncodedKeyRange::from_values(def, ..)` / `prefix(def, ..)`; `put_table_def`/`get_table_def`; a shim `TableDef::key_value(&Row) -> &Value` (asserts a one-column key) for callers not yet on `Key` | Schema tests; codec golden for a composite `CreateTable`; full DoD | 3, 6 | Implemented (composite keys gated in the engine until 7d, note 30) | `3fcb52b` |
| 7b1 | `Key` in the write path: `WriteOp::Delete(Key, _)`, `Prepared.keys`, `ConflictTable` and its tests, `ConflictTarget::Key(Key)`, `Prev::key`, recovery `RowLookup::key_taken(&Key)` and `OwnedPrev::key` | Conflict-table unit tests on `Key`; engine tests unchanged | 7a | Implemented (note 38) | `2ce1d11` |
| 7b2 | `Key` in the read path: `TableReader::get_by_key`/`key_owner(&Key)`, `key_range(&EncodedKeyRange)`, `KeysChunk::resume` and the key cursor on `Key` (`chunked.rs`), reference and columnar key maps and `key_chunk` resumes | Engine and read-cursor tests unchanged and green on reference storage | 7b1 | Implemented (note 39) | `4e806bb` |
| 7c | LSM key tree on `Key` bytes: apply, `key_owner`, `get_by_key`, `key_range` byte bounds and byte cursor resume; `encode_pk`/`decode_pk` deleted | Exit 1 (`rg`); LSM-vs-reference harness; key range test; `RIZZDB_LSM_TINY` | 7b2 | Implemented (note 40) | `86718e6` |
| 7d | Public API: the old `KeyRange` deleted and `EncodedKeyRange` renamed `KeyRange`; `Txn::get_by_pk(t, &[Value])`, `scan_range` on `KeyRange::from_values`/`prefix`, `Reader::scan_range`, planner (`tighter` on the leading column, `pk_range -> Result<Option<KeyRange>>`, point read only for one-column keys); the `key_value` shim deleted; tests, bench and model call sites adapted (mechanical) | Composite-key engine tests on all storages (exit 2); pushdown property test | 7c | Implemented (note 41) | `e8752a4` |
| 8a | `MutationOp::Patch { base_ts, slots }` in `record.rs`, codec (tag 2), `validate_meta` patch rules, `DurableState` patch application; `validate_commit_rows` patch and `base_ts` rules with `mutation_at` keys from `OwnedPrev`, and `ResolvedRows`; `OwnedPrev::{ts, row}`; **`EngineReplay::live` through `multi_get`** (fills `ts` and `row`); `ReplayTarget::validate`/`apply` on `ResolvedRows` for every target (`EngineReplay`, `FullStateTarget`, test targets) | Codec proptests and patch golden; `state.rs` and recovery unit tests (missing row, wrong `base_ts`, resolved images); full DoD | 1, 7b1 | Implemented (note 43) | `71fea0a` |
| 8b1 | `Applied::row` (and `changed()`, always `None` yet): every `ApplySink::apply` and synchronous writer on `a.row`; `Pending::images`; the replay's table apply builds `Applied` from `ResolvedRows.images`; `Published` in subscriptions and handover; `loaded::apply`, `apply_commit(record, images)` and `replay_exact(record, images)` receive the images, and both writers return `Err("patch in derived replay")` for a patch without an image (so a loaded representation is rebuilt until items 9 and 8c) | Full DoD unchanged; handover tests unchanged | 8a | Implemented (note 44) | `9c4e456` |
| 8b2 | `Txn::update_columns`, `WriteOp::Patch` and the merge table, `overlaid_with_prev` with the version's timestamp, `prepare` encoding of patches into `images` | `patch.rs` engine tests (all storages); **reopen after patches per storage** (patches in the WAL only, then after a checkpoint, then with the base in a run): rows equal before and after; handover-during-patches test; exit 5 size test | 8b1 | Implemented (note 45) | `727b396` |
| 9 | Index writer patch rule in `apply_mutation` and `replay_exact` (a patch without an image is applied from the record, no longer an `Err`) | Exit 6 unit tests; index differential unchanged | 8b2, 0 | Implemented (note 46) | `5a4c748` |
| 8c | Loaded representations across patches: a loaded index replays derived-only patches (item 9's rule), a loaded projection is dropped and rebuilt at the first derived-only patch with its reason in the report | Recovery tests of the test plan (loaded and derived-only cases) | 9 | Implemented (note 47) | `582acf9` |
| 8d | Crash-loop driver with patches, composite keys and the new types | Crash-loop campaign (exit 7) | 8c, 7d, 5b | Implemented (note 49; campaign local, 1 200 runs) | `ed02910` |
| 10 | Model: `lines` table with composite key and new types, `UpdateColumns`, `ScanPrefix`, two-component `ScanRange`, new-type queries; `EngineTarget` operations | Model differential on three storages and `RIZZDB_LSM_TINY` (exit 7) | 5b, 7d, 8c | Implemented (note 51) | `213074c` |
| 11 | E-shop: `order_lines` keyed `(order_id, line)` (no `id`), `update_columns` in checkout and price_stock, `Decimal`/`Timestamp`/`Date` columns through `DataType::decimal` etc., `EMULATIONS` updated, analytics CSV in cents and day numbers, checksum by units | Exit 5 (`EMULATIONS`); `check_stock` passes; analytics checksums equal a pre-phase run on the developer VM at a small size | 5b, 7d, 8b2, 9 | Implemented (note 52) | `cd230b9` |
| 12 | Measurement: runs `p22-post-1..3`; `docs/archive/experiments/phase-22-results.md` | Exits 5, 6 and 8 met, or the miss recorded and taken back to design | 8d, 10, 11 | Implemented (notes 54–55; exits 5, 6 met; four exit 8 rows missed) | `0f3a190`, `b290c0a`, `6cf1b33` |

The table is in dependency order (item 9 before 8c, because loaded indexes replay patches
without images). Items 4–5b (types through storage and queries) and 6–7d (keys) are
independent once item 3 has landed. Size estimates (non-mechanical lines): 3 about 450; 7b1
and 7b2 about 300–400 each; 8a about 400 (record, rules, `live`, the targets); 8b1 about 350
(signatures, `a.row` at every writer, images through replay); 8b2 about 400; 5a and 5b about
300–400 each. Mechanical renames (items 2, 4, 7d) and item 3's temporary arms are counted
separately and listed in the item's notes.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

- **Item 0.** `Engine::wal_appended_bytes` reads the shared counter behind
  `Durable::appended_counter` (lock-free, no commit section). `dirty_inserts` lives on
  `IndexShared`, so it counts since the index was registered or the engine opened, across
  rebuilds, and includes rows entering D during a handover's catch-up; the eshop report takes
  the difference over the measured window, so only the window's inserts are reported.
  `wal bytes/commit` divides the window's WAL bytes by the window's committing workload
  transactions (`Done` or `Retried`, the same count as `commits/s`); a commit straddling a
  window edge can be counted on one side only, as for `bytes written/commit`.
  `scripts/bench/gce-startup.sh` is unchanged: suite `reads` already runs `eshop`, and the
  new lines appear in its log. Developer VM, `eshop --products 5000 --seconds 5`:
  `wal bytes/commit: 501` and `facet dirty inserts (…): [402, 402, 402, 402, 402, 402]`
  (pre estimate ≈ 544; the six facets are equal because every product write is a whole-row
  `Put`). The pre runs `p22-pre-1..3` are taken at `978a74b`.
- **Item 1.** (1) Manifest format 3 keeps format 2's layout under the new magic: the type
  stays `ManifestV2` (the layout's name) and `MANIFEST_V2_MAGIC` stays as the refused magic.
  A CRC-valid format 2 manifest decodes as `Unsupported(MANIFEST_V2_UNSUPPORTED)` and is
  refused like a v1 manifest (open: `Unsupported` naming it; create: `DatabaseExists`). (2)
  The payload format before Phase 22 is `codec::PAYLOAD_FORMAT_2` (written only by fixtures,
  refused by `decode_record`); segment format 3 is `wal::FORMAT_3`, recognized and refused
  with `FORMAT_3_UNSUPPORTED` when it must be read, skipped unread when covered, and a format
  3 segment after a format 4 one is `WalCorrupted`, as any older format is. (3) Local
  adjustment: recovery's `replay_bytes` (`rizzdb-log/src/recovery.rs`), which already refused a
  format 1 segment before replay, now refuses format 2 and 3 segments there too (shared
  helper `wal::old_format_unsupported`). Without it the pre-replay lease extension writes a
  manifest before `WalReader` refuses the segment, and the directory listing changes (found
  by the format-gate test, `databases_before_phase_22_are_refused` in
  `crates/rizzdb-txn/tests/recovery_v2.rs`).
- **Item 2.** (4) The tests of the deleted "partition is not 0" rules are deleted with them
  (`state.rs`: two cases; `components.rs`: one; `segment.rs`: `builder_refuses_another_partition`
  and the probes of other partitions, replaced by a probe at `u64::MAX`; `view.rs`: a fetch
  of another partition). `RowId`'s `Debug` is `RowId(5)` (was `RowId(0:5)`; expected messages
  updated). (5) The decoders' count lower bounds and size constants follow the 8-byte row id
  (mutation 13 bytes, checkpointed row 17, `MIN_ROW_LEN` 20, the table-file writer's buffer
  estimate). (6) The encoded sizes moved the async crash-loop pins (debug-build searches,
  `crates/rizzdb-bench/tests/crash_loop.rs`): reference 3 → 24, reference preallocated 18 → 1,
  LSM 5 → 9 (which now tears a group, so the pin asserts `torn: true`), LSM preallocated
  33 → 18. `SEED_LSM` and the other crash-loop seeds still cover their paths.
- **Item 3.** (7) `DataType` moved from `schema.rs` to `types.rs` and is re-exported from
  `schema` and the crate root, so its paths are unchanged. (8) Added beside the spec's API, all
  in `types.rs`: `Decimal::new`; `Date::{MIN, MAX, from_days, from_ymd, days, ymd, parse}`;
  `TimestampMicros::{MIN, MAX, from_micros, micros, parse}`; `Value::date_days`;
  `DataType::is_valid`; `MAX_DECIMAL_PRECISION`; in the codec `DECIMAL_TYPE_TAG`. (9) Text
  forms: `Decimal::parse` never rounds (more fraction digits than the scale is an error),
  accepts `.5` and a sign, rejects `1.`; a timestamp displays its fraction (6 digits) only
  when it is not zero and parses 1 to 6 fraction digits. `sum_finish` of a type without an
  integer sum is `InvalidQuery` (defensive; the binder never asks). `p0_type_tag` panics for
  a non-P0 type (projections refuse them). (10) Call sites of the deleted `Value::data_type()`:
  the literal's binding type at `query.rs:533` uses `DataType::of_literal` now (nothing else
  could replace it); `comparable` and the `kind` checks at `query.rs:352`/`:432`/`:446` stay
  for item 5b, which is a no-op for P0 types. `colblock.rs:232` compares `Value::kind()` with
  the column's `kind()`. (11) The schema gate: `TableDef::validate` refuses a column of a
  non-P0 type and `evolve` an `ADD` of one (`InvalidSchema` "… not supported yet (Phase 22
  item 5b)"); `check_row` and `ADD` defaults check values with `DataType::admits`. (12) The
  index file's data type is read field by field (the tag, and precision and scale after
  `DECIMAL_TYPE_TAG`); `FIXED_LEN` counts the one-byte minimum. The index-file tests' crafted
  one-byte tags use `p0_type_tag`. (13) Temporary arms (20, all
  `unreachable!("phase-22/5: Decimal, Date and Timestamp columns are refused by the schema
  gate")`): `rizzdb-core` `batch.rs` (`Column::empty`, `with_capacity`); `rizzdb-column`
  `segment.rs` (3, one in a test), `view.rs` (2, one in a test), `file.rs`, `log.rs`,
  `delta.rs` (a test); `rizzdb-lsm` `colblock.rs` (5), `colblock/tests.rs`, `key.rs` (2),
  `run.rs`; and `rizzdb-query` `plan.rs` (a literal's text), which the review of items 1–3
  replaced permanently (M1, note 14), so 19 remain. `index.rs` needed none (its value
  matches have catch-all arms). Size: above the ≈ 450 estimate — `types.rs` is ≈ 750 lines
  without its tests (about a third doc comments), the codec ≈ 110, call sites and the gate ≈
  60, plus the arms. Not split: `types.rs` is one new file holding the spec's API, and a split
  would land part of it unused.
- **Review of items 1–3.** (14) A plan's literals render through `Value::literal_text`
  (`types.rs`): the P0 forms as before, `decimal'12.50'`, `date'2024-10-04'`,
  `timestamp'…'`; literal-only filters of the new types (no column, so the schema gate does
  not apply) bind, explain and execute. (15) `Txn::get_by_pk` returns `TypeMismatch` (naming
  the key column) for a key its column's type does not admit, NULL included, before any
  storage sees it (the LSM's `encode_pk` panicked on one, the new types and the older
  `Float64`/NULL cases alike). The other key-taking paths are safe: `insert` checks the row
  first, `update`/`delete` take a `RowId`, `multi_get` takes `RowId`s, recovery's
  `key_owner` gets keys of validated rows, and `scan_range` already validates its bounds.
  (16) `TableDef::validate` and `evolve` (`ADD`) check `DataType::is_valid` before the gate,
  so the check stays when item 5b removes the gate. (17) For item 5a: the column block's
  row check (`colblock.rs`, `ColumnBlockBuilder::push`) compares `TypeKind`, which ignores a
  decimal's scale; item 5a replaces it with `DataType::admits`. (18) `p0_type_from_tag` is
  used by the projection file's S5 check (`rizzdb-column/src/file.rs`), which compares the
  decoded type with the catalog's, as the change table says. (19) `legacy_database` also
  recognizes a format 2 or 3 segment holding data, so a directory without a manifest gets the
  older-database `Unsupported`; `segment_holds_data` counts a CRC-valid frame of an older
  payload format as data (since item 1 a format 2 segment's frames no longer decoded, so
  such a segment had stopped counting as data at all). (20) CI runs the crash-loop tests in
  debug builds (`cargo nextest run --workspace`, plain and with `RIZZDB_LSM_TINY=1` and
  `RIZZDB_STORAGE=column`), the profile the pins were searched in; the pinned tests pass under
  all three.
- **Item 4.** (21) `Column::push` dispatches on `Value::physical`, but text and JSON push the
  value's own `Arc` (a `Physical::Text` borrow would copy the string), and `get` builds
  `Int64`/`Float64`/`Bool` slots with `Value::from_physical` and clones the column's `Arc`
  for text and JSON for the same reason. Debug builds check `DataType::admits` in `push` (a
  value of another scale or kind of the same physical type); release builds panic for another
  physical type (a `Value` of another type of the same physical type is no longer caught
  there). Column equality compares the logical type; `push_from` debug-asserts equal types.
  The non-test struct literals were 7 (the spec's ≈ 78 counted test code): five `Dict`
  columns now `Column::typed(DataType::Text, …)`, and `exec.rs`'s `int_column`/`float_column`
  (counts and float results, P0 by construction) `Column::new`. The batch test kinds gain
  `Decimal(12, 2)`, `Date` and `Timestamp`, so the gather and data-type properties cover
  them.
- **Item 5a.** (22) **Deviation: the schema gate is removed in item 5a, not 5b.** The item's
  acceptance tests (indexes on `Date` and `Decimal` columns, the projection rejection, the
  new types through the column-primary storage) need tables with such columns, and after item
  5a no `phase-22/5` arm is left (all 19 of note 13 are storage or `batch.rs` arms). The
  query layer between 5a and 5b handled the new types correctly or rejected them at bind:
  comparisons and `MIN`/`MAX`/`GROUP BY`/`ORDER BY` go through `Value` order, and `SUM`/`AVG`
  of a decimal and a comparison with a literal of another precision were `InvalidQuery` under
  the P0 rules. The `DataType::is_valid` checks stay. (23) With the gate, the single-column
  key rule of `TableDef::validate` now accepts `DataType::is_key_type` (ahead of item 7a's
  composite rule, which keeps it), so `Date`, `Decimal` and `Timestamp` keys reach
  `encode_pk`; `IndexDef::validate` uses `is_index_type`; `ProjectionDef::validate` refuses a
  column that is not `is_projectable` (`InvalidSchema` "projection column of a type
  projections do not support"). (24) Added to `types.rs`: `Value::try_from_physical(t, p) ->
  Option<Value>`, the storage decoders' checked counterpart of `from_physical` (wrong
  physical type, a decimal beyond its precision, a date or timestamp out of range: `None`).
  The column block checks every integer of an `I64` slot whose type is not `Int64` with it
  (C9 "… is not a …", also when the slot is checked without keeping its values, so `value()`
  stays infallible), zone values of such slots (C11), and `decode_pk`. The builder's row
  check is `DataType::admits` (note 17 resolved). (25) `rizzdb-column` is not only the
  projection crate: every LSM table's memtable is a `DeltaWriter` over an empty `Segment` of
  the table's types (`lsm.rs` `SchemaSnapshot::segment`), so the segment builder, delta log
  and view dispatch on the physical type and take the new types; projection files stay P0
  (`p0_type_from_tag`). (26) Tests: `colblock/tests.rs` (the block properties over the new
  types, the builder's `admits` check, C9 on reread with a narrower decimal or as dates),
  `key.rs` (order property over the new key types, out-of-range keys), `types.rs`
  (`try_from_physical`), `schema.rs`; engine tests `new_types_through_every_storage`
  (`column_tables.rs`: a `Date` key, a decimal and a timestamp column on reference, LSM and
  column-primary tables, through runs, a checkpoint and a reopen, a key range and a `Date`
  column filter), `indexes_on_date_and_decimal_columns` (`index.rs`, across a checkpoint and
  a reopen) and `projections_reject_the_new_types` (`projection.rs`). No format or WAL size
  changed, so the crash-loop pins did not move.
- **Item 5b.** (27) Binding: comparisons need `DataType::comparable`, the boolean checks
  compare `TypeKind::Bool`, `ORDER BY` needs `is_orderable`, and `bind_agg` takes the result
  types from `sum_type`/`avg_type` (`SUM`/`AVG` of `Date`, `Timestamp`, `Bool`, `Text`,
  `Json` are `InvalidQuery`) and `MIN`/`MAX` from `is_orderable`. Kernels: `SUM` and `AVG` of
  an `I64` input finish through `sum_finish`/`avg_finish` (identical results for `Int64`);
  the typed `column op literal` kernel compares the integers of every `I64` column (it fell
  back to `Value` comparison for the new types). The reference evaluator (`tests/model`) sums
  decimals' units and averages them the ADR's way, independently of the kernels, so the query
  tests compare every access path against it; item 10 extends the model further. (28) The
  dispatch check (`scripts/check-disallowed.sh`, fixture `tests/fixtures/dispatch/types.rs`):
  code only (a `//` comment is stripped before matching); a braced import over several lines
  is followed to its closing brace (rustfmt splits long imports), and reported at the line
  naming the variant; the codec's six tag functions are skipped by name (brace depth), and
  the fixture holds a `put_value` to prove it. Test code is exempt as in the slot check. On
  the tree it reports nothing; `rg 'phase-22/5' crates` finds nothing.
- **Item 6.** (29) `Key::encode_typed` names a component's **position** in its errors
  (`ColumnId::new(i)` for component `i`); the `TableDef` wrappers of item 7a map it to the key
  column. Added beside the spec's API: `Key::of_values(types, values)` takes an iterator of
  value references (the unchecked form, `debug_assert`s only); `Key::succ` returns `None` for
  all-`0xFF` and empty bytes; `display_typed` writes one value bare and several in
  parentheses, each as `Value::literal_text` (`('a', decimal'2.50', 7)`), and `key <hex>`
  for bytes that do not decode; `Debug` is `Key(<hex>)`. `decode_typed` requires the whole
  key to decode (no trailing bytes) and is canonical: a text `0x00` followed by anything but
  `0x00` or `0xFF` is refused, so whatever decodes re-encodes to the same bytes (tested on
  arbitrary bytes). `EncodedKeyRange::from_typed_values` with an all-`0xFF` excluded lower
  prefix (the empty range) still checks the upper bound's values. The key strategies are
  shared with the range tests (`key::tests`, `pub(crate)`).
- **Item 7a.** (30) **Deviation: a temporary gate for composite keys.** `TableDef::validate`
  accepts composite keys, but until item 7d the engine's key paths read one key value
  (through the shims), so `TableDef::check_engine_key` returns `Unsupported` ("composite
  primary keys are not supported yet (Phase 22 item 7d)") for a key of more than one column.
  `create_table` checks it after `validate` (test in `create_table_rules`), and so do the
  replay validation of a `CreateTable` record (`meta.rs`) and the checkpointed-state decoder
  (`state.rs`), so a crafted or later-format file cannot reach a shim's assertion. Item 7d
  deletes the gate. (31) Shims beside the spec's `key_value`: `TableDef::key_column()`
  (the one key column, asserting a one-column key) replaces the `def.primary_key` reads as a
  `ColumnId` in `txn.rs`, `lsm.rs`, `plan.rs`, `meta.rs`, `state.rs` and today's
  `KeyRange::validate`; every caller of the old `key_of(&Row) -> &Value` (in `rizzdb-log`
  `state.rs`/`recovery.rs`, `rizzdb-txn` `txn.rs`/`reference.rs`/`columnar.rs`/`lsm.rs`/
  `catalog.rs`/`recovery.rs`/`testing.rs`, and `tests/model`) calls `key_value`, and
  `key_of` returns the `Key` (`Key::of_row`, which encodes the key slots without building a
  types list). Mechanical: `primary_key: vec![…]` in every `TableDef`/`TableDefInput` literal
  (64 files, tests, bench and model). `evolve` refuses the drop of any key column ("a
  primary key column cannot be dropped"); `validate` adds "primary key has no columns",
  "… more than 16 columns", "duplicate primary key column" and "primary key column is
  dropped". Codec: `key_count: u8`, then the ids; a count of 0 or above 16 is the decode
  error "primary key of N columns (1 to 16)" (golden `composite_key_create_table_golden_bytes`;
  the one-column golden gains the count byte). Each `CreateTable` record and checkpointed table
  grows by one byte; the async crash-loop pins (debug builds, as CI) still pass unchanged, so
  no re-search was needed.
- **Review of items 4–5b.** (32) Binding still accepts a decimal literal of the column's scale
  beyond its precision (comparison ignores precision, decision of item 5b), so the planner,
  not the binder, decides: `usable_conjuncts(def, filter)` drops a conjunct whose literal
  `def.columns[c].data_type.admits(v)` refuses, and the conjunct stays in the residual filter,
  where the typed kernel compares integers of any size. Such a filter therefore never uses a
  point read, key range, index or pushdown (forcing the index path is
  `AccessPathUnavailable` when no other conjunct is usable). The zone-map assertion uses
  `Engine::lsm_stats().column_values_skipped`. (33) The dispatch check now exempts test items
  the way the probe check does (an item under `#[cfg(test)]` / `#[cfg(all(test, …))]` at any
  indentation, to its closing brace) instead of "to the end of the file"; the tree still
  reports nothing. A brace in a string or char literal of a test item would shift the end of
  the exemption (no such item exists); left as a documented limit. (34) `avg_finish` divides
  the once-converted sum by `count` (or `count × 10^s`, computed in `u128` and converted)
  once; for `Int64` the result is unchanged, and `new_type_queries_on_every_path` pins the
  decimal formula.
- **Review of items 6–7a.** (35) The test-item exemption of the probe and dispatch checks is
  one set of awk rules (`test_items` in `check-disallowed.sh`): an item under `#[cfg(test)]` /
  `#[cfg(all(test, …))]` (the word `test`) with a brace is exempt to its closing brace; one
  ending in `;` or `,` (a field, a match arm, a `use`), also inline after the attribute, is
  exempt for that line only; one whose brace follows later (a multi-line signature) is exempt
  up to its first brace and then by depth. The slot check keeps its own rule ("an inline test
  module to the end of the file"), which only matters for `.values()[` reads in `rizzdb-txn` and
  `rizzdb-query` and reports nothing on the tree. (36) Gate tests in `state.rs` for both
  decoded-definition paths; the model applies `check_engine_key` too, so model and engine agree
  until item 7d deletes the gate. (37) Payload format 3 (item 1) gained the key-count byte of
  `CreateTable` in item 7a without a version bump. Only development builds between the two
  commits wrote the older layout (no released or benchmarked database: the `p22-pre` runs use
  pre-phase binaries and fresh directories); such a WAL decodes its `CreateTable` with a
  shifted key and fails validation or decoding rather than misreading data. Accepted, not
  bumped (decision D2: one format generation per phase).
- **Item 7b1.** (38) `ConflictTarget::Key`, the recent-change table, `WriteOp::Delete`,
  `Prepared.keys`, `Prev::key`, `OwnedPrev::key` and `RowLookup::key_taken` hold `Key`s;
  `prepare` encodes each write's key once (`TableDef::key_of`) and the recent-change table,
  the prevs and the conflict check share it. Also on `Key` here, because they are the row
  lookups of `validate_commit_rows`: `DurableState`'s key index (`TableState::row_by_key(&Key)`;
  the unvalidated rows of a checkpoint source are indexed only if their key slots encode). A
  third shim until item 7d, `TableDef::key_value_of(&Key) -> Value` (decodes a one-column
  key), serves the readers still on `Value` until items 7b2–7c: the replay's `key_taken`
  (`key_owner`), the debug cross-check's `TableProbe::key_changed_after`, and the LSM apply's
  key-tree delete (`encode_pk` of the decoded value). The "primary key changed (was …)"
  violation names the old key through `Key::display` (`was 0`, was `Int64(0)`). The model
  keeps ordering keys by value and reports `ConflictTarget::Key` encoded.
- **Item 7b2.** (39) `TableReader::get_by_key`/`key_owner(&Key)`,
  `key_range(&EncodedKeyRange)`, `TableProbe::key_changed_after(&Key)`, `KeysChunk::resume:
  Option<Key>`, the key cursor and `ChunkSource::key_chunk(.., after: Option<&Key>)`; the
  reference and columnar key maps are `BTreeMap<Key, …>`, so their key chunks resume after the
  last key's bytes. `Txn` encodes once at its entry points: `get_by_pk` (after its `admits`
  check, so a NULL key stays `TypeMismatch`), `insert`'s uniqueness probe (`key_of`), and
  `scan_range`, which validates today's `KeyRange` and converts it with
  `EncodedKeyRange::from_values` (one-component full-length bounds, so no successor appears).
  The LSM table keeps its `encode_pk` key tree until item 7c behind two private bridges in
  `lsm.rs`, `tree_key` (a `Key` to tree bytes through `key_value_of`) and `key_of_tree` (tree
  bytes to a `Key`, for resumes), valid for one-column keys and full-length bounds only; its
  missing-row corruption message names the key with `Key::display`. The shim
  `key_value_of` is no longer used by `Txn` or replay.
- **Item 7c.** (40) The LSM key tree stores `Key` bytes: `apply` appends `key_of(row)` for an
  insert and `prev.key` for a delete, `key_owner`/`get_by_key` look up `key.as_bytes()`, and a
  key range's bounds and the cursor's resume are the encoded keys' bytes as they are (no
  successor or decoding: `KeyRange` bounds are already tree bounds). A resume key that does
  not decode as a key of the table stays `StorageCorrupted` (checked once per chunk with
  `Key::decode`). `encode_pk`/`decode_pk` and their tests are deleted (`rizzdb-lsm/src/key.rs`
  keeps `row_key`, `row_sequence`, `entry_cmp`; the order and range properties are `Key`'s
  tests in `rizzdb-core`), and so is the `key_value_of` shim. New test
  `text_keys_with_nuls_order_by_value_in_the_key_tree` (`lsm/tests.rs`: text keys with NULs and
  shared prefixes across a memtable and a run, a delete, chunked key ranges against the
  reference table). **Format:** `Int64`, `Bool` and the `I64` types encode as before; a text
  key gains its escapes and terminator. No format bump: runs are reachable only through a v3
  manifest (decision 11), the generation item 1 introduced for the whole phase, and no
  released database or committed fixture holds v3 runs. Only an LSM database with text keys
  written by a development build between items 1 and 7c would hold old-style key-tree keys,
  which its new reads would miss or report as corrupt (as note 37 for the catalog). WAL bytes
  are unchanged (only run files of text-keyed LSM tables grow), and the crash-loop pins pass.
- **Item 7d.** (41) The old `KeyRange` (value bounds, `validate`) is deleted and
  `EncodedKeyRange` renamed `KeyRange`; its bounds are checked when it is built
  (`from_values`/`prefix`: `TypeMismatch`, `NullViolation`, `ArityMismatch`), so
  `Txn::scan_range` takes a range of the table's encoded keys as it is, filters the overlay with
  `contains(&key_of(row))` and orders by the encoded key. `Txn::get_by_pk(t, &[Value])` and
  `Reader::get_by_pk` encode with `Key::encode` (a NULL key is now `NullViolation`, was
  `TypeMismatch`; `get_by_pk_rejects_keys_of_another_type` adds it and the arity errors).
  Every key comparison in `Txn` (own-write uniqueness, the overlay of `get_by_pk`, "the key must
  not change") compares encoded keys. Deleted with the shims: `TableDef::key_value`,
  `key_column`, and the gate `check_engine_key` with its callers (`create_table`, `validate_meta`,
  the checkpoint decoder, the model) and its tests, which now check that a composite
  `CreateTable` validates and a checkpointed composite table decodes with its key index.
  `mutation_at` names a key by its columns' values (one bare, several in parentheses).
  Planner: `pk_range` tightens the conjuncts on the leading key column and returns
  `Result<Option<Scan>>`; `Scan::RowRange { range, lower, upper }` keeps the value bounds for
  `explain` (unchanged text); `row_scan` and `Plan::on_rows` return `Result`; the point read
  needs a one-column key. The model keeps its own key order (`key_values`, the tuple of key
  slots) and decides range membership on the encoded key; `rizzdb_model::history::value_range`
  builds a one-column range from value bounds for tests and the bench. Tests:
  `crates/rizzdb-txn/tests/keys.rs` (exit 2: a three-column key of `Int64`, `Text` and `Date` in
  non-slot order on reference, LSM and column-primary tables: insert, get, delete, own-write and
  committed `DuplicateKey`, `ArityMismatch`/`TypeMismatch`, `PrimaryKeyChanged`, full and prefix
  ranges of every bound kind against a tuple filter, own writes in a prefix range, the key
  conflict of two concurrent inserts, through maintenance, a checkpoint and a reopen) and the
  pushdown property test `composite_pushdown` (`rizzdb-query/tests/query.rs`, three storages).
  Mechanical (counted apart): 122 `get_by_pk` call sites to slices (a script:
  `&Value::…` → `&[Value::…]`, otherwise `std::slice::from_ref`), 13 `KeyRange { .. }` literals
  to `value_range`, the renames. Not split from the item: the sweep is mechanical and the API
  change does not compile without it.
- **Review of items 7b–7d.** (42) WAL replay of composite keys is tested without a
  checkpoint (`composite_keys_through_wal_replay` in `crates/rizzdb-txn/tests/keys.rs`), and the
  pushdown property test draws `Int64`, `Text` or `Bool` leading key columns. A write
  conflict's message names the key as `key <hex>`: rendering its values needs the table's
  definition, which `Error` does not carry, so callers that have it use `Key::display(def)`
  (adding the definition or a rendered string to `ConflictTarget` would change every
  `ConflictTarget::Key` match in the tests and the model for a message). Own writes are
  compared by key slots (`holds_key` in `txn.rs`; `insert` compares the new row's key slots), so
  `get_by_pk` and `insert` encode one key per call, not one per own write. The test-item
  exemption's `wait` state ends on `,` outside parentheses as well as on `;`.
  `rizzdb_model::history::value_range` takes the table's definition and asserts a one-column
  key. `Key::of_values` (item 6, note 29) is deleted: nothing used it outside a test, and
  `Key::of_row` is the unchecked form the engine uses.
- **Item 8a.** (43) `MutationOp::Patch { base_ts, slots }` (`record.rs`) and its codec (tag 2,
  `get_patch`: zero slots, `base_ts` 0 or not below `commit_ts`, unsorted or repeated slots are
  decode errors; golden `patch_golden_bytes`, the stock decrement's mutation is 36 bytes; the
  codec proptests draw canonical patches). `validate_meta` checks a patch's slots against the
  definition (`check_patch`: in range, live, not a key column, admitted, NULL only where
  nullable). `validate_commit_rows` returns `ResolvedRows { prevs, images }` with the two patch
  violations ("patch of a missing row", "patch of another version (base_ts B, live version at
  T)", naming the live version's key) and resolves a valid patch's image with
  `recovery::patch_image` (`conform(base)` with the slots replaced); `OwnedPrev` gains `ts` and
  `row` (kept for patches only; the commit path's prevs carry `Timestamp::ZERO` and `None`).
  `DurableState` applies patches from its live row. `EngineReplay::live` reads through
  `multi_get`; `ReplayTarget::validate`/`apply` take `ResolvedRows` (`ResolvedRows::none` for
  derived-only records) in every target. **Deviation:** until item 8b1 gives the engine's
  storages and representations after-images, `EngineReplay` refuses a record holding a patch
  (a row-level violation in `validate`; `Unsupported` from `apply` for a derived-only record,
  which is not validated), and the engine's `MutationOp` matches have temporary
  `unreachable!("phase-22/8b1: …")` arms, unreachable because of that refusal and because
  nothing writes a patch before item 8b2 (test `engine_replay_refuses_patches_until_item_8b1`,
  `recovery_v2.rs`, which also resolves the same patch in the log's state). Tests:
  `patches_resolve_against_the_live_version` (`state.rs`: both violations, the slot rules,
  the resolved image and prev, a chain of two patches, a row stored before an `ADD`). No WAL
  bytes change for existing records, so the crash-loop pins cannot move.
- **Item 8b1.** (44) `Applied { mutation, row, prev }` (`Applied::new` takes a patch's image;
  `Applied::insert`; `changed()` returns a patch's slots, `None` otherwise). The reference,
  columnar and LSM `apply` and the index writer's `apply_mutation(ts, &Applied)` read
  `a.row`; the reference table's debug record rules take the `Applied`. `Pending` and `Prepared`
  carry `images` (all `None` until item 8b2), `catalog::apply_commit` takes them, the commit
  stream carries `Arc<Published>` (record and images, `Deref` to the record; also the shadow
  validator's history), `SyncWriter::apply_private`/`apply` and `SyncReps::apply` take the
  images, and the handover's catch-up passes them. Replay builds `Applied` from
  `ResolvedRows::images` and gives the images to `loaded::apply`; `ProjectionWriter::apply_commit`
  and `IndexWriter::replay_exact` take them and return `Unsupported` ("patch in derived
  replay", checked before anything is applied) for a patch without one, so a loaded
  representation is rebuilt with the reason "replay error (record at T): unsupported: patch
  in derived replay" (the `Unsupported` prefix is the error's display; items 9 and 8c narrow
  this). The 8a refusal and every `phase-22/8b1` arm are gone (the test-only matches over
  test records keep an `unreachable!`). Test: `engine_replay_applies_patches`
  (`recovery_v2.rs`, was `engine_replay_refuses_patches_until_item_8b1`): a replayed patch
  equals the log state's result, and its two violations have the state's verdict.
- **Item 8b2.** (45) `Txn::update_columns` and `WriteOp::Patch(after, changed, len, base_ts)`
  with the merge table as specified (a patch over an own `Insert` or `Update` keeps the full
  image; patches merge their slots and keep the first `base_ts`; over an own delete
  `RowNotFound`). Error order as `update`'s: the slot structure (`InvalidSchema`) under the
  catalog hold, `Unsupported` for an insert-only table, the read (`RowNotFound`), then
  `PrimaryKeyChanged`, `NullViolation`, `TypeMismatch` per slot. `overlaid_with_prev` reads
  the committed version through `multi_get` (its commit timestamp is the patch's `base_ts`) or
  carries an own patch's. `prepare` encodes a patch as the after-image's values of the
  changed slots and moves the after-image into `images`; the conflict check treats a patch as
  a rewrite (`WriteOp::rewrites`). Every own-write overlay (index, projection, batch stream,
  key reads) reads a patch's after-image like an update's. Tests: `crates/rizzdb-txn/tests/
  patch.rs` (all three storages: the merge-table cells and the overlay, argument errors,
  row-level conflicts with an update and a patch of another slot, a patch across an `ADD`
  with the default in its image, `SchemaChanged`, the insert-only authority, a patch's WAL
  bytes against a `Put`'s, a reopen after patches in the WAL only, after a checkpoint and with
  bases in runs, an index built while patches of its column commit); exit 5's size test
  `the_stock_decrement_patch_is_36_bytes` (`rizzdb-bench` `eshop.rs`: 36 bytes against the
  product row's 515-byte `Put`); the work-bound workload alternates updates and patches.
- **Item 9.** (46) The patch rule: `IndexWriter::affected_by(mutation)` is false for a patch
  whose slots do not name the indexed column; `apply_mutation` (the commit path and the
  handover catch-up) returns at once for it (no D entry, no `dirty_inserts`, no codes), and
  `replay_exact` skips it. A patch naming the column takes the new value from the record's
  slot, so `replay_exact` no longer needs an after-image and no longer fails a derived-only
  patch: a loaded index replays it (item 8b1's "patch in derived replay" error stays for
  projections only, as decision 10 says). Tests: `patches_skip_indexes_on_other_columns`
  (`patch.rs`, all three storages: indexes on `k`, `a` and `c`; a patch of `c` leaves the
  others' dirty length and `dirty_inserts` unchanged and moves five rows in `c`'s; lookups
  correct; a full-row update still touches every index; fails without the rule) and
  `a_loaded_index_replays_patches_without_images` (`index_file_tests.rs`).
- **Item 8c.** (47) No engine change was left after items 8b1 and 9; the item is the recovery
  tests of the test plan, in `crates/rizzdb-txn/tests/persisted_recovery.rs`:
  `loaded_representations_replay_patches_the_table_replays` (all three storages: patches
  naming and not naming the projected and indexed slot above both `replay_from`s; both
  representations load, none is rebuilt, both equal the row store) and
  `derived_only_patches_keep_the_index_and_rebuild_the_projection` (LSM rule A with the
  representations below the table: the loaded index replays the derived-only patches, the
  projection is rebuilt with the reason "replay error (record at T): unsupported: patch in
  derived replay" — the error's display adds `unsupported: ` to the spec's text — and both
  then equal the row store). The other recovery cases of the test plan are in place: bases in
  a run and in the replayed memtable (`reopen_after_patches_on_every_storage`), under an
  older shape (`patches_across_schema_changes` now reopens), a patch of a missing row and of
  another version (`engine_replay_applies_patches`). Also here: the work-bound test
  `update_columns_reads_once_per_call` (`work_bound.rs`: one hold of the table's lock walking
  one item per call, none for a second call on the own write).
- **Review of items 8–9.** (48) Debug assertions: an `Applied` without an after-image is a
  delete (reference and LSM `apply`), and the image slices have one entry per mutation (index
  and projection writers). `validate_commit_rows` reports a patch whose base row the lookup
  did not return as a rule, not a panic, and names a patch of an insert-only table's row as a
  patch. New tests: `patches_across_schema_changes` drops a column after the `ADD` (patches of
  rows stored under both older shapes, a patch of the dropped slot refused, a reopen without a
  checkpoint); `lsm_replay_checks_patch_bases_under_both_policies` (`recovery_v2.rs`: an LSM
  and a column-primary table created by the WAL, a valid patch replayed, a wrong `base_ts` and
  a missing base under `Fail`, `WalCorrupted` with the log state's rule, and `StopBefore`,
  stopping before the record); `patches_conflict_with_deletes` (`patch.rs`: a patch against a
  concurrent delete in both commit orders, and a patch from a snapshot older than a committed
  delete, each a `WriteConflict` on the row).
- **Item 8d.** (49) The crash-loop driver (`crates/rizzdb-bench/src/crash.rs`): half of its
  `items` updates are `update_columns` patches of the changed slots (decided by a separate
  random stream, so its other choices stay as they were), and a fifth of its commits write
  the `lines` table (`(order Int64, line Int64)` key, `Decimal(12, 2)`, `Date`, nullable
  `Timestamp`): two lines keyed by the commit's timestamp, or a patch of an earlier line's
  price and timestamp. After each recovery the table equals the recovered prefix of those
  writes (key order through `KeyRange::all`, point reads, a one-order prefix range;
  `CrashStats::lines_checked`). The shadow validator and every install and checkpoint content
  check see the patches and the new table. **A finding of the driver:** with patches in the
  records a persisted projection is rebuilt whenever a recovery replays a patch in its
  derived-only range (decision 10), which the reference loop hits often; that rebuild is
  designed, so `testing::content_fallbacks` no longer counts a reason ending in
  `PATCH_IN_DERIVED_REPLAY`, and the loop asserts that every persisted representation is
  loaded or is a projection rebuilt for it (`CrashStats::patch_rebuilds`). The pins moved and
  were searched again with `release-checked` `rizzdb-experiment crash` (the pinned tests pass in
  debug builds, as CI runs them): `crash_loop_recovers_every_time` 27 → 28, `SEED_LSM` 439 →
  543, async pins reference 24 → 3, reference preallocated 1 → 6, LSM 9 → 0, LSM preallocated
  18 → 8 (seed lists in `crash_loop.rs`). **Campaign (exit 7, local, `release-checked`):**
  seeds 1000–1199 of `crash --rows 300 --iterations 2` per storage, `Sync` and 50 % `Async`:
  1 200 runs, all pass; `Sync` runs recovered 23 / 4 / 6 times at `A + 1` (reference / LSM /
  column-primary), the 50 % runs lost an `Async` suffix 129 / 95 / 99 times and recovered
  torn groups 10 / 4 / 5 times.
- **Review of items 8c and 8d.** (50) `testing::content_fallbacks(report, recovered)` takes
  the manifest a recovery started from (`testing::recovered_manifest`, read before `open`:
  the manifest and the tables of the checkpoint state's projections). A rebuild for
  `PATCH_IN_DERIVED_REPLAY` is left out only for a projection whose reason names a record
  ("replay error (record at T)") in its derived-only range, above its own `replay_from` and at
  most its table's; without a manifest (`process_kill.rs`, `recovery_v2.rs`,
  `persisted_crash.rs`, whose workloads do not patch) every such rebuild is a fallback. The
  crash loop counts acknowledged `items` patches and `lines` inserts and patches
  (`CrashStats::item_patches`, `line_inserts`, `line_patches`), and its two pinned loops assert
  them, `lines_checked` and `patch_rebuilds ≥ 1`. The `lines` check compares a prefix range's
  rows, not its length, and a line patch picks any inserted order (not one of the first 8);
  that moved the pins, searched again (`release-checked`): `crash_loop_recovers_every_time`
  28 → 29, `SEED_LSM` 543 → 564, async pins reference 3 → 32, reference preallocated 6 → 11,
  LSM 0 → 31, LSM preallocated 8 → 21; the `Pinned` doc now names the `release-checked`
  search and `PIN_LSM`'s fragility. `update_columns_reads_once_per_call` runs on all three
  storages (an LSM or column-primary read is one root load, the `Lsm` lock class). A faulty
  `RowLookup` that returns a version without its row makes a patch "patch whose base row the
  lookup did not return" (`state.rs` test). The 8c tests assert where their patches lie:
  above both replay points, or in `(rep_from, table_from]`, the rebuild's record included.
- **Item 10.** (51) The model's histories (`tests/model/src/history.rs`) gain
  `HistoryConfig::lines_ratio`: that share of the data ops runs on a `lines` table
  (`order_id Int64, line Int64` key, `sku Text` with NULs and shared prefixes, `qty`,
  `price Decimal(12, 2)`, `day Date`, `at Timestamp NULL`; created only when the history uses
  it) or patches `items`: `LineInsert`, `LineUpdate`, `LineDelete`, `LineGet` (point read by
  the composite key), `UpdateColumns` (of either table; 6 % of `lines` patches are refused
  ones: a key slot, a wrong type, NULL in a non-nullable slot, a slot beyond the table, a
  repeated slot, none; `items` patches only in histories without schema changes),
  `ScanPrefix` (one order) and `LinesScanRange` (one- or two-component bounds, included,
  excluded or unbounded), and in read-only transactions with `query_ratio` queries on
  `lines` (filters on `order_id`, `price`, `day`, `at`, `qty`; `GROUP BY day` with `COUNT`,
  `SUM`/`MAX`/`AVG` of `price`, `MIN`/`MAX` of `at`). With a ratio of 0 no extra random number
  is drawn, so earlier histories are unchanged. `HistoryTarget` gains `update_columns`
  (required), `scan_prefix` and `scan_key_bounds` (defaults: `KeyRange::prefix` and
  `KeyRange::from_values` through `scan_range`, the engine's encoded ranges); the model
  overrides both with ranges on value tuples (`ModelTxn::scan_key_bounds`, independent of the
  key encoding), has `ModelTxn::update_columns` with the engine's checks in its order, and
  binds a query to its table by name. `EngineTarget::update_columns` calls
  `Txn::update_columns`. Tests: `lines_histories_match_the_model_on_every_storage`
  (`rizzdb-txn` differential: 300 histories per storage, a third with `items` schema changes)
  and `lines_queries_match_the_reference_on_every_storage` (`rizzdb-query` differential, every
  access path, 200 per storage), both also under `RIZZDB_LSM_TINY`; the model's
  `tuple_ranges_equal_encoded_ranges` checks the tuple ranges against the encoded ones.
- **Item 11.** (52) The e-shop (`crates/rizzdb-bench/src/eshop.rs`) on the new keys, types and
  patches: `order_lines` is `(order_id, line, product, category, qty, price, amount, day)`
  keyed `(order_id, line)` (no `id`); `products.price`, `order_lines.price` and `amount`, and
  `orders.total` are `Decimal(14, 2)` in cents; `orders.created` and `carts.updated` are
  `Timestamp`s (the synthetic clock's milliseconds × 1 000); `order_lines.day` is a `Date`.
  Checkout decrements stock with `update_columns` of the stock slot (the emptied cart stays a
  whole-row update, as the WAL estimate assumes); price_stock patches `stock`, or `price` and
  `price_band`. `EMULATIONS` keeps only facet, history and analytics (asserted by the smoke
  test). `eshop-analytics` loads the same generated lines (three per order, `line = id −
  3 × order_id`) and writes the same CSV (integer cents and day numbers, the `id` column kept,
  so DuckDB's SQL is unchanged); the queries filter on a `Date` literal and the checksums take
  the decimal sums' units. Developer VM, `release-checked`: `eshop-analytics --lines 200000`
  gives the same checksums as before the item (16 101 130 273, 938 248 270 063,
  20 007 985 852) and a byte-identical CSV; `eshop --products 5000 --seconds 5` gives
  `wal bytes/commit: 177` (501 at item 0, the same command: ≈ 0.35 ×, the estimate's ratio)
  and `facet dirty inserts: [0, 0, 0, 0, 0, 228]` (only `price_band` is patched). `check_stock`
  passes in the smoke test.
- **Review of item 10.** (53) Key coverage: `lines` keys are drawn in `-2..4` (bounds and
  reads in `-3..5`), and a `codes(code Text, day Date, n Int64 NULL)` table keyed `(code, day)`
  joins the histories (`CODE_TEXTS`: the empty text, `a`, `a\0`, `a\0b`, `aÿ`, `ÿ`, U+10FFFF,
  `b`; `CODE_DAYS`: −36 525, −1, 0, 1, 20 000) with inserts, deletes, point reads, patches of
  `n`, `Text` prefix ranges and ranges with one- or two-component bounds; the model unit test
  also checks its tuple ranges against the encoded ones on `codes`. In insert-only histories
  the `lines`/`codes` writes are inserts only. `lines_histories_match_the_model_on_every_storage`
  counts what ran (patches applied and refused, ranges with an excluded two-component bound
  and several rows on both tables, prefix ranges with rows on both, negative keys inserted)
  and asserts each kind at least 20 times; the earlier count assertion had not applied
  (`refused` was printed, not asserted). `fb3ce71` made `rizzdb-memory` count with
  `peak_alloc` (peak kept on every allocation, reset before each build); the code review of
  item 11 found that it also replaces `realloc` (always allocate, copy, free) and
  `alloc_zeroed` for the whole binary, which would change the V4, larger-than-memory and
  oversized-reopen figures against earlier phases, so it is reverted to `stats_alloc` and the
  polling sampler. No crate found wraps `System`, delegates `realloc` and `alloc_zeroed` and
  keeps a resettable peak (`cap` has no reset and misses `realloc` growth;
  `allocation-counter` counts per thread; `tracking-allocator` adds a header to every
  allocation), and our own counting allocator would need `unsafe` (an ADR). ADR-0028 then
  decided one: `rizzdb_bench::peak::CountingAlloc`, `rizzdb-memory`'s global allocator,
  delegating every method to `System` unchanged and counting as `stats_alloc` did (so the
  binary's other figures keep `System`'s behaviour and accounting), with a resettable peak;
  `build-transient` reads the build's peak from it, deterministic and independent of load
  (developer VM, `--rows 100000`, twice: items projection 109 / 109 KiB, index 25 / 33 KiB).
  The flatness check keeps its one-chunk slack, now for the data (the index's 8 KiB step
  above against a bound growth of 1 KiB). The workspace lint `unsafe_code` is `deny`, the
  module alone allows it, and `check-disallowed.sh` fails on `unsafe` anywhere else. The only figures measured under
  `peak_alloc` are this note's developer-VM `build-transient` transients (items projection
  114 / 125 KiB, index 27 / 46 KiB at `--rows 100000`) and the DoD runs at `fb3ce71`; no
  gateway suite runs `rizzdb-memory`. `content_fallbacks`: a record at the table's
  `replay_from` is exempt, one above it is not, and reasons whose record does not parse are
  fallbacks (tested).
- **Item 12, regressions of `p22-post-1..3`.** (54) The post runs at `fb3ce71` missed exit 8
  on `eshop-analytics` warm Q1–Q3 (1.16 / 1.24 / 1.28 ×), the `analytics` operation (1.14 ×)
  and `lsm-reads` point by key (cold 1.06 ×, warm 1.15 ×). Local reproduction (developer VM,
  release builds of `978a74b`, `eb8a043` and the fix, 2 M analytics lines, best of 7 per
  query, medians of four runs, one pinned core; the VM's noise is about ±15 %, `perf` is not
  available) found three causes, each fixed without a design change:
  1. **Column decode through values.** A column-primary run's integer slot was decoded into
     a `Value` per entry (`Value::try_from_physical`, then `Column::push` through
     `Value::physical`), and the C9 range check of decimals, dates and timestamps built a
     value per integer; these small `rizzdb-core` functions were also not inlined across
     crates. `RawColumnBlock::decode_column` now decodes a frame-of-reference slot straight
     into the column's integers (the zone check, C11, from the integers), C9 checks the
     frame's minimum and maximum (the types' ranges are intervals), and `Value::physical`,
     `from_physical`, `try_from_physical`, `DataType::physical`, `admits` and
     `Column::get`/`push`/`push_from` are `#[inline]`. Scanning `(category, amount)` of 2 M
     lines: `978a74b` 418 ms, `eb8a043` 495 ms, fixed 310 ms (medians of 41). Analytics
     queries, `978a74b` / `eb8a043` (the engine before item 11, same schema) / fixed (item
     11's schema): Q1 232 / 241 / 175 ms, Q2 298 / 431 / 301 ms, Q3 365 / 473 / 303 ms.
  2. **Three allocations per encoded key.** `Key::encode` built a vector of the key types,
     a byte vector and the `Arc` copy; it now encodes through a 64-byte stack buffer into
     one allocation, without the type vector (`Key::of_row` likewise).
  3. **Key order by bytes.** `Key`'s `Ord` compared slices (a `memcmp` call per comparison
     in the ordered maps of keys); it now compares the first eight bytes as one big-endian
     integer first (proptest: equal to byte order), and `Txn::scan_range` sorts its rows by
     the key columns' values (the order property) instead of encoding a key per row twice.
     `lsm-reads --rows 300000`, best of runs, `978a74b` → fixed: point by key warm 3.17 →
     3.21 µs (LSM), 1.71 → 1.57 µs (reference); key range of 100 warm 43.2 → 44.9 µs (LSM),
     23.0 → 21.5 µs (reference; 26.8 µs before the fix).
  Left: point by absent key on reference storage stays about 1.7 × (0.45 → 0.81 µs; ungated;
  LSM 1.2 ×), and LSM `multi_get` of 100 `RowId`s about 1.2 × (ungated); the local noise does
  not resolve a cause for either.
- **Item 12, close.** (55) `p22-post-5..7` at `b290c0a` meet exits 5 and 6 and most of exit 8
  ([results](../experiments/phase-22-results.md)); four exit 8 rows miss: commit p50 1.106 ×,
  history p50 1.18 ×, point by key cold 1.09 × and warm 1.22 ×. The image's kernel changed
  from `6.1.0-54` (pre) to `6.1.0-56` (post), so a control run `p22-pre-4` re-ran `978a74b` on
  the new image: commit p50 and history p50 move the same with the old code (post against
  the control 1.00 × and 1.05 ×). Point by key stays 1.05 × cold and 1.14 × warm against the
  control (point by RowId warm 1.12 ×), which the local runs of note 54 did not show: the warm
  read builds and compares an encoded `Key` where it compared an `Int64`. The misses are kept
  as misses (P2 decision log row 16); decision 16's inline short-key representation is the
  recorded remedy and goes to Phase 23, whose item 6 changes the same lookup path and
  re-measures point by key. `p22-post-4` was lost to a guest-kernel ext4 oops (outputs kept).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review (high 1) | Loaded projections get no after-image on patch replay, not only in derived-only records: `loaded::apply` (loaded.rs:292) feeds every record above a representation's `replay_from` to `ProjectionWriter::apply_commit` (projection.rs:265), which matches `MutationOp::Put` (:282) | `ResolvedRows.images` go into `loaded::apply`, `apply_commit(record, images)` and `replay_exact(record, images)`; a projection is rebuilt only at a patch without an image ("Patch after-images, replay", "Loaded representations"); test plan case "loaded projection and index across patches the table also replays"; decision 10; work items 8b1, 8c |
| spec | agent review (high 2) | "Decided while routing, before any of its records is applied" needs lookahead that streaming replay lacks | The projection writer returns `Err("patch in derived replay")` at the first patch without an image; `loaded::apply`'s existing `failed → loaded.remove → report.rebuilt` path rebuilds it; test plan case updated; decision 10 |
| spec, ADR-0027 | agent review (high 3) | Replay of a patch silently depends on reading the right base | `Patch { base_ts, slots }`; `validate_commit_rows` checks the live version's commit timestamp (read through `multi_get`, `OwnedPrev::ts`), a mismatch is a row-level violation; stock patch recomputed at 36 bytes (exit 5); `overlaid_with_prev` returns the timestamp; ADR-0027 decision 2 and a rejected "no `base_ts`" alternative; decision 17 |
| spec, ADR-0026 | agent review (high 4) | The exit 4 dispatch check fires on legitimate code (`value.rs`, the bench, type-specific `SUM`/`AVG` finishing) and misses `Self::` forms | Exempt `value.rs` (the definition) beside `types.rs`, with the reason (moving `Value` would churn every import for no gain in the property checked); `DataType::decimal`, `sum_finish`, `avg_finish` in `types.rs`; `rizzdb-bench` excluded; the check matches `Value::`, `DataType::`, `TypeKind::`, `Self::` and glob imports; fixture lines per form ("Dispatch check") |
| spec | agent review (medium 5) | `Excluded(p)` as lower bound with an all-`0xFF` `enc(p)` has no successor: the range is empty, not `Unbounded` | `KeyRange::from_values` doc specifies the empty range (and its representation); test with an `i64::MAX` key |
| spec | agent review (medium 6) | 7a breaks consumers until 7b; 8b, 5 and 7b too large | 7a adds a `key_value` shim (and item 6 a temporary `ValueKeyRange`), deleted in 7d; 8b split into 8b1 (`Applied::row`, no behaviour change) and 8b2 (the patch); 5 split into 5a (storage) and 5b (queries); 7b split into 7b1 (write path) and 7b2 (read path); the crash-loop driver moved to its own item 8d; size estimates added |
| spec | agent review (medium 7) | Call sites missing from the change table | Verified and added: `chunked.rs:33` `KeysChunk::resume` and the key cursor at `chunked.rs:273`, the `key_chunk` resumes (`reference.rs:502`, `950`, `lsm.rs:2524`, `2563–2572`); `batch_stream.rs` and `stream.rs` checked and have no key resume (recorded); `KeyRange` stays in `range.rs` and `validate` is deleted (the "new key.rs" claim corrected: only `Key` is new there); planner `tighter` (`plan.rs:98`) and `pk_range` (`plan.rs:135`) returning `Result<Option<KeyRange>>`; `index.rs:928` `replay_exact`; `checkpoint/v2_tests.rs` |
| spec, ADR-0026 | agent review (medium 8) | Settle open question 1 | `Value::data_type()` removed, `Value::kind()` and `TypeKind` added; the eleven non-test call sites listed in the change table; decision 15 |
| spec | agent review (medium 9) | Settle open question 3 | `encode_report` (`rizzdb-log/src/recovery.rs:887`) holds no record bytes or row ids: no gate; decision 18 |
| spec | agent review (medium 10) | Exit 5: per-operation byte table, frame counting, confounders | Table in "WAL bytes per commit" with the commit mix 25 / 62.5 / 12.5 %, cart rows unchanged: ≈ 650 → ≈ 211 bytes, ≈ 0.33 ×; frames counted whole (header plus payload), header charged to both sides; confounders named; the 0.5 × target kept and fixed before data. Differs slightly from the reviewer's ≈ 0.3 ×: dropping `order_lines.id` adds `line` back, so lines shrink by 6 bytes (row id and `Date`), not 15 |
| spec, p2-plan | agent review (low 11) | Keep the patch-only facet skip; note in Phase 24 | Kept (decision 9); `docs/p2-plan.md` Phase 24 gains a note that its value comparison subsumes this rule |
| spec | agent review (low 12) | Merge table: own `Delete`; patch of the current value | Row `Delete(key, len)` → `RowNotFound` for `update_columns`, `update` and `delete`; a patch writing the current value is still logged (stated under the table) |
| spec | agent review (low 13) | `Key(Arc<[u8]>)` allocates per key | Decided `Arc<[u8]>`, justified against exit 8's commit p50 gate; the inline ≤ 22-byte representation recorded as the alternative, behind the same API (decision 16) |
| spec | agent review round 2 (high 1) | Replay split: 8a adds `OwnedPrev::ts`, which `EngineReplay::live` (rizzdb-txn recovery.rs:201) must fill, but `multi_get` and `ReplayTarget::apply(&ResolvedRows)` were in 8c while 8b2 already logs patches | `live` through `multi_get` and `ReplayTarget::validate`/`apply` on `ResolvedRows` (all targets, `FullStateTarget` included) moved to 8a; table images through replay and the images into loaded writers (with `Err` for a patch without an image) in 8b1; reopen-after-patch tests per storage in 8b2; 8c keeps only the loaded-representation part that depends on item 9 |
| spec | agent review round 2 (medium 2) | Item 3 under-scoped: new variants break exhaustive matches across the tree, and temporary arms would trip the dispatch check of item 4 | Codec tags moved into item 3; item 3 lists the temporary `unreachable!` arms and a schema gate that keeps them unreachable until 5b; the tree-wide sweep, the gate's removal and the dispatch check land in 5b; item 3 has a size estimate (≈ 450) |
| spec | agent review round 2 (medium 3) | The data-type encoding is one byte (`data_type_tag`, codec.rs:361/376) and cannot carry `p, s`; the exemption list named functions that do not exist | Change-table row: `put_data_type`/`get_data_type` with every caller (codec.rs:404/418/551/645, index_file.rs:144/412, rizzdb-column file.rs:331/820/1271 and their tests); projection files keep a P0-only `p0_type_tag`; exemption list says which functions exist and which item 3 adds |
| spec | agent review round 2 (medium 4) | Items 6 and 7a depend on each other (`Key::encode(def)` needs 7a's `primary_key`); renaming every `KeyRange` caller in 6 | Item 6 implements over `&[DataType]` (`encode_typed`, `from_typed_values`) and adds the new range type as `EncodedKeyRange` beside the untouched `KeyRange`; 7a adds the `TableDef` wrappers; 7d deletes the old type and renames the new one |
| spec | agent review round 2 (medium 5) | Query binding (`BoundExpr::data_type`, query.rs:529–535; `x != y`, :446; boolean checks :352, :432) missing; a decimal literal has no `DataType`, and `!=` rejects `Decimal(12,2)` vs `Decimal(14,2)` | `DataType::comparable` (same kind, same scale for decimals) and `DataType::of_literal` in `types.rs`; change-table row; item 5b; query test for `Decimal(12,2)` vs `Decimal(14,2)` |
| spec | agent review round 2 (medium 6) | Item 11 depends on 5a/5b | 5b added to item 11's dependencies (5b depends on 5a) |
| spec | agent review round 2 (low 7) | WAL table mix: checkout empties the cart (eshop.rs:635), ≈ 29 % of checkouts commit nothing | Shares ≈ 19 / 67 / 13 %; pre ≈ 544, post ≈ 188, ratio ≈ 0.35 in the table and exit 5; the 0.5 × target unchanged |
| spec | agent review round 2 (low 8) | `Column::new` infers `Int64` from `ColumnVec::Int64` and mis-types decimals and dates | `Column::new` documented as P0 only (tests, P0-by-construction columns); non-test schema columns use `Column::typed`, which debug-asserts the physical match; item 4 |
| spec | agent review round 2 (low 9) | The dispatch check misses braced imports | Pattern `(Value|DataType|TypeKind)::\{[^}]*\b(Decimal|Date|Timestamp)\b` and a fixture line added (exit 4, "Dispatch check", test plan) |
| spec | agent review round 2 (low 10) | Format gate after the `RowId` change | Items 1 and 2 swapped: the gate (item 1) lands before the 8-byte `RowId` (item 2) |
| spec | agent review round 2 (low 11) | Text: `replay_exact` is at index.rs:920; `RowLookup` has no `def_at`; `mutation_at` (meta.rs:147) takes the key only from a `Put` | Line fixed in both places; `lookup.def(table)`, valid because `validate_meta` requires the record's catalog version to be current (meta.rs:173); patch violations pass the key from `OwnedPrev::key` |
| 1–3 | review (M1) | A Decimal/Date/Timestamp literal crashes `EXPLAIN`: `plan.rs:373` `literal()` hit a phase-22/5 `unreachable!`; `bind_expr` accepts literal-only comparisons and `IS NULL` | `Value::literal_text` in `types.rs`, `plan.rs` calls it; test `explain_renders_new_type_literals` (explain and every access path, each new type); note 14 |
| 1–3 | review (M2) | `Txn::get_by_pk` with a wrong-type key panics on LSM tables (`encode_pk`, `key.rs:43`) | `TypeMismatch` unless the key column's type admits the key; test `get_by_pk_rejects_keys_of_another_type` (reference and LSM; Date, Float64, NULL, Text keys); other entry points checked (note 15) |
| 1–3 | review (L1) | `validate`/`evolve` do not call `DataType::is_valid` | Added before the gate; tested; note 16 |
| 1–3 | review (L2) | `colblock.rs:627` compares `TypeKind` (ignores decimal scale) | Left for item 5a, which uses `admits` (note 17) |
| 1–3 | review (L3) | `p0_type_from_tag` is test-only | Used by the projection file's S5 check; the change table stands (note 18) |
| 1–3 | review (L4) | `legacy_database` (`checkpoint.rs:81`) recognizes only format 1 | Formats 2 and 3 recognized; `segment_holds_data` counts CRC-valid frames of older payload formats; a manifest-less case in `databases_before_phase_22_are_refused`; note 19 |
| 1–3 | review (question) | CI profile of the async crash loops vs the debug pin search | CI runs debug builds (three jobs); pins pass under each (note 20) |
| 4–5b | review (1, medium-high) | A decimal literal beyond its column's precision binds (`DataType::comparable` ignores precision, `query.rs:455`; `of_literal` types it `Decimal(18, s)`), then `usable_conjuncts` (`plan.rs:84`) makes it a point key, key range, index value or pushdown range, each validated with `admits`: `TypeMismatch` on those paths, and results differing by storage (`k < 1000.00` on `Decimal(4, 2)`) | `usable_conjuncts` keeps only conjuncts whose literal the column's type admits; the rest stay residual (the `I64` compare kernel handles any integer); test `decimal_literals_beyond_the_column_precision` (`=`, `<`, `>`, `<=` with ±1000.00 on a key and an indexed column, every path, three storages); note 32 |
| 4–5b | review (2, low) | No assertion that a `Date` zone map excludes blocks; no `Decimal` index scan through the planner | `new_types_through_every_storage` asserts `column_values_skipped` grows on the column-primary `Date` filter; the new query test plans and runs an index scan on the `Decimal(4, 2)` column; note 32 |
| 4–5b | review (3, low) | Dispatch check: an alias (`DataType as T; T::Date`) is not caught; a column-0 `#[cfg(test)] mod` exempts the rest of the file; braces in literals | Imports renaming `Value`/`DataType`/`TypeKind` are flagged; test items are exempt by brace depth up to their closing brace, as in the probe check; fixture lines for both (13 flagged); braces in literals noted only; note 33 |
| 4–5b | review (4, low) | `avg_finish` (`types.rs:610`) rounds three times | One division by `count × 10^s` (exact in `u128`) of the sum converted once; the model mirrors it; note 34 |
| 6–7a | review (1, low) | Dispatch check: after `#[cfg(test)]`, a line with neither `{` nor a trailing `;` (a field, a match arm, a multi-line signature) set the skip with depth 0 and swallowed the next line unchecked; `#[cfg(test` also matched `testing`; `type T = DataType;` not flagged | Shared `test_items` rules (probe and dispatch checks): a line ending in `;` or `,` is a one-line item (also inline after the attribute), a signature waits for its first `{`, the attribute must name the word `test`; `type … = Value/DataType/TypeKind;` flagged; fixture cases (field, arm, inline arm, signature, `testing`, alias; 17 flagged); note 35 |
| 6–7a | review (2, low) | The gate paths in `validate_meta` and `DurableState::decode` are untested | `validation_rules` and `checkpoint_decode_rejects_inconsistent_state` (`state.rs`) expect "composite primary keys"; note 36 |
| 6–7a | review (3, low) | The model's `create_table` (`model.rs:180`) does not apply the engine's gate | It calls `check_engine_key` until item 7d; note 36 |
| 6–7a | review (informational) | Payload format 3 gained the key-count byte within the phase without a version bump | Noted (note 37) |
| 7b–7d | review (1, medium) | `keys.rs` checkpoints right before its reopen, so composite-key WAL replay (`recovery.rs:216`, `:244`) and LSM key-tree deletes on replay are untested | `composite_keys_through_wal_replay`: a `(Text, Int64)` key inserted, carried through maintenance, deleted and inserted again, reopened without a checkpoint on all three storages; point reads, ranges with excluded and included text-prefix bounds (`"a"`, `"a\0"`), a prefix range, `DuplicateKey`, `NullViolation`; note 42 |
| 7b–7d | review (2, low) | `composite_pushdown` covers `Int64` leading columns only | The strategy draws the leading column's type: `Int64`, `Text` (NULs, shared prefixes) or `Bool`; note 42 |
| 7b–7d | review (3, low) | Conflict errors print `Key(Key(8000…))` | `ConflictTarget` has a `Display` (`key <hex>`, `row RowId(n)`) used by the error message; decoded values need the table's definition, which the error does not carry (`Key::display(def)` for callers); note 42 |
| 7b–7d | review (4, low) | `insert_check` / `overlaid_by_key` encode a key per own write | Own writes compare their key slots (`holds_key`, `Row::get`), no encoding; note 42 |
| 7b–7d | review (5, low) | The test-item `wait` state ends only on `;` | It ends on `;`, or on `,` outside parentheses (a split field or arm; a signature's parameters stay inside its parentheses); fixture case; note 42 |
| 7b–7d | review (6, low) | `value_range` does not check the key's arity; `Key::of_values` is public and test-only | `value_range(def, ..)` asserts a one-column key; `Key::of_values` deleted; note 42 |
| 8–9 | review (1, low) | `lsm.rs:2633`, `reference.rs:611`: an `Applied` without a row is taken for a delete whatever the mutation | `debug_assert!` that a row is missing only for a delete, in both; note 48 |
| 8–9 | review (2, low) | `index.rs:1491`, `projection.rs:289`: `zip(images)` drops mutations silently on a short slice | `debug_assert_eq!(images.len(), mutations.len())` in the index's `apply_private` and `replay_exact` and the projection's `apply_commit`; note 48 |
| 8–9 | review (3, low) | `recovery.rs:297`: `expect` on the patch's base row panics in recovery | A row-level rule instead ("patch whose base row the lookup did not return"); note 48 |
| 8–9 | review (4, low) | `recovery.rs:254`: a patch of an insert-only table's row is reported as "update or delete" | "patch of a row of an insert-only table"; note 48 |
| 8–9 | review (gaps a–d) | Reopen after patches across `ADD`/`DROP`; hand-built bad patches on LSM tables under both policies; patches against deletes; the one-read work-bound test | `patches_across_schema_changes` adds a `DROP` and a reopen; `lsm_replay_checks_patch_bases_under_both_policies` (`recovery_v2.rs`, LSM and column-primary); `patches_conflict_with_deletes` (`patch.rs`); `update_columns_reads_once_per_call` (item 8c); note 48 |
| 8c–8d | review (M1) | `testing.rs:970`: the `PATCH_IN_DERIVED_REPLAY` exemption matches only the reason's text, for any representation and every caller | `content_fallbacks(report, recovered)`: exempt only a projection whose record lies above its `replay_from` and at most its table's in the recovered manifest; callers without one exempt nothing; tested both ways in `derived_only_patches_keep_the_index_and_rebuild_the_projection`; note 50 |
| 8c–8d | review (M2) | The crash loop never asserts its new paths ran | `CrashStats::item_patches`, `line_inserts`, `line_patches`; both pinned loops assert them, `lines_checked` and `patch_rebuilds ≥ 1`; note 50 |
| 8c–8d | review (L3) | `crash_loop.rs:150`: the `Pinned` doc says debug-build search | `release-checked` search named; `PIN_LSM`'s fragility noted; note 50 |
| 8c–8d | review (L4) | `crash.rs:489` compares only the prefix range's count; `crash.rs:887` patches only the first 8 orders | Rows compared; any inserted order; pins searched again; note 50 |
| 8c–8d | review (L5) | `work_bound.rs:775` covers reference storage only | All three storages; note 50 |
| 8c–8d | review (L6) | `recovery.rs:303` rule untested | `a_patch_whose_lookup_returns_no_base_row_is_a_violation` (`state.rs`, a faulty `RowLookup`); note 50 |
| 8c–8d | review (L7) | The 8c tests do not assert where their patches lie | `rep_from, table_from < T` and `rep_from < T ≤ table_from` (the rebuild's record parsed); note 50 |
| 10 | review (M1) | The differential's keys were `(Int64, Int64)` in `0..3` only: no negative keys, no `Text` or `Date` key components stored end to end | Keys in `-2..4`; a `codes` table keyed `(Text, Date)` with NUL, `ÿ`, U+10FFFF and pre-epoch dates, prefix and range ops with excluded bounds; test-plan wording updated; note 53 |
| 10 | review (M2) | `handover_builds_stream_within_two_chunks` is load-sensitive: `peak_during` samples with a spinning thread | `peak_alloc` in `fb3ce71`, reverted by the review of item 11 (it replaces `realloc` and `alloc_zeroed`); open: no fitting crate, an own allocator needs an ADR; note 53 |
| 10 | review (L3) | `gen_lines_write` ignores `insert_only` | Inserts and reads only in insert-only histories; note 53 |
| 10 | review (L4) | No assertion that excluded two-component bounds and prefix scans are drawn | Per-kind counters, each asserted ≥ 20; note 53 |
| 10 | review (L5) | `content_fallbacks`' parse fallback and the `table_from + 1` boundary untested | Tested in `derived_only_patches_keep_the_index_and_rebuild_the_projection`; note 53 |
| 11 | review (M1) | `peak_alloc` replaces `realloc` and `alloc_zeroed` for the whole `rizzdb-memory` binary | Reverted to `stats_alloc`; the figures measured under it named; note 53 |
| 11 | review (M2) | Insert-only histories with `lines_ratio > 0` never run | `insert_only_lines_histories_write_only_inserts` (reference and LSM): no deletes, updates or patches drawn, equal to the model |
| 11 | review (low) | `fb3ce71`'s message said `peak_alloc` forbids `unsafe`; the op-kind counters were summed over storages | Message corrected in the review commit; counters per storage (every kind on every storage ≥ 5); the sampler-slack comment is accurate again with the sampler restored |
| 11 | review (M1, decision) | Write an ADR for a small counting allocator | ADR-0028; `peak.rs` with a unit test; `build-transient` on its peak; `unsafe` confined by `check-disallowed.sh`; note 53 |

## Retro

- **Met:** encoded composite keys everywhere (exits 1–3), the three types through one dispatch
  point (exit 4), patches (exit 5: 36-byte stock decrement, WAL bytes per commit 0.34 × pre),
  clean facets on unrelated patches (exit 6: zero dirty inserts on five indexes), the
  correctness campaign (exit 7). Writes got 12–21 % faster, `facet_global` 570 × faster,
  analytics 8–18 % faster.
- **Missed (exit 8, recorded, not moved):** commit p50 1.106 ×, history p50 1.18 ×, point by
  key cold 1.09 × and warm 1.22 ×. A control run of the pre commit on the post runs' kernel
  attributes the first two to the image change; point by key stays 1.05 × / 1.14 × against
  it and is carried to Phase 23 with decision 16's inline-key remedy (note 55).
- **What went well:** reviews per item batch caught a replay-ordering hole, a test-oracle
  exemption that was too wide and a measurement-distorting allocator before they reached
  results; the first post runs caught two real regressions (note 54) that local runs had not.
- **What to change:** the gateway image is not pinned, so a kernel update landed between pre
  and post. Later phases record the kernel per run and re-run a pre control when it changes;
  pinning the image is proposed for Phase 27's runs. A VM that hangs (the ext4 oops of
  `p22-post-4`) is caught only by the run-duration limit; the batch script should stop on a
  run that makes no progress for an hour.
