# 0027. Partial-column update records

- **Status:** Proposed
- **Date:** 2026-11-15
- **Phase / spec:** [phase-22-keys-and-types](../specs/phase-22-keys-and-types.md)
- **Related:** ADR 0002 (logical WAL), 0005 (first-committer-wins), 0016 (synchronous
  representations), 0018 (WAL format), 0020 (schema evolution), 0022 (persisted
  representations), 0023 (publish step), 0024 (`ApplySink::apply`); README invariants 1, 2, 3, 7

## Context

A WAL commit record carries, per mutated row, `MutationOp::Put(full after-image)` or
`Delete` (ADR 0002). A stock decrement therefore logs the whole product row: about 20 integer
attributes, a name and a JSON description, roughly 500 encoded bytes, to change one 9-byte
value. Phase 18 lists it as an emulation ("stock decrement rewrites the whole product row";
price changes likewise). The full image also tells every representation that "the row
changed" without saying which columns: a bitmap index on `brand` re-derives a row whose stock
moved (Phase 18 finding 2: every product write dirties all six facet indexes).

## Decision

1. **A third mutation op, `Patch`.** `MutationOp::Patch(Vec<(ColumnId, Value)>)`: the new
   values of the changed slots only, strictly ascending by slot, non-empty, no primary-key
   slot (ADR 0025), no dropped slot, each admitted by its column's type (ADR 0026) and
   nullability. A patch means "the row's previous version with these slots replaced". It is
   produced only by the new `Txn::update_columns`; `Txn::update` keeps logging `Put`.
2. **The after-image is resolved before storage sees the mutation.** Table storage keeps full
   row versions; no storage stores or merges patches. The full after-image of a patch is
   `def.conform(base)` with the patch's slots replaced, where `base` is the version the patch
   supersedes and `def` the table's definition at the record's catalog version:
   - **Live commits:** the transaction computes it when `update_columns` is called, from the
     version it read at `read_ts` (and its own earlier writes). First-committer-wins makes that
     version the superseded one, and the shape check (`SchemaChanged`, ADR 0020) makes `def`'s
     shape the snapshot's. The publish step hands it to `ApplySink::apply` and to the
     representation writers with the record.
   - **Replay:** recovery's row validation already reads the superseded version at the table's
     `applied_through` for every update (`RowLookup::live`); it keeps that row and resolves the
     after-image from it. A patch whose row is missing at `ts − 1` violates a row-level rule
     (like a delete of a missing row).
   Both paths compute the same image from the same version, so every access path sees the
   same row (invariant 1), and recovery reconstructs it from authoritative storage
   (invariant 3).
3. **Representations see which columns changed.** `Applied` carries the after-image and, for a
   patch, its slot list. A bitmap index whose column is not in a patch's slots ignores the
   mutation (no dirty entry, no code change): the indexed value is unchanged by definition.
   A patch that names the column dirties the row as a put does today.
4. **Derived replay and catch-up.** A persisted bitmap index (ADR 0022) replaying a record its
   table does not replay applies a patch from the record alone (decision 3). A persisted
   projection cannot (it needs the other projected slots), so recovery rebuilds a persisted
   projection whose derived replay range contains a patch of its table, through Phase 14's
   rebuild path. Commit-stream subscriptions (index and projection builds, ADR 0016) receive
   the resolved after-images with each record.
5. **Format** (no compatibility, D2): mutation op tag 2, `count: u32`, then per slot
   `column: u16` and the value. It is part of WAL payload format 3 (Phase 22 spec).

## Alternatives considered

- **Patches in storage (version chains of deltas, as in DuckDB's update segments or TiFlash's
  delta layer).** Saves memtable and run bytes too, but every read path (point, multi-get,
  scan, column scan, compaction) would merge patch chains, and GC would have to keep bases.
  That belongs with the column format v2 (Phase 25), if measurement asks for it.
- **The after-image in the WAL and the patch alongside it.** No smaller WAL, which is the
  point.
- **Diff every `Txn::update` into a patch automatically.** Possible later, behind the same
  record. An explicit call keeps today's `update` semantics and makes the record form
  predictable in tests and benchmarks.
- **Commutative deltas (`stock -= 3`) that do not conflict.** Avoids conflicts between
  concurrent checkouts of one product, but changes snapshot isolation's first-committer-wins
  rule for those rows (escrow semantics). Out of P2; a patch here is an absolute value and
  conflicts at row level like any update.
- **Resolve replayed patches inside `ApplySink::apply`.** `apply` is infallible and runs in the
  publish step; a base read there would do I/O in the commit section. Recovery already reads
  the base, outside any apply.

## Consequences

- A stock decrement logs about 30 bytes instead of about 500; price and stock changes leave the
  five unrelated facet indexes clean (P2 exit criterion 3, second half, for patch writes; a
  full-row `update` still dirties every index until Phase 24's value comparison).
- Recovery's `RowLookup::live` returns the superseded row, not only its length and key.
- A persisted projection is rebuilt instead of replayed when a patch is in its range; this
  goes away with projections in Phase 25.
- Memtables and runs still hold full rows, so write amplification below the WAL is unchanged.
