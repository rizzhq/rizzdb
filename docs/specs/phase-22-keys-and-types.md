# Phase 22 — Keys and types: encoded composite keys, decimal/date/timestamp, partial-column updates

- **Status:** Draft (2026-11-15; no review round yet)
- **Plan section:** [`docs/p2-plan.md#phase-22--keys-and-types`](../p2-plan.md)
- **ADRs:** [0025](../adr/0025-encoded-keys-and-composite-primary-keys.md) (new, Proposed:
  encoded keys, composite primary keys, `RowId` without a partition),
  [0026](../adr/0026-decimal-date-timestamp-and-one-type-dispatch.md) (new, Proposed: the three
  types and the dispatch point; extends 0010),
  [0027](../adr/0027-partial-column-update-records.md) (new, Proposed: the `Patch` record);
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

1. **Encoded keys (ADR 0025).**
   - `nexdb_core::Key` and `KeyRange` over encoded bounds are the only key representation in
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
4. **Types (ADR 0026).**
   - `Decimal(p, s)` (p ≤ 18), `Date` and `Timestamp` work as table columns (all three
     storages, row and column-primary), as key columns and as bitmap-index columns, in filters,
     `GROUP BY`, `ORDER BY`, `MIN`/`MAX`/`SUM`/`AVG`/`COUNT` with ADR 0026's result types.
     Projections reject them with `InvalidSchema`.
   - **One dispatch point:** outside `crates/nexdb-core/src/types.rs` and the tag functions of
     `crates/nexdb-log/src/codec.rs`, no non-test code under `crates/` names
     `Value::Decimal`, `Value::Date`, `Value::Timestamp`, `DataType::Decimal`, `DataType::Date`
     or `DataType::Timestamp`. A new `check-disallowed.sh` check enforces it, and its fixture
     proves that the check fires.
5. **Partial-column updates (ADR 0027).**
   - `Txn::update_columns` logs `MutationOp::Patch`. **Deterministic size:** the eshop stock
     decrement (one `Int64` slot of a product row) encodes as a mutation of **≤ 40 bytes**,
     against the `Put` of the same row (≈ 500 bytes, computed in the test); a golden-bytes test
     pins the encoding.
   - **E-shop WAL bytes per commit** (new counter `Engine::wal_appended_bytes`, added in item 0
     before the pre runs): post median of three **≤ 0.5 × pre** median of three.
   - `EMULATIONS` in `crates/nexdb-bench/src/eshop.rs` has no `checkout` or `price_stock`
     entry; order lines are keyed `(order_id, line)`; stock and price changes use
     `update_columns`.
6. **Facets clean on unrelated patches** (P2 exit criterion 3, second half, for patch writes).
   - Unit: a patch that does not name an index's column changes neither the index's dirty set
     nor its codes; a patch that names it behaves as a `Put` does today.
   - **E-shop:** the new per-index counter `dirty_inserts` (rows entering the dirty set during the
     measured window) is **0 for brand, category, color, size and material** in every post run;
     price_band's is reported (it is > 0: price changes patch `price` and `price_band`).
7. **Correctness:**
   - the full definition of done, including loom and `NEXDB_LSM_TINY`;
   - the model differential with composite keys, prefix ranges, the three types and
     `update_columns`, on all three storages;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign, with patches, composite keys and the new types in the driver's workload;
   - recovery tests for patches (base in a run, base in the replayed memtable, base under an
     older shape, a missing base handled by the row-level violation policy as a delete of a
     missing row is, derived-only replay of an index, projection rebuilt);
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

**In:** exits 1–8; ADRs 0025–0027; the eshop schema on the new keys, types and patches; the
two bench counters (item 0); the query planner's key-range pushdown for the leading key
column.

**Out:**
- **Secondary ordered indexes, unique secondary indexes, nullable and float key components**
  (Phase 23). ADR 0025 reserves their encodings; nothing implements them.
- **Facet dirtiness for full-row updates** (Phase 24: comparing old and new indexed values in
  `apply_mutation`). Only patches skip unrelated indexes here.
- **Patches in storage** (memtables and runs keep full rows; ADR 0027 alternative 1).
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
| `nexdb_lsm::key::{encode_pk, decode_pk}` | `nexdb_core::Key::{encode, of_row, decode}` | `key.rs` keeps `row_key`, `row_sequence`, `entry_cmp` |
| `KeyRange { lower: Bound<Value>, upper: Bound<Value> }`, `KeyRange::validate` | `KeyRange { lower: Bound<Key>, upper: Bound<Key> }`, built by `KeyRange::from_values` / `prefix` | Encoding validates; `contains(&Key)`, `bounds()` |
| `Txn::get_by_pk(t, &Value)` | `Txn::get_by_pk(t, &[Value])` | `ArityMismatch` / `TypeMismatch` for a bad key |
| `TableReader::get_by_key(ts, &Value)`, `key_owner(ts, &Value)` | `&Key` | ADR 0024 signatures amended |
| `ConflictTable.keys: HashMap<TableId, HashMap<Value, Timestamp>>`, `Entry::Key(TableId, Value)`, `record(…, (TableId, RowId, Value))` | `Key` in all three | |
| `ConflictTarget::Key(Value)` | `ConflictTarget::Key(Key)` | `Key::display(&TableDef)` for messages |
| `WriteOp::{Insert(Row), Update(Row, u32), Delete(Value, u32)}` | `+ Patch(Row, Vec<ColumnId>, u32)`; `Delete(Key, u32)` | `Patch` holds the after-image, the changed slots (ascending) and the superseded length |
| `MutationOp::{Put(Row), Delete}` | `+ Patch(Vec<(ColumnId, Value)>)` | ADR 0027 |
| `Applied { mutation, prev }`, `Prev { len, key: &Value }` | `Applied { mutation, row: Option<&Row>, prev }`, `Prev { len, key: &Key }` | `row`: the after-image (the `Put`'s row or the resolved patch image); `Applied::changed()` |
| `Pending { record, prevs, tables, durability }` | `+ images: Vec<Option<Row>>` (one per mutation; `Some` for patches) | Built in `prepare`, outside the section |
| `Subscription` queue of `Arc<Record>` | queue of `Arc<Published>` (record + `images`) | Handover catch-up (`handover.rs`) applies the images |
| `recovery::OwnedPrev { len, key: Value }`, `RowLookup::live` | `OwnedPrev { len, key: Key, row: Option<Row> }` (`row` kept for patches) | `validate_commit_rows` returns resolved images |
| `IndexWriter::apply_mutation(ts, &RowMutation)` | `apply_mutation(ts, &Applied)` | Skips a patch without its column (exit 6) |
| `DataType::{Int64, Float64, Bool, Text, Json}` | `+ Decimal { precision, scale }, Date, Timestamp` | ADR 0026 |
| `Value::data_type() != Some(t)` checks (`range.rs`, `batch.rs`, `index.rs`, `index_file.rs`, `segment.rs`, `file.rs`, `schema.rs`) | `t.admits(&v)` | |
| `Column { data, validity }` (≈ 78 literals) | `Column::new(data, validity)` / `Column::typed(t, data, validity)`; field `data_type` | `Column::data_type()` returns the field |

### Types and interfaces

#### Keys (`crates/nexdb-core/src/key.rs`, new)

```rust
/// An encoded key: the memcomparable encoding of one value per key column (ADR 0025).
/// Byte order equals tuple order under `Value`'s order for keys of one table.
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

/// A range of encoded keys (ADR 0025 decision 4). A non-empty range's bounds are valid
/// `BTreeMap::range` bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    pub lower: Bound<Key>,
    pub upper: Bound<Key>,
}

impl KeyRange {
    pub fn all() -> Self;
    /// Bounds on value prefixes of length 1..=arity: `Included(p)` lower → `Included(enc(p))`;
    /// `Excluded(p)` lower → `Included(succ(enc(p)))`; `Included(p)` upper →
    /// `Excluded(succ(enc(p)))` (`Unbounded` if `enc(p)` is all `0xFF`); `Excluded(p)` upper →
    /// `Excluded(enc(p))`. A full-length bound is the ordinary bound on that key (its
    /// extensions are itself).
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

`succ(b)` is the shortest byte string above every string with prefix `b`: drop trailing `0xFF`
bytes and increment the last byte. The encoding is defined in ADR 0025 decision 2; it is one
function per physical type (`PhysicalType::I64`, `Bool`, `Text`; ADR 0026), so `Decimal`, `Date`
and `Timestamp` keys need no code of their own.

**Hashing note:** the recent-change table and the reference key map hash and compare `Key`
bytes; no `Arc<str>` is cloned for a key any more.

#### Schema (`crates/nexdb-core/src/schema.rs`)

```rust
pub struct TableDef {
    // …
    /// The primary key: 1..=16 distinct live NOT NULL columns of key types (ADR 0025), in key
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

#### Types (`crates/nexdb-core/src/types.rs`, new; ADR 0026)

```rust
pub enum DataType { Int64, Float64, Bool, Text, Json, Decimal { precision: u8, scale: u8 }, Date, Timestamp }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalType { I64, F64, Bool, Text, Json }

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
    pub fn sum_type(self) -> Option<DataType>;   // Int64→Int64, Float64→Float64, Decimal(_,s)→Decimal(18,s)
    pub fn avg_type(self) -> Option<DataType>;   // Int64, Float64, Decimal → Float64
    pub fn parse_value(self, text: &str) -> Result<Value>; // "12.50", "2024-10-04", "2024-10-04T12:00:00.000001"
}
impl Value {
    pub fn physical(&self) -> Physical<'_>;
    pub fn from_physical(t: DataType, p: Physical<'_>) -> Value;   // debug_assert t.physical() matches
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
stays for the P0 types and returns `DataType::Decimal { precision: 18, scale }` for a decimal
(the widest; documented as "a type that admits the value", not the column's); checks use
`admits`. `sql_cmp` asserts `same_type` instead of equal `data_type()`.

`Column` (`batch.rs`):

```rust
pub struct Column {
    pub data: ColumnVec,              // physical; ColumnVec::Int64 holds I64 types' integers
    pub validity: Vec<bool>,
    data_type: DataType,              // logical; private, so it stays consistent with `data`
}
impl Column {
    pub fn new(data: ColumnVec, validity: Vec<bool>) -> Self;            // data_type from data (P0 types)
    pub fn typed(t: DataType, data: ColumnVec, validity: Vec<bool>) -> Self; // assert physical match
    pub fn data_type(&self) -> DataType;
    // `empty`, `with_capacity`, `push`, `get` dispatch on `t.physical()` and `from_physical`.
}
```

#### Partial-column updates (`crates/nexdb-txn/src/txn.rs`; ADR 0027)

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
| none (committed row) | `Patch(after, changed, prev_len)` | `Update(after, prev_len)` | `Delete(key, prev_len)` |
| `Insert(r)` | `Insert(after)` | `Insert(row)` | removed |
| `Update(r, len)` | `Update(after, len)` | `Update(row, len)` | `Delete(key, len)` |
| `Patch(r, c, len)` | `Patch(after, c ∪ changes, len)` | `Update(row, len)` | `Delete(key, len)` |

`prepare` encodes a `Patch` write as `MutationOp::Patch` with the after-image's values of the
changed slots (ascending), moves the after-image into `Pending::images`, and computes the key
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

**Index writer rule (exit 6):** `IndexWriter::apply_mutation(ts, a)` returns at once, touching
nothing, when `a.changed()` is `Some` and does not contain `self.column`. Otherwise it runs as
today with `a.row`.

### Data formats

No compatibility (decision D2). One format generation for the whole database:

| File | Change |
| --- | --- |
| Manifest | **`MANIFEST_V3_MAGIC = b"NXMAN\0\0\x03"`**; a v2 manifest is refused at open with `Unsupported("… a database written before Phase 22, which this binary no longer reads (decision D2)")`, before any other file is read, and nothing is deleted. The system file's catalog (table definitions) uses the new `TableDef` encoding. |
| WAL segment | `SEGMENT_FORMAT = 4`, payload `FORMAT_VERSION = 3` (frames unchanged from format 3); a format 3 segment is refused. |
| WAL payload | row id `u64`; mutation tag 0 `Put(row)`, 1 `Delete`, **2 `Patch`**: `count: u32 ≥ 1`, then per slot `column: u16`, value; value tags 6 `Decimal` (`scale: u8`, `units: i64`), 7 `Date` (`days: i32`), 8 `Timestamp` (`micros: i64`); data type encoding: tag (0–4 as today, 5 `Decimal` + `precision: u8` + `scale: u8`, 6 `Date`, 7 `Timestamp`); `CreateTable`: `key_count: u8` (1–16), then the key column ids (`u16` each) in place of today's single `u16`. The catalog `kind_version` 2 rule (storage kind) is unchanged. |
| LSM runs | key-tree keys are `Key` bytes (text escaped and terminated, composite); row-tree keys unchanged (8-byte sequence); row values in the new value tags. No run format version (runs are reachable only through a v3 manifest). |
| Column blocks (`colblock.rs`) | the physical encoding of the column's physical type (`I64` → FOR); zone maps on physical values; the logical type comes from the table definition. |
| Index files (Phase 14) | data type encoding as in the WAL; row ids `u64`. |
| Projection segment and delta files | row ids `u64` (no partition word). |
| Full-state `.tbl` checkpoints | row ids `u64`, new value tags. |

Decoding stays total (Phase 1 rule): a patch with zero slots, unsorted or repeated slots, a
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
   current row with `overlaid_with_prev` (own write or committed at `read_ts`, with the
   superseded length); conform it with `def.conform`; replace the slots; record the write by
   the merge table above.
2. `prepare`: as today, plus `Patch` → `MutationOp::Patch(values of the changed slots)` and
   the after-image into `images[i]`.
3. Sequence step (section): unchanged. Validation against the recent-change table is by row,
   and the schema check (`SchemaChanged` against `section.catalog`, Phase 21 decision 11)
   guarantees that the shape the after-image was conformed to is the shape at `commit_ts`.
4. Publish step: `Applied { mutation, row: images[i].as_ref().or(put_row), prev }` per
   mutation; subscriptions get `Arc<Published>` with the images.

Why the image is right: first-committer-wins makes the version read at `read_ts` the version
superseded at `commit_ts` (a newer committed version would be a `WriteConflict`), so
`after = conform(superseded) ⊕ patch`. This is ADR 0027 decision 2.

#### Patch after-images, replay

`EngineReplay::live` (`crates/nexdb-txn/src/recovery.rs`) already reads the superseded version
with `reader.get(applied_through, id)` for every mutation. It keeps the row in
`OwnedPrev::row` when the mutation is a `Patch`. `validate_commit_rows`
(`crates/nexdb-log/src/recovery.rs`) gains the rules:

- `Patch` of a row not live at `ts − 1`: violation "patch of a missing row" (the policy for
  row-level violations applies, as for a delete of a missing row);
- `Patch` of a live row: `prev` as for an update, and the resolved image
  `def_at(record.catalog_version).conform(base) ⊕ patch` returned beside the prevs
  (`ResolvedRows { prevs, images }`).

`ReplayTarget::apply(record, &ResolvedRows)` builds `Applied` from the images exactly as the
publish step does. Why the base is right: the table's `applied_through` is the last replayed
commit that touched the table, and no commit between it and `ts` touched it, so the version at
`applied_through` is the version at `ts − 1`.

**Derived-only records** (Phase 14 routing: the table's `replay_from ≥ ts`, a persisted
representation's `< ts`; the table's storage already holds the commit and its prevs are
`None`):
- a persisted **bitmap index** applies a patch from the record alone: if the patch names its
  column, the new value is in the record; if not, the patch is a no-op for it (the index
  writer rule);
- a persisted **projection** over a table whose derived-only range contains a patch is
  dropped from the load and rebuilt (Phase 14's rebuild path, `report.rebuilt` reason
  `"patch in derived replay"`), decided while routing, before any of its records is applied.

`nexdb-log`'s `DurableState` (`state.rs`, the full-state target and test oracle) resolves
patches from its own `rows` map.

#### Key encoding in the LSM key tree

`LsmAuthority::apply` appends `Key::of_row(def, row)` bytes for inserts and `prev.key` bytes for
deletes; `key_owner` / `get_by_key` look up `key.as_bytes()`; `key_range` maps `KeyRange`
bounds to byte bounds directly (no `encode_pk` of `Value` bounds) and resumes a cursor after
the last returned key's bytes (today it decodes keys back to `Value`s with `decode_pk`,
`lsm.rs:2563–2572`). The reference authority's `keys` map becomes `BTreeMap<Key,
BTreeSet<RowId>>`; the columnar test authority's likewise.

#### Planner

`nexdb_query::plan::pk_range` (`plan.rs:135`) pushes conjuncts on the **leading** key column
into `KeyRange::from_values` with one-component prefixes. The equality shortcut at
`plan.rs:157` (point read) applies only to a single-column key. Other key predicates stay
residual.

### Concurrency

- `update_columns` holds no engine lock between its catalog hold and its single row read
  (ADR 0019), like `update`.
- The section does no extra work: the patch's encoding and image are built in `prepare`.
  `Pending` grows by the moved images; nothing is cloned in the section.
- Readers see a patched row only through the after-image applied in the publish step, at the
  commit's visibility (invariant 2); no storage ever holds a patch.
- Key encoding is pure; the recent-change table stays owned by the section (ADR 0017).
- No new lock, lock class or publication point; the existing loom models must pass unchanged.

### Measurement

- **Item 0** (bench and counters, no format change) adds `Engine::wal_appended_bytes()` (the
  existing `Durable::appended_bytes`, `crates/nexdb-log/src/lib.rs:220`), an index counter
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
  NexDB's results are compared by decimal units.
- **Results** in `docs/experiments/phase-22-results.md`, with the Phase 21 post medians
  alongside.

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

- **Keys** (`nexdb-core`, exit 1): the order property, prefix property, round trip and
  never-panic decode as proptests over random definitions (1–4 key columns of every key type)
  and tuples, with text drawn to include `\0`, `\0\xFF`-like sequences, shared prefixes and
  the empty string. `KeyRange::from_values`: every bound kind × prefix length against a
  brute-force filter over sorted tuples; `succ` of all-`0xFF` prefixes; `is_empty`.
- **Types** (`nexdb-core`, exit 4): `admits` boundaries (±(10^p − 1), scale mismatch, the date
  and timestamp limits); `Display`/`parse_value` round trips; civil-date conversion against a
  table of known dates (leap years, 1970, 0001-01-01, 9999-12-31); `Value` order within each
  type equals numeric order; `from_physical(t, v.physical()) == v`.
- **Codec** (`nexdb-log`): round trip and never-panic proptests extended with the new values,
  data types, composite keys and patches; rejection of every non-canonical form listed in
  "Data formats"; golden bytes for a patch record and for a `CreateTable` with a composite key
  of new types; the eshop stock-decrement size (exit 5).
- **Format gate:** a v2 manifest and a format 3 WAL segment (fixtures written by the test from
  the old magic and header) make `open` return `Unsupported`, and the directory listing is
  unchanged afterwards (exit 7).
- **Engine, per storage** (`crates/nexdb-txn/tests/`, new `keys.rs` and `patch.rs`):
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
  - a WAL with a patch of a missing row (hand-built record): the row-level violation policy
    applies;
  - a persisted bitmap index whose derived-only range holds patches (one naming its column,
    one not) loads and replays, equal to a rebuild;
  - a persisted projection whose derived-only range holds a patch is rebuilt, with the reason
    in the report.
- **Model differential** (`tests/model`, `crates/nexdb-txn/tests/differential.rs`, exit 7):
  - the model gains a second table `lines(order_id Int64, line Int64, sku Text, qty Int64,
    price Decimal(12,2), day Date, at Timestamp)` keyed `(order_id, line)` beside `items`;
  - operations `Insert`/`Update`/`Delete`/`GetByPk` on composite keys, `UpdateColumns { slots }`,
    `ScanPrefix { order_id }`, `ScanRange` over two-component bounds;
  - the model orders keys by `Vec<Value>` (its own definition, not `Key`), so the differential
    also tests the encoding's order;
  - queries with filters, `GROUP BY day`, `SUM(price)`, `MIN/MAX(at)`;
  - all three storages and `NEXDB_LSM_TINY`.
- **Crash loop** (`crates/nexdb-bench/src/crash.rs`): the workload gains a composite-key table
  with the new types and `update_columns` on both tables; the campaign of exit 7.
- **Query** (`nexdb-query`): aggregate result types and `NumericOverflow` for `SUM(Decimal)`;
  `AVG(Decimal)` within the float tolerance of ADR 0010; build-time rejection of `SUM(Date)`
  and of a decimal literal at another scale; leading-key-column pushdown on a composite key
  equals the residual plan (property test over random filters).
- **Column-primary** (`column_tables.rs`): a table with all three new types and a composite key;
  zone-map exclusion on a `Date` filter; column scans equal row reads.
- **check-disallowed** (exit 4): the dispatch check reports exactly the fixture lines marked
  `// VIOLATION:`.
- **Work bound:** `update_columns` reports one read per call (`tests/work_bound.rs`).
- **Measurement:** the suite `reads` runs of exits 5, 6 and 8.

## Decisions

Taken by agent judgment under the P2 delegation; to be summarized in a P2 decision log row on
approval.

1. **One encoded `Key` everywhere** (ADR 0025), rather than `Vec<Value>` in memory and bytes in
   the LSM: one order by construction, byte hashing in the recent-change table.
2. **Text components are escaped and always terminated with `0x00 0x00`** (ADR 0025 decision 2),
   as toydb's keycode does; the single-column text key pays two bytes. The terminator's second
   byte must be below the escape's: a bare `0x00` terminator misorders `("a", n)` against
   `("a\0", m)` (the ADR has the example).
3. **`PartitionId` is deleted, not hidden** behind a private field: nothing reads it, and every
   validator's "partition is not 0" rule goes with it.
4. **`Decimal` is a scaled `i64`, precision ≤ 18** (ADR 0026), so the new types are physically
   `I64` and share FOR blocks, zone maps, kernels and the key encoding. Wider decimals wait for
   SQL (P3).
5. **Columns carry a logical `DataType`; `ColumnVec` stays physical**, instead of new
   `ColumnVec` variants: this is what makes the dispatch point single, enforced by a
   `check-disallowed` rule.
6. **Projections reject the new types** (ADR 0026 decision 6): they retire in Phase 25, and
   supporting them would touch five `nexdb-column` modules for nothing.
7. **`update_columns` is explicit; `update` keeps logging `Put`** (ADR 0027 alternative 3).
8. **Storage keeps full versions; after-images are resolved before `apply`**, live in
   `prepare` and in replay from the base that row validation already reads (ADR 0027
   decision 2). `apply` stays infallible and free of I/O.
9. **The patch rule for bitmap indexes lands here, not in Phase 24.** The changed-slot list is
   in the mutation already, and the skip is one comparison; it closes P2 exit criterion 3's
   second half for patch writes (the e-shop's only product writes after this phase). Phase 24
   keeps the general rule (full-row updates, by value comparison).
10. **A persisted projection is rebuilt, not replayed, across a patch** in its derived-only
    range: a projection needs unchanged slots that the record does not carry, and the table
    version at `ts` may already be compacted away. Bitmap indexes need no base.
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

## Open questions

Each to be resolved in the review round (by agent judgment under the delegation, or by the
user):

1. **`Value::data_type()` for a decimal.** The draft keeps the method and returns the widest
   decimal type for it, with checks moved to `DataType::admits`. The alternative is to remove
   `data_type()` and give callers `Value::kind()` (a type without parameters). Which is less
   error-prone for the eight check sites?
2. **Exit 5's 0.5 × WAL-bytes target** is computed from the mix (checkout 10 %, cart 25 %,
   price_stock 5 % of operations; ≈ 640 → ≈ 190 bytes per commit by the encoded sizes), not
   from a measurement. It is fixed before the pre runs as the decision log requires; the
   reviewer should check the arithmetic, not the outcome.
3. **Loss reports** (`lost-<first>-<k>.report`, `nexdb-log/src/recovery.rs`): if they embed
   encoded records or row ids, they are also gated by the manifest magic (they are only read
   after a manifest is chosen). To be confirmed when item 2 lands.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-22/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately
and listed in the item's notes; one that grows past it is split again and the split recorded in
the implementation notes.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Counters: `Engine::wal_appended_bytes`, index `dirty_inserts` and `Engine::index_dirty_inserts`; eshop report lines; runs `p22-pre-1..3` | Full DoD; the two report lines in a developer-VM run; pre runs in the bucket | Phase 21 closed | Pending | |
| 1 | `RowId { sequence }`, `RowId::new(s)`, `PartitionId` deleted; 8-byte row id in the codec; partition rules removed from `meta.rs`, `state.rs`, `components.rs`, `segment.rs`, `file.rs`, `log.rs`; every crate and test adapted (mechanical) | Exit 3 (`rg`); golden bytes updated; full DoD | 0 | Pending | |
| 2 | Format generation: `MANIFEST_V3_MAGIC`, `SEGMENT_FORMAT = 4`, payload `FORMAT_VERSION = 3`, refusal of v2 manifests and format 3 segments with `Unsupported`; fixtures | Format-gate tests; nothing deleted on refusal; full DoD | 1 | Pending | |
| 3 | `types.rs`: `Decimal`, `Date`, `TimestampMicros`, `DataType` variants, `PhysicalType`, `Physical`, `admits`, predicates, aggregate types, parse/display, `Value` variants and constructors, `Error::InvalidValue`; check sites switched to `admits`/`same_type` | Type unit and property tests; full DoD | 2 | Pending | |
| 4 | `Column { data_type }` with `Column::new`/`typed` (literals replaced, mechanical); `push`/`get`/`empty` through `physical`/`from_physical`; row codec value tags 6–8 and data-type encoding; dispatch check in `check-disallowed.sh` with fixture | Codec proptests and goldens; dispatch check fires on the fixture and passes on the tree | 3 | Pending | |
| 5 | New types through storage and queries: `colblock` physical encodings and zone maps; bitmap index types (`is_index_type`, `index_file.rs` tags); projections reject; kernels and binding (`SUM`/`AVG`/`MIN`/`MAX`, literal scale check) | Column-primary new-type tests; query tests; projection rejection test; exit 4 | 4 | Pending | |
| 6 | `Key` and `KeyRange` in `nexdb-core/src/key.rs` (encoding, `succ`, prefix bounds, decode, display); not yet wired | Key proptests (exit 1 order property) | 3 | Pending | |
| 7a | Composite `TableDef::primary_key: Vec<ColumnId>`, `TableDefInput`, `validate`, `evolve`, `is_key_column`, `key_of -> Key`; `put_table_def`/`get_table_def`; every single-key caller adapted to a one-element key | Schema tests; codec golden for a composite `CreateTable`; full DoD | 3, 6 | Pending | |
| 7b | `Key` through the engine: `WriteOp::Delete(Key, _)`, `Prepared.keys`, `ConflictTable`, `ConflictTarget::Key(Key)`, `Prev::key`, `TableReader::get_by_key`/`key_owner(&Key)`, reference and columnar key maps, recovery `RowLookup::key_taken(&Key)` and `OwnedPrev::key` | Engine tests unchanged and green on reference storage; conflict-table unit tests on `Key` | 7a | Pending | |
| 7c | LSM key tree on `Key` bytes: apply, `key_owner`, `get_by_key`, `key_range` byte bounds and byte cursor resume; `encode_pk`/`decode_pk` deleted | Exit 1 (`rg`); LSM-vs-reference harness; `lsm-reads`-style key range test; `NEXDB_LSM_TINY` | 7b | Pending | |
| 7d | Public API: `Txn::get_by_pk(t, &[Value])`, `KeyRange::from_values`/`prefix` in `scan_range`, `Reader::scan_range`, planner leading-column pushdown; tests, bench and model call sites adapted (mechanical) | Composite-key engine tests on all storages (exit 2); pushdown property test | 7c | Pending | |
| 8a | `MutationOp::Patch` in `record.rs`, codec (tag 2), `validate_meta` patch rules, `DurableState` patch application, `validate_commit_rows` patch rules and `ResolvedRows`, `OwnedPrev::row` | Codec proptests and patch golden; `state.rs` and recovery unit tests for patch of missing row and resolved images | 2, 7b | Pending | |
| 8b | `Txn::update_columns`, `WriteOp::Patch` and the merge table, `prepare` encoding and `Pending::images`, `Applied::row`/`changed`, every `apply` and synchronous writer on `a.row`, `Published` in subscriptions and handover | `patch.rs` engine tests (all storages); handover test; exit 5 size test | 8a | Pending | |
| 8c | Replay: `EngineReplay` keeps the base, `ReplayTarget::apply(&ResolvedRows)`; derived-only routing (index applies patches from the record, projection rebuilt with its reason); crash-loop driver with patches, composite keys and new types | Recovery tests of the test plan; crash-loop campaign (exit 7) | 8b | Pending | |
| 9 | Index writer patch rule (`apply_mutation(ts, &Applied)` skip) | Exit 6 unit tests; index differential unchanged | 8b, 0 | Pending | |
| 10 | Model: `lines` table with composite key and new types, `UpdateColumns`, `ScanPrefix`, two-component `ScanRange`, new-type queries; `EngineTarget` operations | Model differential on three storages and `NEXDB_LSM_TINY` (exit 7) | 5, 7d, 8c | Pending | |
| 11 | E-shop: `order_lines` keyed `(order_id, line)` (no `id`), `update_columns` in checkout and price_stock, `Decimal`/`Timestamp`/`Date` columns, `EMULATIONS` updated, analytics CSV in cents and day numbers, checksum by units | Exit 5 (`EMULATIONS`); `check_stock` passes; analytics checksums equal a pre-phase run on the developer VM at a small size | 7d, 8b, 9 | Pending | |
| 12 | Measurement: runs `p22-post-1..3`; `docs/experiments/phase-22-results.md` | Exits 5, 6 and 8 met, or the miss recorded and taken back to design | 10, 11 | Pending | |

Items 4–5 (types through storage) and 6–7d (keys) are independent once item 3 has landed;
the default order is the table's.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
