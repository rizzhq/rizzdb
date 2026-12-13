---
id: ADR-0025
title: "Encoded keys, composite primary keys and a `RowId` without a partition"
status: accepted
created: 2026-11-15
amended-by: [ADR-0029]
note: "(Phase 22); amended in Phase 29a (another format is `UnsupportedFormat`)"
issues: [ISS-b5rm, ISS-6xww]
---

# ADR-0025 — Encoded keys, composite primary keys and a `RowId` without a partition

- **Status:** Accepted (2026-11-15, with the Phase 22 spec after two agent review rounds;
- **Audit (2026-11-26):** Amended by ADR-0029 and P2 decision log row 18. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
  agent judgment under the P2 delegation)
- **Amended:** 2026-11-26, Phase 29a: databases of an earlier format are refused with
  `Error::UnsupportedFormat { file, kind, found, expected }` ([Amendments](#2026-11-26-phase-29a)).
- **Date:** 2026-11-15
- **Phase / spec:** [phase-22-keys-and-types](../archive/phases/phase-22-keys-and-types.md)
- **Related:** replaces the key-tree key encoding of the Phase 13b spec ("Entries and key
  encoding", ADR-0014) and the single-column primary-key rule of ADR-0010; amends the key
  signatures of ADR-0024 (`get_by_key`, `key_owner`, `key_range`) and the key part of ADR-0017's
  recent-change table; ADR-0004; README invariants 1 and 4

## Context

A table has one primary-key column of type `Int64`, `Text` or `Bool` (`TableDef::primary_key:
ColumnId`). Keys travel through the engine as `Value`s: `KeyRange` bounds, `TableReader::key_owner`
and `get_by_key`, the recent-change table (`HashMap<Value, Timestamp>`), `WriteOp::Delete`,
`Applied::prev.key`, the reference authority's `BTreeMap<Value, BTreeSet<RowId>>`, and the
recovery lookups. Only the LSM key tree encodes them, in `rizzdb_lsm::key::encode_pk`, as bytes
whose order equals `Value` order for one key type; a text key is its raw UTF-8 bytes.

The e-shop needs composite keys. Order lines are keyed by `(order, line)`; Phase 18 emulates it
as `order * 8 + line` (results, emulation list). Phase 23 builds ordered secondary indexes
(encoded key → `RowId`) from the same mechanism, and they are composite by nature. Raw UTF-8
bytes do not compose: `("a", x)` and `("a\0", y)` cannot be ordered by concatenation, because
the boundary between the components is lost.

Separately, `RowId` carries `partition_id: PartitionId`, which is always zero (P0 has no
partitions). It costs four bytes in every encoded row id and a "partition is not 0" rule in
every validator (`meta.rs`, `state.rs`, `components.rs`, `segment.rs`), and it leaks into the
public API in about 140 places (architecture review P7).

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
   - `Int64`, and every type stored as a 64-bit integer (ADR-0026: `Decimal`, `Date`,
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

   Reserved for Phase 23 and not implemented here: a nullable component is prefixed with
   `0x00` (NULL, nothing follows) or `0x01` (present); a `Float64` component is the IEEE bits
   with the sign bit flipped for non-negative values and all bits flipped for negative ones.
3. **Composite primary keys.** `TableDef::primary_key` becomes `Vec<ColumnId>`: 1 to 16
   distinct, live, NOT NULL columns, each of a key type (`Int64`, `Bool`, `Text`, `Decimal`,
   `Date`, `Timestamp`). No key column can be dropped or changed. Uniqueness, the key-conflict
   rule of first-committer-wins (ADR-0005, ADR-0017) and the "primary key must not change" rule of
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
   partitions exist (P3 or later), they get their own identity in a new ADR; nothing persisted
   now depends on their absence except the row-id encoding, which that ADR will version.
6. **No compatibility** (P2 decision D2): the key-tree key bytes (text keys now escaped and
   terminated), the row-id encoding and the catalog's primary-key field change. A database of
   an earlier format is refused at open with `Unsupported` (Phase 22 spec, "Data formats").

## Alternatives considered

- **Keep keys as `Value` tuples (`Vec<Value>`) in the engine and encode only in the LSM.**
  Every hash and comparison would walk the tuple and clone `Arc<str>`s; the reference authority
  and the LSM would order keys by two different definitions, which the differentials would have
  to keep equal forever. One encoding, used everywhere, makes "key order" a byte order by
  construction.
- **A type tag per component (FoundationDB tuple layer).** It makes keys self-describing, but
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

- `TableReader::get_by_key`, `key_owner` and `key_range` (ADR-0024) take `&Key` and
  `&KeyRange` of encoded keys; `ConflictTarget::Key` holds a `Key` (decoded for display with the
  table's definition).
- Key hashing and comparison are byte operations. A text key costs two bytes more than today
  (the terminator), plus one per embedded NUL. A `Key` is one `Arc<[u8]>` allocation, shared by
  reference count; an inline representation for short keys is the recorded alternative if the
  allocation shows in commit latency (Phase 22 spec, decision 16).
- Phase 23's secondary indexes reuse the encoding and the prefix-range rule; their nullable and
  float components are already specified (decision 2).
- The query planner pushes predicates on the **leading** key column into a key range (a
  one-component prefix bound). Ranges over later components are a P3 planner concern.
- README's illustrative `RowId { partition_id, sequence }` stays illustrative; invariant 4 is
  unchanged (the sequence is still independent of physical location).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- `Key` is not always an `Arc<[u8]>`: it is inline up to `Key::INLINE` = 22 bytes and shared above that (Phase 23 item 13b, P2 decision log row 18).
- Nullable and `Float64` key components are implemented for ordered-index keys only (ADR-0029 decision 2).

### 2026-11-26, Phase 29a

Decision 6's "refused at open with `Unsupported`" no longer holds: a manifest, WAL segment or
record payload of another format is refused with `Error::UnsupportedFormat { file, kind, found,
expected }` ([Phase 29a spec](../archive/phases/phase-29a-deletion.md), "Format check"; see ADR-0036 and
0018).

### 2026-12-07, ISS-0134

Ordered-index keys (`ADR-0029`) now support per-column `DESC` sort direction in
`crates/rizzdb-core/src/key.rs`: a `DESC` component bitwise-inverts every encoded byte (`!b`)
while preserving prefix-free framing, and nullable `DESC` `NULL`s encode as `0xFF` (sorting last
in forward `DESC` scans and first in reverse `ASC` scans, matching `Order::Desc`). Primary keys
remain ascending.

### 2026-12-11, ISS-b5rm

Decision 3 is amended by `ADR-0059`: `TableDef::primary_key` now permits `0` to `16` columns
(empty for tables without a primary key), persisted via additive `CATALOG_KIND_VERSION_5`.
`Key::of_row` and `TableDef::key_of` return `Option<Key>` (`None` when keyless), and `Key::encode`
rejects keyless tables with `Error::InvalidQuery`.

### 2026-12-13, ISS-6xww

Caps stored encoded primary-key and ordered-index keys at `MAX_ENCODED_KEY_BYTES = 16 * 1024` (16 KiB) in `rizzdb-core::key::check_encoded_key_len`, rejecting oversized keys with `Error::InvalidValue` on all write and index-creation paths (`TableDef::check_row`, `Txn::insert*`, `Txn::update*`, `bulk_load`, transactional `create_index`, online `BuildJob` backfill, and `Txn::commit`). Because LSM run metadata stores `min_key` and `max_key` inside the manifest (`MAX_MANIFEST_LEN = 64 MiB`), bounding stored key length guarantees that valid committed rows cannot permanently brick flushing, checkpointing, or recovery. Read/lookup probe key encoding (`Key::encode`, `Key::encode_index_prefix`) remains unrestricted so queries with oversized literals cleanly return no match.

