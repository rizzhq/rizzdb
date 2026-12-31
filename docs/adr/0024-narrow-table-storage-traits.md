# ADR-0024 — Narrow table-storage traits; commits apply only to the tables they touch

- **Status:** accepted
- **Created:** 2026-11-15
- **Amended by:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0041](0041-foundation-crate-and-index-crate.md)
- **Note:** amended and
- **Audit (2026-11-26):** Amended by [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
  delegation, P2 decision log row 11)
- **Amended:** 2026-11-26: `TableStorage` and `LsmProbe` are retired; the LSM
  table is held and called as `LsmAuthority` ([Amendments](#amendments-2026-11-26)).
- **Amended:** 2026-11-27: visibility replaces decision 1's `// probe:` lint
  ([Amendments](#amendments-2026-11-27)).
- **Related:** supersedes two rules of [ADR-0013](0013-authority-interface-and-table-storage.md) (the single trait's shape, and "every commit
  reaches every authority"); [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0023](0023-group-commit-and-watermarks.md); README invariants 1, 4, 5

## Context

[ADR-0013](0013-authority-interface-and-table-storage.md) gave every table one authority behind one trait, `Authority`. By P2 that trait has 29
methods: reads, the commit apply, GC, the checkpoint protocol, recovery and test probes
(architecture review P3). Three problems follow from it.

1. **The engine bypasses it.** Background LSM work (flushes, compactions, stalls, freezes) and
   the LSM test hooks are not in the trait. So the engine keeps a second registry of typed
   `LsmAuthority` handles (`EngineInner::lsm_tables`, `TableAuthority::lsm`), with its own lock.
   It is filled at open, at `CREATE TABLE` and in recovery, and read in eight modules. The
   read-fault test wrapper (`FaultyAuthority`) must forward all 29 methods, and it still cannot
   wrap the LSM's storage work.
2. **Every commit reaches every authority.** `Store::apply_commit` calls `apply` on every
   table, with an empty slice for the tables the commit does not touch, so that each
   authority's `applied_through` equals the last published commit. That costs O(tables) per
   commit inside the publish step, which runs in the commit section ([ADR-0023](0023-group-commit-and-watermarks.md) decision 2.4).
   For the reference and columnar authorities, each empty apply also takes a write lock. The
   e-shop has six tables, and the cost grows with every table added.
3. **Reads are row at a time.** There is no batched read, no projection and no iterator; scans
   return whole `Vec`s. `Authority::coverage().upper` doubles as each table's own
   "applied through" watermark, which only works because of problem 2.

## Decision

1. **Four production traits, plus one for background storage and one for tests**, replace
   `Authority`:
   - **`TableReader`**: snapshot reads. `get`, `multi_get` (sorted `RowId`s), `get_by_key`,
     `key_owner`, a chunked `scan` over a `RowId` range and a chunked `key_range`, both with a
     projection (whole rows, or some columns into a `Batch`) and the scan with a filter. It
     also gives the coverage lower bound `lower()`.
   - **`ApplySink`**: the write side. `allocate_sequence`, `supports_updates`, `admit_write`,
     `apply` (called only with a non-empty slice), `applied_through` and `schema_changed`.
   - **`DurableComponent`**: the manifest component. `component`, `needs_write`,
     `begin_checkpoint`, `write_checkpoint`, `installed`, `checkpoint_installed`, `end_replay`.
   - **`Gc`**: `prune`, `retained_bytes`, `live_bytes`, `retained_values`.
   - **`TableStorage`**: the background storage of an LSM table (freeze, flush, compaction,
     stall view, recovery spill). It is optional per table.
   - **`TableProbe`**: test and measurement probes (`version_count`, `key_count`, `latest`,
     the P0 `changed_after` checks, LSM hooks). It is `#[doc(hidden)] pub` in every build, like
     `TestHooks` (P2 decision log row 9). Engine code calls it only on lines marked
     `// probe:`, and `scripts/check-disallowed.sh` enforces this.
2. **One registry.** The engine holds each table as one `Table` value: the trait objects, all
   built from one implementation `Arc`, and the table's last-mutation timestamp. The values sit
   in an immutable catalog snapshot published through a root cell. `lsm_tables`,
   `TableAuthority` and `admit_lsm_write`'s typed lookup are deleted. Outside its own module and
   its constructor in `open.rs`, the engine never names `LsmAuthority`.
3. **A commit applies only to the tables it touches.** The publish step calls
   `ApplySink::apply` once per touched table, in table order, and calls nothing for the other
   tables. DDL calls no `apply`. `ALTER TABLE` still calls `schema_changed` on its own table.
   The **coverage upper bound becomes the engine's `visible_ts`** for every table: a table that
   no commit in `(applied_through, visible_ts]` touched has no version there, so a read at any
   `ts ≤ visible_ts` is exact. `ApplySink::applied_through` means "the last commit applied to
   this table". It is no longer dense, and it is never used as a read bound.
4. **Points in time chosen by the authority become explicit.** A freeze, a checkpoint capture
   and a schema change take their timestamp from the caller, which takes it from `visible_ts`
   in a drained section. They no longer use the authority's own `applied_through`, which can
   now lag `visible_ts` for a rarely written table. This keeps today's freeze points (and so
   today's `replay_from` after a flush); a freeze at the last write would still be correct,
   but would replay more WAL than needed.
5. **Synchronous representations follow the same rule.** A commit applies only the writers
   of the tables it touches, the dense coverage advance is deleted, and a representation's
   coverage upper bound is `visible_ts` while it is attached. Its `applied` is a catch-up
   position, not a read bound.
6. **The publish-step rules of [ADR-0023](0023-group-commit-and-watermarks.md) are unchanged:**
   - commits publish in `commit_ts` order;
   - the order inside a publish stays: apply, then the synchronous representations, then the
     commit stream, then `visible_ts` (Release);
   - `apply` is infallible, and an unwind poisons the engine;
   - the commit section never reads a table ([ADR-0019](0019-lock-hold-invariant.md) amendment 2);
   - drained holders see `visible_ts == assigned_ts`.

   Atomicity across tables still comes from the single `visible_ts`.

## Alternatives considered

- **Keep `Authority` and add the missing LSM methods to it.** This removes the second registry,
  but the trait grows past 40 methods, and every wrapper and test authority must implement
  storage work it does not have.
- **A typed `enum TableKind { Reference(.), Lsm(.), Columnar(.) }` instead of traits.** It is
  simple to match on, but it cannot be wrapped (the read-fault wrapper would need its own
  variant), and every new storage kind edits every match. Traits keep the wrapper composable.
  `FaultyAuthority` implements the four production traits and neither `TableStorage` nor
  `TableProbe`.
- **Keep the dense apply and make empty applies cheaper** (skip the lock, store an atomic). It
  is still O(tables) per commit in the section, and it keeps `applied_through` as a hidden read
  bound.
- **A per-table "published through" atomic that the publish step raises for all tables.** This
  is the same O(tables) cost.

## Consequences

- The publish step's apply cost depends on the tables a commit touches, not on how many tables
  exist. A one-table commit costs the same with 1 or 200 tables (tested by counting applies).
- `Engine::coverage(table)` returns `[TableReader::lower(), visible_ts]`. Unit tests that read
  an authority's own upper bound use `ApplySink::applied_through` instead.
- A clean table's checkpoint edit (`RaiseReplayFrom`) and the explicit freeze timestamps
  (decision 4) keep `replay_from` as it is today, however rarely a table is written. The crash
  loop gets a table written once and never again.
- The sequence step's schema check reads the commit section's catalog snapshot, never the
  transaction's own.
- Batched, projected and chunked reads have one place to be optimized per storage kind.
- [ADR-0013](0013-authority-interface-and-table-storage.md)'s other rules stand: one authority per table, chosen at `CREATE TABLE`;
  conflicts through the recent-change table; the reference implementation as the oracle;
  memtables and key index as part of the authority.
- On acceptance, [ADR-0013](0013-authority-interface-and-table-storage.md) gets an amendment note that points here.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The traits have grown: `TableReader` gained `index_probe` and `index_entries`; `ApplySink` gained eight ordered-index methods; `DurableComponent` gained `checkpoint_installed`; `TableStorage` gained the `backfill_*` methods; the LSM hooks moved to `LsmProbe` ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md)).
- Key parameters are `&Key` ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)). `FaultyAuthority` is now `FaultyTable`.
- "Synchronous representations" in decision 5 means bitmap indexes only ([ADR-0035](0035-resident-projections-retired.md) decision 4).
- `LsmAuthority` is the only implementor of `TableStorage` and `LsmProbe`; retiring single-implementor traits is a future item.

## Amendments (2026-11-26)

### 2026-11-26 — the single-implementor traits are retired

`TableStorage` (decision 1's background storage of an LSM table) and `LsmProbe` (the LSM test
and measurement hooks) had one implementor, `LsmAuthority`, and no test double. Both traits
are gone: `Table.storage` is `Option<Arc<LsmAuthority>>` and `TableProbe::lsm()` returns
`Option<&LsmAuthority>`, so `LsmAuthority` is `#[doc(hidden)] pub` (unnameable outside
`rizzdb-txn`), as `LsmProbe` was. Every trait method was a delegation to an inherent method
of the same name except three: `freeze(at)`, whose callers call `freeze_at`, and `row_runs`
and `index_upper_bytes`, whose bodies became inherent `pub(crate)` methods. The four
production traits (`TableReader`, `ApplySink`, `DurableComponent`, `Gc`) are unchanged,
`TableProbe` changes only in `lsm()`'s return type, and `Table::with_faults` still replaces
only the four production ones. The decision's narrow-trait rule stands for those; the LSM
table's background storage is a type, not a trait, until a second storage needs one.
Decision 2's "outside its own module and its constructor in `open.rs`, the engine never names
`LsmAuthority`" no longer holds: the registry (`table.rs`), the storage task (`storage.rs`)
and the `lsm_*` wrappers (`lsm_control.rs`) name it where they named the traits.

**Decision 1's lint no longer covers the LSM's hooks and inspection methods** (found by the
code review of this change): `Table.storage` hands engine code the whole `LsmAuthority`, so
`set_install_hook`, `set_flush_hook`, `row_runs`, `run_ids`, `status` and the compaction
steps are reachable without `.probe` on a `// probe:` line, and the same handle exposes the
four production traits of the unwrapped authority (a way around the read-fault wrapper). No
call site does either today. an earlier revision closes it with visibility (its item 8: `Table.storage`
becomes private to `table.rs` behind named delegates, as `Table.probe` does).

## Amendments (2026-11-27)

### 2026-11-27 — visibility replaces the probe lint

Decision 1's rule "engine code calls `TableProbe` only on lines marked `// probe:`, and
`scripts/check-disallowed.sh` enforces this" is replaced by visibility.
`Table.probe` and `Table.storage` are private fields of `Table`, so only `table.rs` reaches
them. Engine code calls the probe through six named delegates of `Table` (`version_count`,
`key_count`, `changed_after`, `key_changed_after`, `lsm` and, under `testing`, `sink_calls`),
and the background storage through `Table::storage`. Neither hands out the LSM table itself:
`Table::lsm` returns `LsmHooks`, which forwards the ten test and measurement methods the
`lsm_*` wrappers call, and `Table::storage` returns `LsmStorage`, which forwards the 26
background storage calls the engine makes (the storage task and stall rules, the checkpoint
capture, recovery's spill, the index build's backfill and the `lsm_*` wrappers). The hooks,
the other inspection methods and the four production traits of the unwrapped authority are not reachable
through a `Table`. Every delegate forwards with the same arguments; no call changes. The awk
probe rule, its fixture (`tests/fixtures/probe/`) and every `// probe:` marker are deleted.
`TableProbe` itself is unchanged. Decision 2's "the engine never names `LsmAuthority`" holds
again outside the registry: besides its own module, only `table.rs` (`Table::new`, the two
handles and `TableProbe::lsm`'s signature, which returns `Option<&LsmAuthority>`) and its
constructors in `open.rs` name it. `TableProbe` is a `pub` trait re-exported from the crate
root, so the type in its signature must be `pub` too: that is why `LsmAuthority` is
`#[doc(hidden)] pub` (in a private module, so not nameable outside the crate).

A consequence: decision 1's per-use justification is no longer demanded. Any engine module may
call the `Table` delegates and `Table::lsm()` (and `Table::storage`) without a marker; what
they reach is bounded by what the delegates and the two handles forward, and review, not a
lint, guards new uses.

## Amendments (2026-11-28)

### 2026-11-28 — a narrower read contract for the index code

The index code (the end-of-replay settle of a loaded index and the handover build's row loop)
no longer calls `TableReader` itself: it reads through `RowSource` (`row`, `rows`, `columns`,
with a chunk cursor `RowChunks`), defined beside the index code and moving with it to
`rizzdb-index` ([ADR-0041](0041-foundation-crate-and-index-crate.md)
decision 5). The engine implements it for `dyn TableReader` in `table.rs`, one call of the
same reader method each (`get`; a whole-table `scan` with `Projection::Rows`; a projected
`multi_get`); the settle and the build are generic over it, so no call gains dynamic dispatch.
The four production traits are unchanged; `RowSource` is not a storage trait (no storage
implements it) but a view of `TableReader` for code that must not name the engine. The data
types that `Gc::retained_values` and `ApplySink::apply` name (`RetainedValues`,
`RetainedBatch`, `IndexDelta`) are defined beside the index code since cut B4 and re-exported
from `authority`; the amendment for their change of crate follows with the move.

### 2026-11-29 — I3: the read contract and the keep-set types change crate

`RowSource`, `RowChunks` and
`RowChunk` are `rizzdb_index::source`, and `RetainedValues` and `RetainedBatch` (which
`Gc::retained_values` returns) are `rizzdb_index::keep`, unchanged; `authority` keeps
re-exporting the two data types, so the storage traits and the three storages that build
them are unchanged. `IndexDelta` follows with the ordered core (I4).

### 2026-11-29 — I4: `IndexDelta` changes crate

In the commit that moves it: `IndexDelta`, which `ApplySink::apply`
names through `Applied`, is `rizzdb_index::ordered::IndexDelta`, unchanged; `authority` keeps
re-exporting it, so the trait and the three storages are unchanged.

### 2026-12-18

Moved the storage traits (`TableReader`, `ApplySink`, `DurableComponent`, `Gc`, `TableProbe`) and
table authorities (`LsmAuthority`, plus test-only `RefAuthority`) out of `rizzdb-txn` into
`crates/rizzdb-store` ([ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)), and narrowed `TableReader` from 20 methods (25 prior to
[ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)) to 11 orthogonal methods (`lower`, `get`, `multi_get`, `scan`, `scan_columns_owned`,
`index_get`, `index_probes`, `index_entries`, `index_entries_count`, `index_range`, `estimate`),
with `TableReaderExt::index_probe` (and an inherent `dyn TableReader::index_probe`) as a single-key
convenience helper. `rizzdb-txn` keeps `Table`, `LsmStorage`, `EphemeralTable` (for staged DDL
without `RefAuthority`), and the `ReaderSource` orphan-rule bridge to `rizzdb-index`.
