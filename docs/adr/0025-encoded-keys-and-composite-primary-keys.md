# ADR-0025 — Encoded keys, composite primary keys and a `RowId` without a partition

- **Status:** accepted
- **Created:** 2026-11-15
- **Amends:** [ADR-0004](0004-timestamps-and-identifiers.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0010](0010-scalar-data-types.md), [ADR-0013](0013-authority-interface-and-table-storage.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0024](0024-narrow-table-storage-traits.md)
- **Amended by:** [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0127](0127-native-interval-and-time-types.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

## Context

A table has one primary-key column of type `Int64`, `Text` or `Bool` (`TableDef::primary_key:
ColumnId`). Keys travel through the engine as `Value`s: `KeyRange` bounds, `TableReader::key_owner`
and `get_by_key`, the recent-change table (`HashMap<Value, Timestamp>`), `WriteOp::Delete`,
`Applied::prev.key`, the reference authority's `BTreeMap<Value, BTreeSet<RowId>>`, and the
recovery lookups. Only the LSM key tree encodes them, in `rizzdb_lsm::key::encode_pk`, as bytes
whose order equals `Value` order for one key type; a text key is its raw UTF-8 bytes.

Composite keys are required by relational schemas such as order lines keyed by `(order, line)` rather than
synthetic integer packing (`order * 8 + line`). Ordered secondary indexes
(encoded key → `RowId`) from the same mechanism, and they are composite by nature. Raw UTF-8
bytes do not compose: `("a", x)` and `("a\0", y)` cannot be ordered by concatenation, because
the boundary between the components is lost.

Separately, `RowId` carries `partition_id: PartitionId`, which is always zero because tables are
unpartitioned. It costs four bytes in every encoded row id and a "partition is not 0" rule in
every validator (`meta.rs`, `state.rs`, `components.rs`, `segment.rs`), and it leaks into the
public API in about 140 places.

## Decision

1. **One key type.** `rizzdb_core::Key` is an immutable byte string (`Arc<[u8]>`) holding the
   **order-preserving (memcomparable) encoding** of one value per key column, in key order. Byte
   comparison of two keys of one table equals the lexicographic comparison of their value
   tuples under `Value`'s order. Every engine path that today holds a key as a `Value` holds a
   `Key`: the recent-change table, `WriteOp::Delete`, `Prev::key`, `TableReader::get_by_key` /
   `key_owner`, `KeyRange`, the reference and columnar key maps, the LSM key tree, and the
   recovery lookups. `rizzdb_lsm::key::encode_pk` / `decode_pk` are deleted; the encoding lives
   only in `rizzdb-core` (`key.rs`).
2. **Encoding of a component** (one per key column; no type tag, since the table's definition
   fixes each column's type; the column is NOT NULL):
   - `Int64`, and every type stored as a 64-bit integer ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md): `Decimal`, `Date`,
     `Timestamp`): 8 bytes big-endian of `(v as u64) ^ (1 << 63)`.
   - `Bool`: one byte, `0x00` or `0x01`.
   - `Text`: the UTF-8 bytes with every `0x00` written as `0x00 0xFF`, then the terminator
     `0x00 0x00`. Every text component is terminated, the last one too.

   A component's encoding is prefix-free, so the encoding of a key prefix `(v1, …, vk)` is a
   byte prefix of the encoding of every key that extends it, and comparison never reads past a
   component boundary into the next one. The terminator's second byte (`0x00`) is below the
   escape's (`0xFF`), so a string sorts before every string it is a proper prefix of. (A bare
   `0x00` terminator would not do: `("a", n)` against `("a\0", m)` would compare the first byte
   of `n` with `0xFF`.)

   Reserved for later work and not implemented here: a nullable component is prefixed with
   `0x00` (NULL, nothing follows) or `0x01` (present); a `Float64` component is the IEEE bits
   with the sign bit flipped for non-negative values and all bits flipped for negative ones.
3. **Composite primary keys.** `TableDef::primary_key` becomes `Vec<ColumnId>`: 1 to 16
   distinct, live, NOT NULL columns, each of a key type (`Int64`, `Bool`, `Text`, `Decimal`,
   `Date`, `Timestamp`). No key column can be dropped or changed. Uniqueness, the key-conflict
   rule of first-committer-wins ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0017](0017-conflict-table-and-two-horizons.md)) and the "primary key must not change" rule of
   updates apply to the whole key.
4. **Key ranges are ranges of encoded keys.** `KeyRange { lower: Bound<Key>, upper: Bound<Key> }`
   is built from value tuples of length 1 to the key's arity: a bound on a prefix means the
   bound on every key extending it (`Included(p)` as a lower bound includes all of `p`'s
   extensions, `Excluded(p)` as an upper bound excludes them, and the other two sides use the
   prefix's successor). When the prefix's encoding is all `0xFF` it has no successor: as an
   `Included` upper bound that is `Unbounded`, and as an `Excluded` lower bound the range is
   empty. `KeyRange` stays in `rizzdb-core/src/range.rs`; `Key` is in `key.rs`. A prefix range (`KeyRange::prefix`) is "all keys starting with these
   values", which is how order lines of one order are read.
5. **`RowId` loses its partition.** `RowId { sequence: u64 }`, constructed with
   `RowId::new(sequence)`, encoded as 8 bytes. `PartitionId` is deleted from `rizzdb-core`. When
   partitions are added in the future, they get their own identity in a new ADR; nothing persisted
   now depends on their absence except the row-id encoding, which that ADR will version.
6. **Clean format break (no legacy migration):** the key-tree key bytes (text keys now escaped and
   terminated), the row-id encoding and the catalog's primary-key field change. A database of
   an earlier format is refused at open with `Unsupported`.

## Alternatives considered

- **Keep keys as `Value` tuples (`Vec<Value>`) in the engine and encode only in the LSM.**
  Every hash and comparison would walk the tuple and clone `Arc<str>`s; the reference authority
  and the LSM would order keys by two different definitions, which the differentials would have
  to keep equal forever. One encoding, used everywhere, makes "key order" a byte order by
  construction.
- **A type tag per component (self-describing tuple layer).** It makes keys self-describing, but
  the table's definition already fixes the types, and the tag costs a byte per component on
  every key.
- **Length-prefixed text components.** They are not order-preserving (a longer string with a
  smaller first byte sorts after a shorter one).
- **Concatenate the key columns' values into one synthetic column** (what the benchmark does
  today). Not expressible for text, and it pushes the work onto every application.
- **Keep `PartitionId` as a reserved zero.** It keeps four bytes per row id and a validator
  rule per format for a feature that has no design yet; the plan removes it from the public API
  "until partitions exist".

## Consequences

- `TableReader::get_by_key`, `key_owner` and `key_range` ([ADR-0024](0024-narrow-table-storage-traits.md)) take `&Key` and
  `&KeyRange` of encoded keys; `ConflictTarget::Key` holds a `Key` (decoded for display with the
  table's definition).
- Key hashing and comparison are byte operations. A text key costs two bytes more than today
  (the terminator), plus one per embedded NUL. A `Key` is one `Arc<[u8]>` allocation, shared by
  reference count; an inline representation for short keys is the recorded alternative if the
  allocation shows in commit latency.
- the earlier secondary indexes reuse the encoding and the prefix-range rule; their nullable and
  float components are already specified (decision 2).
- The query planner pushes predicates on the **leading** key column into a key range (a
  one-component prefix bound). Multi-column range bounds over trailing key components are left to the SQL planner.
- README's illustrative `RowId { partition_id, sequence }` stays illustrative; invariant 4 is
  unchanged (the sequence is still independent of physical location).

## Amendments

### 2026-11-26

Changes from the initial decision:

- `Key` is not always an `Arc<[u8]>`: it is inline up to `Key::INLINE` = 22 bytes and shared above that.
- Nullable and `Float64` key components are implemented for ordered-index keys only ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 2).

### 2026-11-26

Decision 6's "refused at open with `Unsupported`" no longer holds: a manifest, WAL segment or
record payload of another format is refused with `Error::UnsupportedFormat { file, kind, found,
expected }` ([ADR-0036](0036-manifest-edit-log.md)).

### 2026-12-07

Ordered-index keys ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)) now support per-column `DESC` sort direction in
`crates/rizzdb-core/src/key.rs`: a `DESC` component bitwise-inverts every encoded byte (`!b`)
while preserving prefix-free framing, and nullable `DESC` `NULL`s encode as `0xFF` (sorting last
in forward `DESC` scans and first in reverse `ASC` scans, matching `Order::Desc`). Primary keys
remain ascending.

### 2026-12-11

Decision 3 is amended by [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md): `TableDef::primary_key` now permits `0` to `16` columns
(empty for tables without a primary key), persisted via additive `CATALOG_KIND_VERSION_5`.
`Key::of_row` and `TableDef::key_of` return `Option<Key>` (`None` when keyless), and `Key::encode`
rejects keyless tables with `Error::InvalidQuery`.

### 2026-12-13

Caps stored encoded primary-key and ordered-index keys at `MAX_ENCODED_KEY_BYTES = 16 * 1024` (16 KiB) in `rizzdb-core::key::check_encoded_key_len`, rejecting oversized keys with `Error::InvalidValue` on all write and index-creation paths (`TableDef::check_row`, `Txn::insert*`, `Txn::update*`, `bulk_load`, transactional `create_index`, online `BuildJob` backfill, and `Txn::commit`). Because LSM run metadata stores `min_key` and `max_key` inside the manifest (`MAX_MANIFEST_LEN = 64 MiB`), bounding stored key length guarantees that valid committed rows cannot permanently brick flushing, checkpointing, or recovery. Read/lookup probe key encoding (`Key::encode`, `Key::encode_index_prefix`) remains unrestricted so queries with oversized literals cleanly return no match.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Caps encoded primary keys at `MAX_ENCODED_KEY_BYTES - 8` (`16,376` bytes) to accommodate the 8-byte `RowId` suffix in `Tree::Index(pk_id)`.

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Encodes `DataType::Uuid` keys as 16-byte big-endian RFC 4122 bytes via `PhysicalType::I128`.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Adds prefix-free order-preserving key encoding for `DataType::Array(T)` (`T != Json`) matching PostgreSQL `array_cmp` (`NULLS LAST`).

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Adds sign-flipped 8-byte `DataType::Time` key encoding and 16-byte `span_micros` ordered-index key encoding for `DataType::Interval`.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Encodes `DataType::Enum` keys as 8-byte sign-flipped big-endian gap-spaced `sort_order: i64` values preserving definition order.
