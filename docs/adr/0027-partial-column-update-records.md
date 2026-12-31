# ADR-0027 — Partial-column update records

- **Status:** accepted
- **Created:** 2026-11-15
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)
- **Amended by:** [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0031](0031-bitmap-dirty-only-on-change.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0022](0022-persisted-representations.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0024](0024-narrow-table-storage-traits.md)

## Context

A WAL commit record carries, per mutated row, `MutationOp::Put(full after-image)` or
`Delete` ([ADR-0002](0002-logical-only-wal.md)). A stock decrement therefore logs the whole product row: about 20 integer
attributes, a name and a JSON description, roughly 500 encoded bytes, to change one 9-byte
value. an earlier revision lists it as an emulation ("stock decrement rewrites the whole product row";
price changes likewise). The full image also tells every representation that "the row
changed" without saying which columns: a bitmap index on `brand` re-derives a row whose stock
moved.

## Decision

1. **A third mutation op, `Patch`.** `MutationOp::Patch { base_ts, slots }`: `base_ts` is the
   commit timestamp of the version the patch supersedes, and `slots` the new values of the
   changed slots only, strictly ascending by slot, non-empty, no primary-key
   slot ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)), no dropped slot, each admitted by its column's type ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)) and
   nullability. A patch means "the row's previous version with these slots replaced". It is
   produced only by the new `Txn::update_columns`; `Txn::update` keeps logging `Put`.
2. **The after-image is resolved before storage sees the mutation.** Table storage keeps full
   row versions; no storage stores or merges patches. The full after-image of a patch is
   `def.conform(base)` with the patch's slots replaced, where `base` is the version the patch
   supersedes and `def` the table's definition at the record's catalog version:
   - **Live commits:** the transaction computes it when `update_columns` is called, from the
     version it read at `read_ts` (and its own earlier writes). First-committer-wins makes that
     version the superseded one, and the shape check (`SchemaChanged`, [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)) makes `def`'s
     shape the snapshot's. The publish step hands it to `ApplySink::apply` and to the
     representation writers with the record.
   - **Replay:** recovery's row validation already reads the superseded version at the table's
     `applied_through` for every update (`RowLookup::live`); it keeps that row and its commit
     timestamp, **checks that the timestamp equals the patch's `base_ts`**, and resolves the
     after-image from it. A patch whose row is missing at `ts − 1`, or whose live version is
     not `base_ts`, violates a row-level rule (like a delete of a missing row). The check makes
     the base read verifiable instead of resting on the replay routing and every storage's
     `applied_through` being exact.
   Both paths compute the same image from the same version, so every access path sees the
   same row (invariant 1), and recovery reconstructs it from authoritative storage
   (invariant 3).
3. **Representations see which columns changed.** `Applied` carries the after-image and, for a
   patch, its slot list. A bitmap index whose column is not in a patch's slots ignores the
   mutation (no dirty entry, no code change): the indexed value is unchanged by definition.
   A patch that names the column dirties the row as a put does today.
4. **Loaded representations, derived replay and catch-up.** Loaded persisted representations
   ([ADR-0022](0022-persisted-representations.md)) receive every record above their own `replay_from` together with the after-images
   recovery resolved for it. Where the table also replays the record, every patch has an
   image, and a loaded projection or index applies it as the live path does. Where only the
   representation replays it (derived-only), no image exists: a bitmap index applies a patch
   from the record alone (decision 3); a projection cannot (it needs the other projected
   slots), so its writer fails at that record and recovery's existing failure path drops and
   rebuilds it, with the reason "patch in derived replay". Commit-stream
   subscriptions (index and projection builds, [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)) receive the resolved after-images with
   each record.
5. **Format** (no compatibility, D2): mutation op tag 2, `base_ts: u64`, `count: u32`, then
   per slot `column: u16` and the value. A one-slot `Int64` patch is 36 bytes with its
   mutation header. It is part of WAL payload format 3.

## Alternatives considered

- **Patches in storage (version chains of column deltas or delta-merge layers).** Saves memtable
  and run bytes too, but every read path (point, multi-get,
  scan, column scan, compaction) would merge patch chains, and GC would have to keep bases.
  That belongs with the column format v2, if measurement asks for it.
- **The after-image in the WAL and the patch alongside it.** No smaller WAL, which is the
  point.
- **Diff every `Txn::update` into a patch automatically.** Possible later, behind the same
  record. An explicit call keeps today's `update` semantics and makes the record form
  predictable in tests and benchmarks.
- **Commutative deltas (`stock -= 3`) that do not conflict.** Avoids conflicts between
  concurrent checkouts of one product, but changes snapshot isolation's first-committer-wins
  rule for those rows (escrow semantics). Out of P2; a patch here is an absolute value and
  conflicts at row level like any update.
- **A patch without `base_ts`.** Eight bytes smaller, and correct whenever replay reads the
  base at the right timestamp, which the routing argument says it does. But a mistake there
  (a `replay_from` off by one, an `applied_through` that is not exact for some storage, a
  derived-only record taken for a replayed one) would not fail: it would resolve a different
  row than the one committed and apply it everywhere, silently breaking invariant 1. With
  `base_ts` the same mistake is a reported violation.
- **Resolve replayed patches inside `ApplySink::apply`.** `apply` is infallible and runs in the
  publish step; a base read there would do I/O in the commit section. Recovery already reads
  the base, outside any apply.

## Consequences

- A stock decrement logs 36 bytes instead of about 528; price and stock changes leave the
  five unrelated facet indexes clean.
- Recovery's `RowLookup::live` returns the superseded row, not only its length and key.
- A persisted projection is rebuilt instead of replayed when a patch reaches it in a
  derived-only record; this goes away with projections.
- Memtables and runs still hold full rows, so write amplification below the WAL is unchanged.

## Amendments

### 2026-11-26

Changes from the initial decision:

- A patch that names an indexed column dirties the row only when the indexed code changes, per position ([ADR-0031](0031-bitmap-dirty-only-on-change.md) decision 1, [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)).
- The projection parts of decision 4 are removed ([ADR-0035](0035-resident-projections-retired.md)).
- The WAL payload format is 6, not 3; the op tag is unchanged.
- `Applied` also carries the index deltas ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 5).

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Computes derived-index signed `Add`/`Remove` deltas from transaction old/new images and replays WAL above each index's `.seg` `replay_from`.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Allows `MutationOp::Patch` slots above 4 KiB to carry 24-byte out-of-row `BlobRef` descriptors resolved lazily on projected reads.

### 2026-12-30 — [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

Checks `IndexDef::referenced_columns()` across key expressions and `WHERE` predicates when applying `MutationOp::Patch` updates.
