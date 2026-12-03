# Phase 14 — Persisted representations and WAL retention

- **Status:** Implemented (2026-11-13; approved 2026-11-03, agent judgment; P1 delegated by the
  user 2026-11-02, the rest of P1 on 2026-11-13; two agent review rounds, Review log). Results
  in [phase-14-results](../experiments/phase-14-results.md).
- **Plan section:** [P1 plan](../p1-plan.md), Phase 14; P1 exit criteria 6 (recovery loads
  representations) and 2 (data 4× the memory budget, row-primary tables, with a projection and
  an index: completes the Phase 13 narrowing); input to 5 (write amplification with persisted
  representations) and 4 (lock holds); 1 and 8 kept
- **ADRs:** 0022 (persisted representations; accepted with this spec, amendments below); relies
  on 0018 as accepted by 13a and amended by 13b item 9 (components, manifest, recovery v2, WAL
  retention), 0016 as amended by Phase 11 (single writer, root cells, lifecycle, handover),
  0014 as amended by 13b (LSM tables, rule A: held memtables), 0008 with its Phase 7c amendment
  (superset, dirty set D, exactness outside D), 0007 (segment at `T0` plus delta), 0019 (lock
  holds), 0020 (stable `ColumnId`s, schema version in persisted formats)
- **RFC:** [0001](../rfcs/0001-storage-engine.md) section 8.6
- **Inputs:** specs of [Phase 11](phase-11-synchronous-maintenance.md) (delta log, generation
  swaps, index root, handover), [13a](phase-13a-manifest-v2-and-recovery-v2.md) (manifest v2,
  derived kind 4, recovery v2, re-persist, lease) and [13b](phase-13b-lsm-row-store.md)
  (LSM, rule A, 4× run, write amplification, retro);
  [Phase 13 results](../experiments/phase-13-results.md); code in `crates/rizzdb-txn/src/`
  (`synchronous.rs`, `handover.rs`, `projection.rs`, `index.rs`, `pbitmap.rs`, `recovery.rs`,
  `lib.rs`), `crates/rizzdb-log/src/` (`components.rs`, `manifest.rs`, `checkpoint.rs`,
  `recovery.rs`, `files.rs`), `crates/rizzdb-column/src/` (`segment.rs`, `log.rs`, `view.rs`)
- **Size:** L (ten work items, 1–9 with 5 split; the P1 plan's M was set before the format and streaming-build
  work was known, review finding 7)

## Goal and exit criteria

Projections of row-primary tables and bitmap indexes become **manifest components** with their
own files and `replay_from`. A checkpoint persists an attached representation from its own
covered root at the checkpoint timestamp; recovery loads the files, replays the WAL after each
component's `replay_from` into it and attaches it at open, so no representation with a
persisted entry is rebuilt. WAL retention covers the persisted components and composes with the
LSM tables' held memtables (13b item 9); a representation that is not attached at a checkpoint
drops out of retention as `rebuild-required`.

Every measured criterion carries a back-of-envelope estimate, made before implementation (13b
retro: "measure exit criteria before the last item"; item 7 measures each one once before the
crash campaign).

1. **Formats.** The segment file (`<id>.seg`), the index file (`<id>.idx`) and manifest entry
   kind 5 round-trip (proptests over random projections of every data type, empty and
   one-row segments, Text columns with empty and 64 KiB strings, indexes with 0–10 000 values
   and dirty sets); every truncation and every single-bit flip of a file is rejected naming the
   check (`CheckpointCorrupted { file, reason }`); every decode rule below is violated once by a
   crafted file or manifest with valid CRCs and rejected naming the rule. A 13b manifest (derived
   entries kind 4 only) decodes unchanged.
2. **Checkpoints persist attached representations by rule.** For each projection and index in
   the catalog at the checkpoint timestamp `C`, the installed manifest's entry is exactly the
   decision table under "Checkpoint decisions" (write, raise, keep, rebuild-required), tested
   case by case. **Content equality** (13a's check, extended): after every checkpoint of the
   crash loop and the interleaving tests, decoding a written segment file gives exactly the
   projection of the shadow state at its `written_at`, and decoding a written index file gives
   bitmaps that hold every row's value at `written_at`, exact for every row outside its D, and
   every row of D has a committed mutation at or below `written_at` in the shadow history. Must fail when the capture takes
   the root outside the commit section (checked once by hand, recorded in the implementation
   notes).
3. **Recovery loads representations (P1 exit criterion 6).** After `Engine::open`, every
   projection and index whose entry is persisted and whose file passes its checks is
   `Attached` **when `open` returns**, with `applied = visible_ts`; `ProjectionStats::builds`
   and `IndexStats::builds` stay 0 across the open; forced projection and index queries at
   `visible_ts` answer at once (no `NotCovered` window after open) and equal the authority.
   Representations with `rebuild-required` entries, created in the replayed tail, whose file
   fails its checks, or whose replay panicked are rebuilt through the Phase 11 handover and
   listed in `RecoveryReport::derived_rebuilt` with the reason; the open succeeds in every one
   of these cases. **Measured** (`rizzdb-experiment recovery --storage lsm --rows 1000000`, `SimVfs`,
   the L1 table with its projection and index, three runs each; the database is closed after
   `checkpoint_flushing()`, so nothing is replayed and no re-persist runs in the timed path):
   time from `open` until both representations cover `visible_ts`, loaded against forced
   rebuild (same database with `EngineConfig::load_representations = false`, doc-hidden).
   Target: loaded ≤ 0.5 × rebuild. The report also gives `|D|` loaded and the settle time.
   *Estimate:* loading reads a ~7 MB segment and a ~2 MB index file and decodes them (≤ 50 ms);
   `|D|` after `checkpoint_flushing` is what the last GC prune left (≤ a few thousand rows,
   each one authority read at about 40 µs ≈ ≤ 0.1 s; a full-scan settle above the threshold
   below); total ≤ 0.15 s. A rebuild scans the 1 M-row LSM table once per representation
   (13b: full scans at about 1–2 µs per row) ≈ 1–4 s. Expected ratio ≤ 0.15. One extra run
   with a read-only snapshot held across the workload (so D holds every changed row) reports
   the settle cost with a large D (no target).
4. **WAL retention across components.** (a) A WAL segment is deleted only when the system,
   every table and every **persisted** derived component have `replay_from` at or past its last
   record; `rebuild-required` entries never hold it (unit test with components at different
   points). (b) A representation not `Attached` at a checkpoint's capture becomes
   `rebuild-required` at that install, and the WAL it held is released by that install's cleanup
   (test without an executor, so the handover cannot re-attach first: disconnect by injected
   panic, checkpoint, segment count drops). (c) **Bound:** with the
   checkpoint task, the WAL an attached representation holds back stays below `max(1.5 ×
   checkpoint_wal_bytes, F + checkpoint_wal_bytes)` plus one segment, the frames appended during
   one checkpoint and the frames in flight when a position is read (`F` = its current file's
   length; 13b's bound terms), measured in a single-writer test that writes 4 ×
   `checkpoint_wal_bytes` with tiny settings and asserts the held bytes at every checkpoint.
   Without an executor (help checkpoints only, ADR 0014 amendment 12) a help checkpoint keeps
   an entry only while it holds back less than `2 × max(checkpoint_wal_bytes / 2, F)` since the
   entry's checkpoint and installs `rebuild-required` from there (code review of item 6, M1;
   test `help_checkpoints_hold_the_wal_at_most_twice_the_threshold`, checked at every help
   checkpoint). (d) **Composition with LSM rule A:** both orders —
   an LSM table held below a representation's `replay_from`, and a representation held below
   its table's — retain exactly the WAL after the minimum and recover to the model (recovery
   matrix cases).
5. **Crash safety.** A `SimVfs` crash at every operation index of: a checkpoint that writes a
   segment and an index file; a checkpoint that turns a representation `rebuild-required`; a
   checkpoint that raises a representation's `replay_from` without writing; a recovery that
   loads both files, replays, settles and re-persists. Recovery equals the model at the
   recovered `visible_ts`, every acknowledged commit is present, the representations answer
   forced queries equal to the model, `derived_rebuilt` has no entry with reason "file check",
   "file read error", "replay panic", "replay error" or "settle read error" (the second and
   fourth since the code review of item 6; a crash never leaves a referenced file corrupt: files
   are synced before the manifest names them; "rebuild-required" and "created in the tail" are
   expected), and the next
   recovery that writes a manifest leaves exactly the referenced files. The crash loop
   (`rizzdb-experiment crash --storage lsm --iterations 20`) passes 20/20 for each of seeds 1–10
   with the projection and index **loaded** after every recovery that found persisted entries
   (asserted), and the process-kill test passes 20/20.
6. **Data 4× the memory budget with a projection and an index (completes P1 exit criterion 2 for
   row-primary tables).** The 13b 4× run (`rizzdb-memory larger-than-memory --budget-mib 64
   --seconds 300 --representations`, `StdVfs`, real directory, three seeds) with the projection
   `big_p (k, ver)` and the index `big_ver (ver)` created **after the load** (so the streaming
   handover builds run at full size), then the workload, the reopen and the verification. Live
   encoded row data ≥ 256 MiB as in 13b. **Live heap ≤ `memory_budget + 96 MiB` = 160 MiB at
   every sample**, in every stage (load, build, workload, reopen, verification); the
   representations' reported heap is recorded at every sample. Every read is checked against
   the digest (13b retro), including the new forced projection range scans and forced index
   lookups (below). The reopen loads both representations (`builds` 0 across the open) and the
   verification checks them completely. *Estimate* (table under "Memory"): workload ≈ 90–99
   MiB typical and ≈ 126 MiB with a projection swap, a reader holding the old generation and a
   checkpoint write in flight; build ≈ 47 MiB; reopen ≤ 60 MiB; verification ≈ 72 MiB. Margin
   ≥ 34 MiB.
7. **Write amplification with persisted representations (P1 exit criterion 5 kept).** The 13b
   item 9 command (`rizzdb-experiment latency --seconds 600 --storage lsm`, the L1 workload with
   its projection and index, 10-s harness checkpoints, three runs, `--l0-phase` 1, 2, 3):
   debt-inclusive ≤ 10 × the WAL-only figure in every run, with the representation file bytes
   reported separately; the debt step's `checkpoint_flushing()` also writes every changed
   representation, so the owed representation write is charged. *Estimate:* the L1 projection
   file `F_p` ≈ 7 MB (row ids 1.4 MB, `id` 1.4 MB, `category` codes 1.25 MB, `value` 2.5 MB,
   validity 0.4 MB) and the index file `F_i` ≈ 2 MB; both are below `checkpoint_wal_bytes / 2` =
   32 MiB, so each is rewritten once per 32 MiB of WAL: the 600-s window appends ≈ 58 MB, so one
   rewrite each in the window plus one in the debt step, ≈ 18 MB. Logical ≈ 24.8 MB, so the
   numerator grows by ≈ 0.73 and the figure by ≈ 0.31 WAL-only units: 13b's 5.55–5.71× at
   `--l0-phase` 1–3 becomes **≈ 5.9–6.0×** (and its 6.8–7.4× at phase 0, ≈ 7.1–7.8×). With K ≥ 1
   the setup's `checkpoint_flushing()` writes both representations before the window, so the
   window starts at the beginning of a representation cycle. The window (600 s) covers 1.8
   representation cycles (32 MiB at ≈ 0.1 MB/s); the debt step closes the last one. The
   harness counts component bytes by the id-name prefix `"0"` (`appended_bytes("0")`), which
   `<id>.seg` and `<id>.idx` match (20-digit ids).
8. **Lock holds and latency.** `tests/work_bound.rs` with persisted representations asserts that
   the checkpoint capture reports no row work and holds the commit section for O(tables +
   representations) steps, and that nothing new runs under the commit section during a
   representation write; the latency run (`rizzdb-experiment latency --seconds 60 --storage lsm`,
   three runs) keeps p99.9 hold ≤ 1 ms for every class but `Commit` and single-row `commit()`
   p99 ≤ 5 ms. *Estimate:* the capture adds one root load (≈ 50–100 ns) per representation;
   writes run outside every lock: p99 unchanged from 13b's 648–679 µs.
9. **No regression (P1 exit criteria 1 and 8).** Every existing test passes in what it asserts,
   also with `RIZZDB_LSM_TINY=1`; the model differential suites gain reopen steps and pass with
   loaded representations; the 10-minute correctness run shows 0 divergences; a 13b database
   (derived entries kind 4) opens, rebuilds its representations through the handover, and its
   next checkpoint persists them (kind 5).

## Scope

**In:** the segment file format and its streaming writer and loader; FOR-packed row ids in
segments; a streaming segment builder for handover builds and compactions (no full row set in
memory); streaming index builds; the index file format and the index writer's reconstruction
from it; manifest entry kind 5 and the derived replay points in recovery v2 (`min_replay_from`,
replay routing, lease, plan checks); checkpoint decisions and installs for derived components;
`rebuild-required` for laggards; recovery loading, replay into representations, the index's
end-of-replay settle, attach at open; WAL retention tests; the 4× run with representations; the
recovery-time, write-amplification and latency re-runs.

**Out:**

- **Paging of representations.** A loaded segment and an index root are resident in memory, as
  today; their memory is reported (`Engine::representation_bytes()`), not part of
  `LsmConfig::memory_budget`. The segment file is block-structured with per-block CRCs and a
  block index so that a paged reader can be added later (Phase 15's column-primary segments are
  the first candidate); Phase 14 reads it whole. Recorded for the P1 joint review (decision 2).
- Persisting the delta (ADR 0022: the WAL is replayed into it).
- Column-primary tables (Phase 15), schema evolution (Phase 16): the files record `ColumnId`s
  and `schema_columns` (ADR 0020) so Phase 16 can tell a stale projection; dropping a
  projected column is Phase 16's problem.
- `DROP PROJECTION`/`DROP INDEX` (the catalog has no drops in P1).
- Changes to the generation-swap protocol, the prune, the handover or the follower tail (Phase
  11). The 13b note "Phase 14 rewrites the projection build path and revisits the
  follower-registration cap" is answered here: the build path becomes streaming but the swap
  protocol is unchanged (persisted files are decoupled from swaps, decision 1), so the cap
  stays; the 4× and latency runs report `max_follower_tail`.

## References studied

- **ADR 0022 and RFC 8.6** (the decision being refined), **13b "Write amplification with
  checkpoints"** (rule A: hold a component's state in the WAL until it holds back enough WAL; the
  retention bound; `checkpoint_flushing`) — the derived rule below is the same shape.
- **TiFlash** `dbms/src/Storages/KVStore/MultiRaft/Persistence.cpp` (`canFlushRegionDataImpl`): a
  learner persists a region's applied data, which lets the Raft log be compacted, when its
  in-memory rows or bytes or the **applied-log gap** pass thresholds; the derived components here
  persist on a WAL-gap trigger too, scaled by their file size so the rewrite cost is amortized
  (decision 4).
- **roaring-rs** `roaring/src/bitmap/serialization.rs` (`serialize_into`, `deserialize_from`,
  `serialized_size`: the portable Roaring format): the container encoding of the index file;
  already a dependency.
- **LevelDB** `doc/table_format.md` (data blocks with trailers, meta and index blocks, a
  fixed-size footer with a magic) and RizzDB's own run format (13b): the segment file layout
  (per-block CRC, meta region, footer).
- **DuckDB** `src/storage/checkpoint_manager.cpp` (row groups written by a checkpoint;
  unchanged data reused by pointer): the "raise" decision (an unchanged representation keeps its
  file; 13a's carry-forward).

## Design

### Overview

| Component | Kind | Files | `replay_from` | Written by | Recovered by |
| --- | --- | --- | --- | --- | --- |
| Projection | 5 (rep 1) | one `<id>.seg` | the `C` of the checkpoint that wrote or raised it | a checkpoint, from the projection's root at `C` | loaded as generation `T0 = replay_from`, empty delta, WAL replayed into the delta |
| Index | 5 (rep 2) | one `<id>.idx` | as above | a checkpoint, from the index root at `C` | writer reconstructed from the file, WAL replayed exactly, D settled at the end of replay |
| Either, laggard or new | 4 | none | none (`rebuild-required`) | a checkpoint, for a representation not `Attached` at the capture | the Phase 11 handover after open |

Invariants (cited by the code as `// Phase 14 invariant P<n>`):

- **P1 — a derived file is a valid state at its entry's `replay_from`.** Decoding it gives a
  representation that answers every snapshot `T = replay_from` as ADR 0007 (projection) and
  ADR 0008 with its Phase 7c amendment (index: superset; exact outside D) require; together with
  the WAL after `replay_from` it gives the representation at any later point.
- **P2 — persisted entries hold the WAL; `rebuild-required` entries do not** (ADR 0018 as
  amended below).
- **P3 — derived components never fail an open on their own content.** A derived file that
  fails its checks or a replay apply that panics makes that representation rebuild instead
  (reported). Manifest-structure violations (a persisted entry for a representation the catalog
  lacks, `replay_from` before its creation) stay `CheckpointCorrupted` of the manifest, and WAL
  gaps or truncations stay as 13a decides them: a kind 5 `replay_from` is at most
  `checkpoint_ts` (= the system component's `replay_from`), so any record at or below it is also
  at or below the system's, which 13a already treats as non-droppable (review finding 3).
- **P4 — a loaded representation is attached before the first commit** and needs no handover
  (no commit can be missed: `open` has not returned).

### Decisions taken by agent judgment (delegated 2026-11-02)

Each one is decided by agent judgment (delegated 2026-11-02); those marked † are listed for the
P1 joint review.

1. **Persist at the checkpoint timestamp from the covered root, not the in-memory segment at
   `T0`.** ADR 0022 said "the current segment at its `T0`; compaction writes a new segment
   file". A projection's `T0` advances only with compactions, which are bounded below by the
   version horizon (Phase 11: `T' = max(H, T0)`), and read-only snapshots are guaranteed 24
   hours (Phase 10). A `T0`-bound file would hold the WAL for a day behind one long reader, or
   force the representation to `rebuild-required` under every long read. Instead a checkpoint
   **materializes** the representation at `C` from its own root (segment ⊕ delta at `C`, or the
   index root at `C`), which is covered because the representation is attached. In-memory
   compactions, rewrites, run merges and follower swaps stay as Phase 11 built them, with no
   I/O and no manifest install: no new crash points in the swap protocol, and the persisted
   point is independent of the horizon.
2. **Resident in P1.** † A loaded segment is decoded into the in-memory `Segment`; an index file
   into `IndexRoot` and the writer tables. Paging projections needs fallible segment reads on
   every query path (`value`, `position`, `decode` are infallible today) and a cache shared
   with the LSM's; Phase 15 needs a paged segment reader for column-primary tables anyway, so
   the format is made pageable now (per-block CRCs, block index) and the reader comes with or
   after Phase 15. The 4× criterion therefore bounds the heap with the representations'
   memory counted on top of the budget (criterion 6, "Memory").
3. **The index file holds the published root only** (bitmaps, D as row
   sequences, lower bound, row count). The writer's tables (value codes, latest values, per-row
   dirty codes) are reconstructed at load: for a row outside D its bits are exactly its latest
   value (Phase 11 writer invariant), and for a row in D its bits are exactly its dirty code set
   (`dirty_values[r]` gains a code exactly when a bit is set and loses one exactly when the
   prune removes the bit; item 4 extends the test helper `check_writer`, which today asserts
   only bits ⊆ dirty codes, to assert equality and the clean-row rule, and adds a debug
   assertion of both for the rows each apply and prune install touches). Only the
   latest value of a row in D is not in the root; it is resolved at the end of replay (from the
   replayed records, else from the authority at `visible_ts`). D is stored as a set of row
   sequences only: after the settle (decision 9) nothing reads a loaded row's last-change
   timestamp. This keeps the capture O(1) (one root load) and the file free of writer
   internals.
4. **Rewrite rule: a changed, attached representation is rewritten when it holds back at least
   `max(checkpoint_wal_bytes / 2, F)` of WAL** (`F` = its current file's length). Between two
   rewrites at least `max(cwb/2, F)` WAL bytes are appended, so rewrites cost at most
   `min(1, F / (cwb/2))` bytes per WAL byte per representation, whatever the database size:
   write amplification follows change (P1 exit criterion 5) even for representations larger
   than 32 MiB, at the price of retaining up to `F + cwb` of WAL for them. The `cwb / 2` term is
   13b's rule A threshold, so small representations and LSM memtables are persisted on the
   same cadence. An unchanged representation (no mutation of its **table** since its entry's
   `replay_from`, and the same incarnation that the entry was installed for) is **raised** (13a
   carry-forward) and never rewritten. "Unchanged" is read from the table's last-mutation
   timestamp, which the commit section maintains for every commit whatever the
   representations' lifecycles, and the incarnation from the representation's `epoch` (Phase
   11: bumped by every disconnect and rebuild request): a representation that disconnected and
   was rebuilt from the authority at some `Tb` since its entry never received the commits in
   between through its writer, so a "no change seen by the writer" test cannot vouch for them
   (review finding 1, critical).
5. **Laggard = not `Attached` at the capture → `rebuild-required`.** An attached representation
   is covered at every `C` (synchronous, `applied = visible_ts`), so it can always be persisted;
   only a representation that is building, catching up, disconnected or failed cannot. Keeping
   its old file would retain the WAL for the whole rebuild and replay records into a state that
   disconnected (possibly on those very records). Its entry becomes `rebuild-required`, its old
   file is retired, and the next checkpoint after it re-attaches writes it again.
6. **Derived content failures rebuild instead of failing the open** (P3). Representations are
   derivable from the authority; a corrupt `.seg` or `.idx` must not make a database
   unopenable. Tests assert `derived_rebuilt` is empty wherever no corruption was injected, so
   the fallback cannot hide crash bugs (13b retro: harness error paths accepted only after
   `halted()`).
7. **Loaded representations attach at open without the handover** (P4); ADR 0016's handover
   stays the path for new and rebuilt ones.
8. **Recovery's re-persist writes every changed representation** (forced, like 13b's re-persist
   freezes every memtable): every component reaches `visible_ts`, so the torn last segment is
   covered and a second open replays nothing. Cost: one write of each representation per
   recovery that replayed anything (≈ 9 MB at the L1 size; reported in `RecoveryReport`).
9. **Index replay is exact, D is settled at the end of replay.** ADR 0022 said "rows touched
   during replay are dirty until a prune settles them". After recovery no snapshot below
   `visible_ts` exists (the registry starts at `visible_ts`; authorities end replay pruned at
   it), so replay applies mutations exactly (old bit removed) and the end of replay settles the
   loaded D to the latest values: the open starts with an empty D, the replay costs no D memory,
   and the re-persisted index file has no dirty rows. The settle costs one authority read per
   loaded D row whose latest value replay did not resolve, or one ordered scan of the table
   when there are many (threshold under "Recovery"); `|D|` is small while GC prunes (thousands
   of rows in the runs here) but grows to every changed row under a long-held snapshot, which
   the measurement reports.
10. **Streaming builds and packed row ids.** The memory estimate (below) shows that today's
    builds (`scan_in_chunks` and `Segment::build` collect every row: ≈ 300 MB at the 4× size)
    and the 16-byte `RowId` per segment row (19 MB at 1.2 M rows) would break criterion 6, so
    both change: builds stream chunks into a `SegmentBuilder` or the index writer, and segments
    store row ids as frame-of-reference packed sequences per block (≈ 11 bits per row; P1 tables
    have partition 0 only, RFC section 7).
11. **Manifest kind 5** (`persisted derived`) beside kind 4 (`rebuild-required`), rather than a
    `kind_version` 2 of kind 4: a 13b binary meets kind 5 as unknown and refuses the manifest as
    `Unsupported` (ADR 0018 amendment 13), and 13b manifests decode unchanged.
12. **4× run shape:** † projection `(k, ver)`, index on `ver` (low cardinality: ≈ 10 values; an
    index on the unique `k` would hold 1.2 M one-row bitmaps, ≈ 250 MB resident under decision
    2), both created after the load; heap ceiling `budget + 96 MiB` (13b's 64 MiB allowance plus
    32 MiB for resident representations, from the estimate).
13. **No new dependency** (`roaring` serialization, `crc32c`, the 13a envelope and the 13b
    run-style footer are reused; `rizzdb-column` gains a path dependency on `rizzdb-log` for `Vfs`
    and the file envelope, as `rizzdb-lsm` has).
14. **Exit criterion 6 target** (loaded ≤ 0.5 × rebuild) is deliberately loose against the
    estimate (≤ 0.1), because SimVfs I/O costs nothing and the re-persist write is included.

### Types and interfaces

```rust
// rizzdb_log::files — two new kinds, envelope and naming as 13a
pub enum FileKind { System, Table, Run, Segment, Index }   // "sys", "tbl", "run", "seg", "idx"

// rizzdb_log::manifest
pub enum DerivedState {
    RebuildRequired,                 // kind 4 (13a), unchanged
    Persisted(DerivedEntry),         // kind 5 (this phase)
}
pub struct DerivedEntry { pub replay_from: Timestamp, pub file: FileRef }
impl ManifestV2 {
    /// Over the system, table and **persisted derived** components (P2).
    pub fn min_replay_from(&self) -> Timestamp;
    /// Every referenced file with its kind, derived files included (cleanup, retire_replaced,
    /// the orphan scan and the 13a "referenced once" rule see them).
    pub fn files(&self) -> impl Iterator<Item = (FileKind, FileRef)> + '_;
}

// rizzdb_log::recovery — ReplayTarget gains one method (default `None`, so MirroredDurable and
// the 13a test targets are unchanged)
pub trait ReplayTarget {
    /// The lowest `replay_from` of the persisted derived components over `table`, if any.
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> { None }
    // existing methods unchanged
}
```

**Replay routing** (`rizzdb_log::recovery::replay`, 13a step 3 amended): a commit record at `ts`
is **validated** (`target.validate`) iff some mutation's table has `replay_from < ts` (as 13a),
and **applied** (`target.apply`) iff that holds or some mutation's table has
`derived_replay_from < ts`; with no table applying, `prevs` are all `None` (nothing is
validated: every such record is at or below its table's `replay_from`, so it was validated
when its table applied it, at commit or in an earlier recovery). `next_sequence` still rises
only for table-applied mutations. The "WAL ends before a component's replay point" check and the
`visible_ts = max(last replayed, max replay_from)` rule include persisted derived entries.
`StopBefore` (13a) is unchanged: a truncation at `ts` with `ts − 1` below `max_replay_from`
fails, and since every kind 5 `replay_from ≤ checkpoint_ts`, which is part of that maximum, no
truncation can drop a record a derived file holds (P3).

```rust
// rizzdb_column::segment — row ids packed, streaming builder
impl Segment {
    /// Rows must arrive in strictly ascending `RowId` order, in chunks; memory is the final
    /// segment plus one block of values plus, per Text column, a transient term linear in its
    /// distinct values (the interning map; review of item 1, M1).
    pub fn builder(t0: Timestamp, types: &[DataType], block_rows: usize) -> SegmentBuilder;
    /// Upper bound on a builder's transient heap from slot sizes (open block, block vector,
    /// Text interning); checked by the `rizzdb-memory build-transient` self-test.
    pub fn builder_transient_bound(types: &[DataType], block_rows: usize, rows: usize,
        distinct: &[usize]) -> usize;
    /// Heap bytes of the encoded segment (exact up to allocator overhead).
    pub fn heap_bytes(&self) -> usize;
}
pub struct SegmentBuilder { /* encoded blocks so far, per Text column an insertion-order map */ }
impl SegmentBuilder {
    pub fn push(&mut self, id: RowId, values: &[Value]);     // panics on order or type misuse
    /// Sorts each Text column's dictionary and remaps its packed codes block by block.
    pub fn finish(self) -> Segment;
}
// `Segment::build` stays (tests, oracle) and is implemented with the builder.

// rizzdb_column::view — a stateful merge in RowId order (the checkpoint's source)
impl DeltaRoot {
    /// The rows visible at `ts` (segment rows without a newer delta version in `(t0, ts]`,
    /// plus each changed row's newest version unless a tombstone), in ascending `RowId` order.
    /// Built on `DeltaCursor` (k-way merge of the runs and one sorted copy of the tail, at most
    /// N entries) and a segment position: no per-chunk O(delta) work and no `newest(ts)`
    /// vector (review finding 5). Concatenated chunks equal `merge_scan`.
    pub fn merge_cursor(&self, ts: Timestamp) -> MergeCursor;
}
impl MergeCursor {
    /// At most `max` rows in O(max) work: passed tombstones and hidden versions count, so a
    /// chunk may be short or empty before the end (review of item 1, L3).
    pub fn next_chunk(&mut self, max: usize) -> Vec<(RowId, Vec<Value>)>;
    pub fn is_done(&self) -> bool;
}

// rizzdb_column::file — segment files (needs rizzdb-log: Vfs, FileId, envelope, crc32c)
/// What a file stores (the writer's input; `LoadedSegment::header` of a loaded file).
pub struct SegmentFileHeader { pub written_at: Timestamp, pub projection: ProjectionId,
    pub table: TableId, pub columns: Vec<(ColumnId, DataType)>, pub schema_columns: u32,
    pub block_rows: u32, pub next_sequence: u64 }
/// What the loader expects (review of item 2, L3): the catalog's definition now and the
/// engine's `block_rows` (`for_projection(def, table, config.block_rows)`; `.header(C, seq)`).
pub struct SegmentFileExpect { pub projection: ProjectionId, pub table: TableId,
    pub columns: Vec<(ColumnId, DataType)>, pub schema_columns: u32, pub block_rows: u32 }
/// The rows of `root.merge_cursor(header.written_at)`, read in both passes (review of item 2,
/// M2). Pass 1 (Text columns only, only they materialized): the sorted dictionaries; pass 2:
/// blocks, then the meta region streamed in pieces, through a buffer of at most 1 MiB.
pub fn write_segment_file(vfs: &dyn Vfs, id: FileId, header: &SegmentFileHeader,
    root: &DeltaRoot) -> Result<(FileRef, SegmentWriteStats)>;
/// Every check below; the result's `t0` is the caller's (the entry's `replay_from`).
pub fn load_segment_file(vfs: &dyn Vfs, names: &[String], file: &FileRef,
    expect: &SegmentFileExpect, t0: Timestamp) -> Result<LoadedSegment /* segment, header */>;
```

```rust
// rizzdb_txn — shared per representation (beside RepShared), all atomics, no lock
/// Describes the representation's entry in the **current manifest**; written only under the
/// manifest mutex (installs, and the engine start after recovery), read by the capture.
pub(crate) struct RepPersist {
    /// The persisted entry's replay_from (0: none, i.e. kind 4 or never written).
    pub replay_from: AtomicU64,
    /// Its file's length (`F` of decision 4).
    pub file_bytes: AtomicU64,
    /// WAL appended-bytes position at which `replay_from` was set (this open's counter, as
    /// 13b's `replay_wal`; 0 after recovery).
    pub replay_wal: AtomicU64,
    /// The representation's `epoch` (Phase 11 `RepShared::epoch`) **at the capture** whose
    /// install wrote or raised the entry: the incarnation the entry vouches for.
    pub epoch: AtomicU64,
}
// The table's last-mutation timestamp: one `AtomicU64` per table beside its authority in the
// store, stored (Relaxed) in the commit section by every commit that mutates the table, read by
// the capture in the commit section (exact). Generalizes the full-state authorities'
// `last_mutation_ts` (13a) to every authority kind.

/// What the checkpoint capture decided for one representation (commit section, O(1) each),
/// with the `epoch` it read.
pub(crate) enum RepCapture {
    /// Write a file at `C` from this root (projection: `ProjectionRoot`; index: `IndexRoot`).
    Write(LiveRoot),
    /// Unchanged since the entry's replay_from: raise it to `C`, keep the file.
    Raise,
    /// Changed but holding less than the rewrite threshold: entry unchanged.
    Keep,
    /// Not attached: `rebuild-required`.
    RebuildRequired,
}

impl Engine {
    /// Heap of every attached projection and index (segments, delta logs, index roots and
    /// writer tables; estimates from slot sizes and capacities, read from the published roots
    /// with no lock: O(representations + segment blocks + index values and chunks), no row
    /// work; item 5b). Checked against the counting allocator (test plan).
    pub fn representation_bytes(&self) -> RepresentationBytes;
}
pub struct RepresentationBytes { pub segments: usize, pub deltas: usize, pub indexes: usize }
// + `fn total(&self) -> usize`
pub struct RecoveryReport { /* 13a/13b fields, plus: */
    pub derived_loaded: Vec<RepKey>,
    pub derived_rebuilt: Vec<(RepKey, String)>,      // reason: rebuild-required, created in the
                                                     // tail, file check, replay panic, settle read error
    pub derived_bytes_read: u64, pub derived_bytes_written: u64,
    pub settle_rows: u64,                            // loaded D rows settled
    pub load_nanos: u64, pub settle_nanos: u64,      // timing of the new recovery steps
}
```

`EngineConfig::load_representations: bool` (doc-hidden, default `true`; `false` treats every
derived entry as `rebuild-required`, for criterion 3's comparison). `CheckpointStats` counts
bytes written per file kind, `Segment` and `Index` included.

### Data formats

**Segment file `<id>.seg`.** 13a envelope header (16 bytes, magic `NXSEG\0\0\x01`, the file id),
then the data blocks, the meta region and a 32-byte footer. Little-endian, `rizzdb_log::codec`
primitives.

```text
data block b (rows_b = block_rows, the last one may be shorter):
  row ids    base: u64 | width: u8 | words: ⌈rows_b × width / 64⌉ × u64     // sequence − base
  per column c (projection order):
    validity  ⌈rows_b / 8⌉ bytes, bit i = row i is not NULL
    data      Int64:   base: i64 | width: u8 | words                        // value − base
              Text:    width: u8 | words                                    // codes into dict_c
              Float64: rows_b × u64 (canonical bits)   Bool: ⌈rows_b / 8⌉ bytes
              Json:    rows_b × (u32 len | canonical text)                  // NULL slots: len 0
  crc32c: u32 of the block's bytes above
meta region:
  written_at u64 | projection u32 | table u32 | next_sequence u64 | block_rows u32 | rows u64 | schema_columns u32
  column_count u16 | column_count × (ColumnId u32 | DataType u8)
  per Text column: dict_len u32 | dict_len × (u32 len | utf-8), strictly ascending
  block_count u32 | block_count × (offset u64 | len u32 | rows u32 |
                    per column: null_count u32 | has_values u8 (0: all NULL, no min/max) |
                                [min Value | max Value])                // codec tagged values
footer (32 bytes at len − 32):
  meta_offset u64 | meta_len u64 | meta_crc u32 | reserved u32 (0) | magic "NXSF" | footer_crc u32
```

The manifest's `FileRef::footer_crc` is `footer_crc` (crc32c of footer bytes 0..28).
**Segment decode rules** (S1–S12, in order; each fails with `CheckpointCorrupted { file, reason
}` naming its rule, and each has a crafted-file test with valid CRCs where a CRC could hide it):

- S1 13a's `FileRef` checks (listed, `len`, footer magic, `footer_crc` equal to the reference);
- S2 header magic and the id equal to the name's;
- S3 `meta_offset + meta_len == len − 32` (no byte outside a CRC) and `meta_crc`;
- S4 meta fully consumed; `projection` and `table` equal the manifest entry's representation;
- S5 column ids and types equal the projection's definition in the catalog; `schema_columns`
  ≤ the table's column slots (ADR 0020);
- S6 `written_at ≤` the entry's `replay_from`; `block_rows ≥ 1` and equal to the engine's
  `block_rows` (review of item 2, L1: a database reopened with another block size rebuilds);
- S7 block offsets contiguous from 16 and ending at `meta_offset`; every block `rows` in
  `1..=block_rows`, every block but the last exactly `block_rows`; rows summing to `rows`;
- S8 each Text dictionary strictly ascending, valid UTF-8;
- S9 per block: its CRC; consumed exactly; `width ≤ 64`;
- S10 each block's `base` is its first row id (offset 0: `Segment::position` binary-searches the
  bases; review of item 2, H1); row ids strictly ascending within and across blocks, below the
  file's `next_sequence` (the
  table's at `written_at`, from the capture's header; the table component's own value may be
  lower when rule A holds the table below the representation); after replay, the file's
  `next_sequence` must be ≤ the recovered table's (else the file is dropped to rebuild, P3);
- S11 Text codes `< dict_len`; Bool and validity padding bits zero; Json valid canonical text;
  a NULL slot's Json length 0; the canonical encoding (review of item 2, L1): packed padding
  zero, NULL slots zero, row-id, `Int64` and `Text` widths minimal, an `Int64` base the block's
  minimum (0 if every slot is NULL), and every dictionary entry some row's value (checked after
  the last block). With S6's `block_rows`, an accepted file is byte for byte the writer's file
  of its segment and header;
- S12 zone maps (recomputed from the decoded block) equal the stored ones; `has_values == 0` iff
  `null_count == rows`.

The loader reads one block at a time (`read_at`), so its transient memory is one block plus the
segment being filled. A Phase 15 paged reader would keep the meta region and read blocks on
demand; nothing in the layout needs the whole file.

**In-memory row ids.** `Segment::row_ids: Vec<RowId>` becomes per block `(base: u64, Packed)`
(partition 0, asserted at `push`); `row_id(i)`, `position(id)` (binary search over block bases,
then within the block over the monotone packed values) and `insertion_point` keep their
signatures and results (proptest against the old representation).

**Index file `<id>.idx`.** 13a envelope (magic `NXIDX\0\0\x01`) and small-file footer (`count` =
number of values; `body_crc` over header and body). Body:

```text
written_at u64 | index u32 | table u32 | next_sequence u64 | column ColumnId u32 | type u8 | schema_columns u32
lower u64            ≤ written_at
rows u64             the root's row count (rows whose latest version is a row)
value_count u32 = footer count, then value_count × {            // strictly ascending values
  value                codec tagged Value of the column's type (NULL allowed, ADR 0008)
  bitmap               PBitmap: chunk_count u32 | chunk_count × (key u64 | len u32 | portable Roaring bytes)
}
dirty                  PBitmap of the D row sequences (no timestamps: decision 3)
```

A `PBitmap` chunk key is `seq >> 16`; its Roaring bitmap holds `seq & 0xFFFF` (one container,
`pbitmap.rs`). **Index decode rules** (X1–X10, each named and tested like S1–S12):

- X1 13a's `FileRef` and small-file checks (footer, `body_crc`, header magic and id);
- X2 body consumed exactly; `count == value_count`;
- X3 `index`, `table`, `column`, `type` equal the manifest entry's index and its catalog
  definition; `schema_columns` ≤ the table's column slots;
- X4 `written_at ≤` the entry's `replay_from`; `lower ≤ written_at`;
- X5 values strictly ascending, each of the column's type or NULL;
- X6 `value_count ≤` the index's code limit (`max_index_codes`): checked before interning, so
  the load returns an error instead of hitting `ValueCodes::intern`'s assertion;
- X7 every value's bitmap has `chunk_count ≥ 1` (the live root never holds an empty one); every
  bitmap and D: chunk keys strictly ascending, every chunk non-empty and every value in
  it `< 2^16`, every chunk exactly one Roaring container of key 0 (checked on the serialized
  header: roaring's `deserialize_from` checks neither the order nor the uniqueness of
  container keys, and `max()` reads only the last container; item 4 review, M1), Roaring
  bytes consumed exactly (`deserialize_from` on the slice, length checked);
- X8 every row sequence (bitmaps and D) below the file's `next_sequence` (as S10, including the
  after-replay check). The bound is the file's own; the loader's memory does not depend on
  it, since the latest-value table is sparse in pages (one page per page that holds a row;
  item 4 review, L2);
- X9 a row outside D in at most one bitmap (inversion, below);
- X10 `clean rows with a bit ≤ rows ≤ clean rows with a bit + |D|`.

**Load** (`IndexWriter::from_file`, implemented as `LoadedIndexWriter::from_file`: a type of
its own that allows only replay-exact apply and the settle, which consumes it into the
`IndexWriter` that is attached; item 4 review, L1; streaming reads of 1 MiB slices as 13a's table reader): codes
interned in value order (so the loaded writer's codes are the values that have bits; the
original writer may also hold codes of values whose bits were all pruned, which nothing reads);
each value's `PBitmap` rebuilt from its chunks; D from the dirty bitmap; then the **inversion**,
one pass over every bitmap: a row outside D with a bit gets `latest = code` (X9); a row in D gets
the code added to `dirty_values[r]`; a row in D without any bit gets `dirty_values[r] = ∅`.
`dirty_since` and `dirty_by_ts` stay empty for loaded D rows (nothing reads them before the
settle: replay-exact apply, below, does not use them for rows already in D). The latest value of
a row in D is **unresolved**: `LatestValues` gains the sentinel `UNKNOWN = u32::MAX − 1` (beside
`NONE = u32::MAX`; `ValueCodes` never hands out either), which only a loaded writer before the
settle holds; `LatestValues::rows` counts known codes only, and `root.rows` keeps the file's
value until the settle recomputes it. Memory: the root plus 4 B per row (latest, in pages of
4 096 that exist only where a row is) plus the dirty code sets; no second copy of the bitmaps.

**Manifest entry kind 5** (13a table extended; `kind_version` 1):

| Kind | Body |
| --- | --- |
| 5 persisted derived | `rep: u8` (1 projection, 2 index) \| `id: u32` \| `replay_from: u64` \| `file: FileRef` |

Decode rules (added to 13a's list; a violation makes the manifest invalid, `decode_checked`
names it): derived entries of kinds 4 and 5 together in ascending `(rep, id)`, each key once;
kind 5 `replay_from ≤ checkpoint_ts`; its `FileRef` id ≥ 1, below `next_file_id`, referenced
once in the whole manifest. `plan` checks against the catalog history at `checkpoint_ts` (13a
step 2, extended; a violation is `CheckpointCorrupted` of the manifest): every projection and
index of the catalog has exactly one derived entry (kind 4 or 5); a kind 5 entry's
`replay_from` ≥ the representation's creation timestamp.

### Checkpoint decisions

The checkpoint capture (13a step 2, commit section) gains, after the table tickets, one decision
per projection and index of `header` (catalog at `C`), O(1) each, no I/O and no new lock: the
capture iterates the attached writers in `section.sync` (a representation is attached exactly
while its writer is there: the handover inserts it at attach, a disconnect or rebuild request
removes it), takes each writer's current root through a new `SyncWriter` method
`fn persist_root(&self) -> Option<RepRoot>` (`RepRoot::{Projection(Arc<ProjectionRoot>),
Index(Arc<IndexRoot>)}`; `None` for test writers; the root it last published, at `applied =
visible_ts = C`) and reads its `RepShared::epoch`, its
`RepPersist` atomics and its table's last-mutation timestamp `last_mut`:

| Condition at the capture (in this order) | Decision | Installed entry |
| --- | --- | --- |
| no writer in `section.sync` (not attached; also a representation of `header` that has no state yet). Recovery's re-persist does not use this table: it decides by recovery step 5 | `RebuildRequired` | kind 4; the old file (if any) retired after the install |
| no persisted entry (`replay_from` = 0) | `Write(root)` | kind 5 at `C` with the new file |
| `epoch ≠ RepPersist::epoch` (rebuilt since the entry: review finding 1) | `Write(root)` | kind 5 at `C`, new file |
| `last_mut ≤ replay_from` (table unchanged since the entry) | `Raise` | kind 5, `replay_from = C`, same file |
| `checkpoint_flushing()` | `Write(root)` | kind 5 at `C`, new file |
| `wal_now − replay_wal ≥ max(checkpoint_wal_bytes / 2, file_bytes)` | `Write(root)` | kind 5 at `C`, new file |
| otherwise | `Keep` | the previous kind 5 entry, unchanged |

- **Why `Keep` is sound across incarnations and `Raise` is not:** a kept entry names a file valid
  at its own `replay_from` (P1) and the WAL after it is retained, so recovery rebuilds the state
  from history whatever happened in memory since. A raise asserts that nothing in `(replay_from,
  C]` changed the representation's answers; that is a fact about the **table** (no mutation),
  read from `last_mut`, which every commit that mutates the table stores in the commit section
  whatever the representations' lifecycles. The epoch check is a second guard: the entry's
  incarnation is the one the capture saw (it never makes a raise unsafe to skip: a mismatch only
  forces a write).
- `root` holds exactly the commits `≤ C` (Phase 11 publication order; prune installs only raise
  `lower ≤ H ≤ C`). The `Arc` keeps that generation alive until the write ends (memory: at most
  one extra generation per representation during a checkpoint that overlaps a swap, and for an
  index the containers that commits path-copy meanwhile; counted in the estimate).
- `wal_now` is the engine's WAL appended-bytes counter (13b `Durable::appended_counter`), read
  once per capture.
- **Help checkpoints write no representation file** (code review of item 5b, M1; decided by
  agent judgment, delegated 2026-11-02): a stalled committer's checkpoint (ADR 0014 amendment
  12, inside `commit()`) turns a `Write` into `Keep` when the entry is a persisted one
  (`RepPersist::replay_from > 0`, of any epoch: code review of item 6, L5 — a kept entry is
  sound across incarnations, see below, and the stored old epoch makes the next regular capture
  write), else into `RebuildRequired`; its other decisions are the table's. A representation
  write takes 0.3–0.6 s per million projected rows (item 5b measurement), which a committer
  must not wait for; the next regular checkpoint writes. **The keep is capped** (code review of
  item 6, M1): once the entry holds back at least `2 × max(checkpoint_wal_bytes / 2,
  file_bytes)` of WAL since its `replay_wal`, the help checkpoint installs `RebuildRequired`
  instead (the writer stays attached, `RepPersist` is cleared, the install releases the WAL,
  the next regular checkpoint writes a file). Help checkpoints run once per entry-less LSM
  table that reaches `l0_stop` uninstalled runs, so without an executor and without user
  checkpoints they are the only checkpoints of a workload that keeps creating tables; the cap
  keeps a representation from holding the WAL across all of them. Between help checkpoints
  nothing moves the system component's `replay_from` either, so such a database's WAL is bounded
  only by its checkpoints (as before Phase 14); the cap bounds what a representation holds
  beyond the last checkpoint.
- **Write** (step 4, outside every engine lock but the manifest mutex in short holds for
  `allocate`, the checkpoint pin held): projection — `write_segment_file(vfs, id, &header,
  &root.delta)` with `header = SegmentFileExpect::for_projection(def, table, config.block_rows)
  .header(C, next_sequence)`; the writer reads `merge_cursor(C)` itself in each pass, in
  chunks that fill the block being encoded; two passes when the projection has Text columns
  (dictionaries, then blocks), one otherwise; buffer ≤ 1 MiB plus one block plus the block
  index (≈ 150–300 bytes per block) plus the cursor's sorted tail copy (≤ N entries) plus, per
  Text column with `d` distinct values, its dictionary: ≈ 38–41 bytes per distinct value
  measured (the pass-1 `BTreeSet` of `Arc`s, then the sorted 16-byte `Vec`; the strings are
  the root's), unavoidable while codes are the sorted dictionary's (review of item 2, M1).
  Every error retires the file (13a orphan). Index — the index file from the
  `IndexRoot`: values in `PMap` order, each `PBitmap`'s chunks serialized with `serialize_into`,
  D's `PBitmap` the same way (already ordered by sequence; no sort, no timestamps). No authority
  read, no root cell or writer access. Each writer syncs its file; the checkpoint's one
  `sync_dir` covers them. The checkpoint's maintenance pin at `C` is held for the whole write
  (hundreds of milliseconds per million rows), so GC, prunes and compactions cannot move their
  horizons past `C` meanwhile; no commit waits for it (code review of item 5b, L5). Both writers
  report their largest buffer to `CheckpointStats::max_buffered` (the segment writer's 1 MiB
  buffer, or a larger piece it appended at once; L6).
- **Install** (step 5, manifest mutex): the derived map of `next` is built from the decisions as
  in the table, applied to the entries **current at install time** (a concurrent install never
  changes derived entries: only checkpoints write them, and checkpoints are serialized by the
  checkpoint-run mutex). 13a's install check extends to derived entries: every kind 5 entry of
  `next` names a file that the current manifest references or this checkpoint created (release
  builds too; `CheckpointCorrupted` before the manifest is written). After `install`, still
  under the manifest mutex, `RepPersist` is set to describe the installed entry: `Write` →
  `{replay_from = C, file_bytes, replay_wal = the capture's wal_now, epoch = the capture's
  epoch}`; `Raise` → `replay_from = C`, `replay_wal = wal_now`, `epoch` = the capture's;
  `Keep` → unchanged; `RebuildRequired` → `replay_from = 0`. If the representation was rebuilt
  between capture and install, the stored epoch is the old one, so the next capture writes
  (never raises). `retire_replaced(&previous)` retires replaced and dropped derived files with
  the rest (13a), `cleanup()` follows.
- **No-op rule** (13a step 3, extended): a checkpoint at the current manifest's `checkpoint_ts`
  installs nothing iff every table ticket is clean and every representation's decision is
  `Raise` or `Keep` with an unchanged entry or `RebuildRequired` with a kind 4 entry already.
  So a representation that attached since the last manifest is persisted by the next
  checkpoint even without commits.
- **On error** (a write or the install): the files this attempt created are retired (13a), the
  previous manifest stays in force, `RepPersist` is unchanged.
- `Engine::checkpoint_flushing()` (13b) also forces `Write` for every changed attached
  representation (doc updated: "every component's `replay_from` reaches the checkpoint").
- **`written_at` and `replay_from`.** A raised entry keeps a file written at an earlier
  `written_at < replay_from`; the file is still the representation's state at `replay_from`
  because no mutation of its table committed in between (prune installs and in-memory swaps
  change the root but not the answered state: P1 holds for the old file at the new point).

**Laggards and composition with LSM rule A.** Retention is the minimum over every component (P2);
an LSM table held by rule A and a representation held by decision 4 are independent minima, and
recovery replays from the lower one, each component skipping records at or below its own
`replay_from` (13a; 13b's forward note "keep `replay_from < checkpoint_ts` working" holds: a
derived entry may be below `checkpoint_ts` like a held LSM table). **Retention bound** (criterion
4c): after an install, an attached changed representation holds back less than `max(cwb/2, F)`
of WAL measured from its `replay_wal`; with the checkpoint task (a checkpoint every `cwb` of
appended WAL) the WAL it holds stays below `max(1.5 × cwb, F + cwb)` plus one segment, the
frames appended during one checkpoint and the frames in flight when a position is read (13b's
bound, same derivation). A representation that is not attached is `rebuild-required` at the
next checkpoint and holds nothing. Help checkpoints (no executor) keep an entry until it holds
back `2 × max(cwb/2, F)` and then release it (`RebuildRequired`, above; code review of item 6,
M1). A database without LSM tables has **no checkpoint task**
(13b: the task is spawned with the first LSM table), so there the bound does not apply: an
attached representation's kept entry, like a full-state table, holds the WAL until the next
manual checkpoint, as every component did before Phase 14 (code review of item 5a, L6).

### Recovery

13a's steps, amended (`crates/rizzdb-txn/src/recovery.rs`; names other than the trait methods are
the implementer's). The order follows the code (review finding 2): the re-persist runs on the
recovered state before `recovery::finish`, which creates the WAL that `from_parts` needs, and a
truncated recovery's quarantine requires `min_replay_from ≥ visible_ts`, derived entries
included, before it runs.

1. **Plan** (`rizzdb-log`): kind 5 decoded; the catalog checks above; `RecoveryReport::components`
   counts persisted derived entries. **Lease** (13a's pre-replay extension):
   `FILE_ID_LEASE + 4 × ⌈replay bytes / spill_unit⌉ + (persisted derived entries)` — the
   re-persist writes one file per representation.
2. **Open components**: tables as 13a/13b; then, unless `load_representations` is off, every kind
   5 entry: projection → `load_segment_file(.., SegmentFileExpect::for_projection(def, table,
   config.block_rows), t0 = replay_from)` (the after-replay S10 check reads
   `LoadedSegment::header.next_sequence`) → a private `DeltaWriter`
   over it (generation `shared.next_generation()`, empty delta), `lower = replay_from`; index → `IndexWriter::from_file`,
   `lower` from the file. A failing check makes that representation **rebuild** (P3, reason
   recorded). Each loaded writer is held by `EngineReplay` with its `replay_from` and a flag
   "replayed a mutation".
3. **Replay** (routing above): `EngineReplay::apply` gives each loaded writer of the record's
   tables with `replay_from < ts` the record, **under `catch_unwind`** (Phase 11's apply
   discipline; a panic drops that writer and rebuilds the representation, reason "replay
   panic"). Projection: the commit-section apply into the private writer (delta append; seals
   at N; nothing published). Index: **replay-exact apply** — for a row outside D, a put of `v`
   removes the bit of its latest value (if any, and ≠ `v`), sets `v`'s bit and `latest = v`; a
   delete removes the latest bit and clears `latest`; a row in D (loaded dirty) gets the bit and
   the dirty code added and `latest` set (resolved), without `dirty_since`/`dirty_by_ts`. No
   row enters D during replay. `StopBefore` is unchanged (P3: no truncation can reach a derived
   `replay_from`).
4. **End replay**: authorities first (13a/13b: coverage `[visible_ts, visible_ts]`, pruned at it);
   then every loaded index gets `lower = visible_ts` and `rows`/`root.rows` recomputed from
   `latest` (also with an empty loaded D: replay-exact apply makes it inexact below the last
   replayed commit), and each index writer **settles** its loaded D: the rows whose latest is still `UNKNOWN` are
   resolved from the authority at `visible_ts` — by `get` in ascending `RowId` order when they
   are at most `max(work_batch, rows / 64)`, otherwise by one ordered `scan_chunk` pass over the
   table (chunks of `work_batch`) merged with them; then every row of D keeps only its latest
   value's bit; D and the dirty maps are cleared; `lower = visible_ts`; `rows` and
   `root.rows` are recomputed from `latest`. `RecoveryReport::settle_rows` and `settle_nanos`
   record it. A read error rebuilds that index (reason recorded, the error reported, the open
   continues, P3). Each loaded projection merges its delta runs on the private writer
   (`merge_runs` until none is due), since replay seals runs without the task that merges them
   (up to ≈ 330 k replayed entries at the 4× reopen). Projections keep their delta; `lower`
   stays `replay_from` (snapshots below
   `visible_ts` never exist after open; Phase 11 rewrites reclaim the delta as the horizon
   moves).
5. **Re-persist** (13a step 5 at `visible_ts`, when 13a requires one): the recovery capture
   (`CheckpointCapture::for_recovery`) carries one `RepCapture` per representation of the
   catalog: a loaded writer that replayed a mutation → `Write` from its private root at
   `visible_ts` (the root it would publish); one that replayed none → `Raise`; every other
   representation (kind 4, created in the tail, dropped by P3) → `RebuildRequired`. So after the
   re-persist every persisted component is at `visible_ts` and `finish`'s quarantine
   precondition holds. Without a re-persist the chosen manifest's derived entries stay.
6. **Finish** (13a): quarantine, fresh segment, orphan cleanup (derived files included through
   `files()`).
7. **Engine start** (`from_parts`): every loaded writer is inserted into `section.sync`, its root
   published, lifecycle `Attached`, `applied = visible_ts` (Phase 11 attach order: root →
   lifecycle → applied); its `RepPersist` describes its entry in the manifest now current (the
   re-persist's, else the chosen one) with `replay_wal = 0` and `epoch` = its current epoch; the
   tables' last-mutation timestamps start at the last replayed commit that mutated them (0 if
   none). Every representation **not loaded** at open (P3 drop, `load_representations = false`,
   kind 4, created in the tail) starts with `RepPersist::replay_from = 0`, whatever the manifest
   names, so its first attached capture writes (never raises a file that was not loaded).
   Representations to rebuild start `Registered` (handover, unchanged). Nothing can
   commit yet (P4), so no subscription and no catch-up.

**Upgrade and older databases:** a format 1 database and a 13a/13b database have only kind 4
derived entries: every representation is rebuilt after open (as today) and persisted by the
first checkpoint after it attaches.

### Builds (handover and compaction), streaming

- `ProjectionBuild::build` and the compaction's `build_segment` push each `scan_chunk` into a
  `SegmentBuilder` (no `Vec` of all rows); `IndexBuild::build` calls `writer.load` per row of
  each chunk (no `scan_in_chunks` collection). `scan_in_chunks` remains for tests only (or is
  removed). Their transient memory becomes one chunk plus the result.
- `SegmentBuilder` encodes each block when it is full: `Int64` frame of reference immediately,
  `Text` codes in insertion order of a per-column interning map (`HashMap<Arc<str>, u32>`), the
  rest plain; `finish` sorts each dictionary and remaps the block codes (re-packing, one block at
  a time). Peak: the final segment + one block of values + per `Text` column a **transient
  term linear in its distinct values** `d` (review of item 1, M1): the map's table (25 bytes
  per bucket, load factor 7/16–7/8, and the previous table while the last resize moves the
  entries), then at `finish` a 16-byte insertion order that the map drains into before it is
  freed. `Segment::builder_transient_bound` computes it: ≈ 45–86 bytes per distinct value
  (the strings are the dictionary's and are not transient). A build of a unique Text column
  over 1.2 M rows would hold ≈ 51–98 MiB transiently; no projection of the 4× run or the L1
  workload projects a high-cardinality Text column (the term is ≈ 75 KiB for the L1
  `category` column with 1 000 values and 0 for `(k, ver)`).

### Memory (estimates for criterion 6)

The 4× run: 1.19 M rows loaded (`k` = sequence order, 150–249-byte pads), 2 000 commits/s for
300 s (67 % updates, 19 % inserts, 14 % deletes), GC every 100 ms; 13b measured live heap 30.7–
33.1 MiB in the load, 67.7–67.8 MiB in the workload, 22.6–24.9 MiB at the reopen. All sizes in
MiB.

| Part | Size (MiB) | Basis |
| --- | --- | --- |
| Segment `(k, ver)` | ≈ 6.2 | row ids 1.2 M × 11 bits = 1.6; `k` FOR 11 bits = 1.6; `ver` 3 bits = 0.4; validity `Vec<bool>` 2 × 1.15; zone maps 0.2 (16-byte `RowId`s would add 18.5: decision 10) |
| Projection delta | 8.6–17.2 | compaction when `len > max(16 N, rows / 8 = 150 k)` and half reclaimable: 150–300 k entries × ≈ 60 B (chunk slots 16 + 2 × 8 B + run entry 24 B + row set) |
| Swap transient | + 6.2 segment + ≤ 17.2 follower | a compaction or rewrite while readers hold the old generation |
| Index on `ver` | ≈ 7.6 | latest values 1.32 M × 4 B = 5.0; ≈ 10 values, 1.2 M bits as Roaring ≈ 1–2; D after 100-ms GC passes ≈ 2–4 k rows × ≈ 200 B < 1 |
| Checkpoint write | + ≈ 3.5 | one chunk (≈ 0.3), ≤ 1 MiB buffer, the block index (≈ 0.3), the cursor's tail copy (≤ N entries), containers path-copied by commits while the write holds the old index root (≤ one bitmap ≈ 2); per projected Text column ≈ 40 B per distinct value (review of item 2, M1; 0 for `(k, ver)`, ≈ 40 KiB for the L1 `category`, ≈ 47 MiB for a unique Text column over 1.2 M rows) |
| Build stage | ≈ 13.4 | final segment + one chunk (≈ 6.5) and the index writer (≈ 6.9); streaming builds |
| Builder Text interning (transient, review M1) | 0 | ≈ 45–86 B per distinct value of each projected Text column (`Segment::builder_transient_bound`); `(k, ver)` has none. A projection of a unique Text column over 1.2 M rows would add ≈ 51–98 MiB during its build and compactions |
| Reopen | ≈ 32 | segment 6.2 + index 7.6 + delta from at most `max(1.5 × cwb, F + cwb)` ≈ 96 MiB of WAL ≈ 330 k records ≈ 19; replay-exact index: no D growth |

Workload: 67.8 + 22.4–31.0 ≈ **90–99 MiB** steady, **≈ 126 MiB** at a swap with a checkpoint
write in flight. Build stage: 33.1 + 13.4 ≈ **47 MiB**. Reopen: 24.9 + 32 ≈ **57 MiB** (≤ 60 with
the re-persist's buffers). Verification: 39.4 + 31 + one range scan result (65 536 rows × 2
Int64 ≈ 1) ≈ **72 MiB**. Ceiling 160 MiB: margin ≥ 34 MiB at the worst estimated point. Under
the 13b ceiling (128 MiB) the worst point would leave 2 MiB, which is why the ceiling grows
(decision 12).

### Concurrency

- **Commit section:** per commit, one Relaxed store of the last-mutation timestamp per table it
  mutates (the full-state authorities' `last_mutation_ts` generalized). The checkpoint capture
  iterates `section.sync` (already owned by the section) and adds one root clone (the writer's
  own `Arc`, no root-cell lock), one epoch load and four atomic loads per representation
  (O(representations), no row work; work-bound test).
- **Writes** of segment and index files run with no engine lock (the root is an immutable `Arc`);
  readers, commits, swaps and prunes proceed. The manifest mutex is taken only for `allocate`
  and the install (13a).
- **Lock order:** unchanged from 13b; no new edge (the capture reads the writers the section
  owns; the install writes `RepPersist` atomics under the manifest mutex).
- **Recovery** is single-threaded until `open` returns; the attach at open publishes in the
  Phase 11 order before any reader exists.
- **Publication protocols:** none new (the capture reads writer state inside the section; the
  attach at open has no concurrent reader). The existing loom models pass; no new model.

### ADR amendments on acceptance

ADR 0022 is accepted with these clarifications (recorded in its `Amendments` section in the
approval commit):

1. **Persisted at the checkpoint timestamp from the covered root** (decision 1): a checkpoint
   materializes an attached representation at `C` (segment ⊕ delta, or the index root); the
   in-memory segment's `T0`, compactions and swaps stay in memory without files. Replaces
   "the current segment at its `T0`" and "compaction writes a new segment file and installs it
   through the checkpointer".
2. **Index file = the published root** (bitmaps, D as row sequences, lower, rows);
   the writer's tables are reconstructed at load; replay is exact and D is settled at the end
   of replay (decisions 3, 9). Replaces "rows touched during replay are dirty until a prune
   settles them".
3. **Rewrite rule** `max(checkpoint_wal_bytes / 2, F)` for changed representations; unchanged
   ones are raised; re-persist and `checkpoint_flushing` force a write (decisions 4, 8).
4. **Laggard** = not attached at a capture → `rebuild-required` at that install (decision 5).
5. **Derived content failures rebuild** (file checks, replay panic); manifest-structure
   violations, WAL gaps and truncations are decided as for the other components (decision 6,
   P3).
6. **Loaded representations attach at open** without the handover (decision 7).
7. **Resident in P1** (decision 2); the segment format is pageable; paging is later.
8. Formats: `<id>.seg` (blocks with CRCs, meta region, footer), `<id>.idx` (small-file envelope,
   portable Roaring), manifest kind 5; `ColumnId`s and `schema_columns` recorded (ADR 0020).

ADR 0018 gets an amendment note: persisted derived components hold the WAL (`min_replay_from`
includes them); the retention bound of decision 4; `rebuild-required` stays the only state that
does not hold it. ADR 0016 gets an amendment note: a representation loaded at recovery attaches
at open without the handover (amendment 7's lifecycle gains the path `Attached` at open).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| `SegmentBuilder` vs `Segment::build` on random rows of every type (Text with duplicates, NULLs, empty, 64 KiB values; 0, 1, 1 023–1 025, 10 000 rows); packed row ids: `row_id`, `position`, `insertion_point` equal the unpacked form | proptest | 1, 6 |
| `DeltaRoot::merge_cursor` chunks concatenated equal `merge_scan` at random `ts` and chunk sizes over random histories with swaps, rewrites and run merges | proptest | 2 |
| Segment file: round trip (written from a root, loaded, equal rows at `written_at` and equal `Segment`); every truncation, every bit flip, wrong id, wrong `FileRef`, each rule S1–S12 crafted with valid CRCs → `CheckpointCorrupted` naming the rule | proptest + unit | 1 |
| Index file: round trip from random index histories (puts, deletes, prune installs at random horizons): the loaded writer equals the original in bitmaps, D, `dirty_values`, `latest` outside D, and codes restricted to values that have bits (the original keeps codes of fully pruned values); every rule X1–X10 violated by a crafted file; truncations and bit flips | proptest + unit | 1 |
| Manifest kind 5: codec round trip with kinds 4 and 5 mixed; decode rules (order, duplicates across kinds, `replay_from > checkpoint_ts`, file id rules); a 13b manifest decodes unchanged; `min_replay_from` and `files()` include kind 5 only | proptest + unit | 1, 4 |
| Index replay-exact apply then settle equals a fresh build from the model at `visible_ts` (bits exact, D empty, `rows` exact), for loaded writers with random D, including `UNKNOWN` latest values resolved by authority reads | proptest | 3 |
| Decision table: one test per row (not attached; no entry; epoch changed; unchanged → raise with the file kept and `written_at < replay_from` accepted at reopen; forced by `checkpoint_flushing`; threshold reached with tiny `checkpoint_wal_bytes`; below it → keep); the no-op rule with a newly attached representation | integration | 2 |
| Content equality after every checkpoint of the crash loop and the interleaving tests (segment rows = projection of the shadow state at `written_at`; index bitmaps ⊇ values, exact outside D); hand check: capture outside the section fails it | integration | 2 |
| Re-persist decisions (recovery step 5): a loaded representation that replayed a mutation is written, one that replayed none is raised, every other one is kind 4; a representation dropped by P3 on a clean reopen (no re-persist) writes at its first attached checkpoint instead of raising its corrupt file | integration | 3 |
| Exit 6 at open: persisted entries → `Attached` when `open` returns, `builds` 0, forced queries at `visible_ts` equal the model with no wait; kind 4 entries, tail-created representations, a corrupted `.seg`, a corrupted `.idx`, a missing file, a replay panic (`inject_rep_panic` at a replayed ts), a settle read error (read-fault authority) → rebuilt, reported with the reason, open succeeds | integration | 3 |
| Raise across incarnations (review finding 1): without an executor, persist at `C1`; commit to the table; inject a disconnect; drive the handover to rebuild and re-attach with commits before and after `Tb`; checkpoint (must `Write`, not `Raise`); crash; reopen → loaded content equals the model. Same with the rebuild between a capture and its install (checkpoint hook): the install stores the old epoch and the next checkpoint writes. Must fail with the epoch check and `last_mut` replaced by a writer-side change mark (hand check) | integration + crash | 2, 3 |
| Settle paths: point reads (small D) and the ordered-scan merge (D above the threshold) give the same result; a large-D recovery (read-only snapshot held across the workload) is measured once | proptest + measurement | 3 |
| Recovery matrix (13a `FixtureBuilder` extended with derived entries and files): {derived ahead of its LSM table (rule A held), derived behind its table, derived behind the system, derived at `checkpoint_ts`, kind 4, representation created after the manifest, two representations on one table at different points} × {empty tail, torn tail}; each equals the model, representations loaded where persisted | integration + crash | 3, 4 |
| Retention: segments deleted only past every persisted `replay_from`; a disconnected representation becomes kind 4 at the next checkpoint and its WAL is released by that cleanup; the bound test (4 × `cwb` with tiny settings, held bytes asserted at every checkpoint); both rule-A orders | unit + integration | 4 |
| Crash at every `SimVfs` operation: checkpoint writing `.seg` and `.idx`; checkpoint turning one kind 4; checkpoint raising; recovery that loads, replays, settles, re-persists (with a held LSM table); then the second recovery's exact-directory check; `derived_rebuilt` empty throughout | crash | 5 |
| Crash loop `--storage lsm --iterations 20 --seed 1..10` (`release-checked`), representations checked and asserted loaded after every recovery with persisted entries; process-kill 20/20 (debug and release); harness accepts an error only after `halted()` | crash | 5 |
| Differential suites with reopen steps (row and query suites; tiny LSM settings): loaded representations answer like the model and like a rebuilt engine | proptest | 3, 9 |
| `representation_bytes()` against the counting allocator: building one projection and one index of 100 000 rows in an otherwise idle engine, reported within ±25 % of the allocator delta (`rizzdb-memory` self-test, 13b retro: instrumentation reviewed); `CheckpointStats` bytes per kind equal the sizes of the files on disk after checkpoints taken while two threads commit | unit + integration | 6, 7 |
| Work bound with representations (capture: no row work, O(tables + representations) steps) | CI | 8 |
| 4× run with `--representations`: build stage sampled; a third reader issuing forced projection range scans (`k` in a range of 100, `(k, ver)`) and forced index lookups (`ver = v` for `v ≥ 4`, small sets), each row checked against the digest with before/after version bounds (13b's key-range rule); verification: projection scanned in ranges of 65 536 keys and every index value's row set compared exactly with the digest (no writers) | measurement | 6 |
| Recovery times loaded vs rebuild (`--storage lsm`, 1 M rows); write amplification 600 s × 3 at `--l0-phase` 1–3 with representation bytes reported; latency 60 s × 3 | measurement | 3, 7, 8 |
| 10-minute correctness run; full DoD; `RIZZDB_LSM_TINY=1` suite; a 13b database fixture opens, rebuilds, then persists at the next checkpoint | regression | 9 |

## Open questions

None. Decided by agent judgment (delegated 2026-11-02): decisions 1–14 under "Decisions taken by
agent judgment" (2, 12 flagged for the P1 joint review).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer
`Work-Item: phase-14/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `rizzdb-column`: FOR-packed row ids per block in `Segment`; `SegmentBuilder` (streaming, insertion-order Text codes remapped at `finish`); `Segment::build` via the builder; `Segment::heap_bytes`; `DeltaRoot::merge_cursor`. Engine builds stream: `ProjectionBuild`, compaction `build_segment`, `IndexBuild` without collecting rows | Builder and packed-row-id proptests; `merge_cursor` proptest; existing projection, swap and index tests unchanged; a 200 000-row handover build's transient heap ≤ final representation + 2 chunks (counting allocator in `rizzdb-memory` self-test; after the review: 2 measured chunks + the builder's computed terms, also for a high-cardinality Text projection, flat in `N`) | — | Reviewed | `8f39846`, `fba2b86` (docs); review `701c199`, docs commit "Phase 14 item 1 reviewed" |
| 2 | Segment file format (`rizzdb_column::file`): `write_segment_file` (two-pass Text, from a `MergeCursor`), `load_segment_file` with S1–S12; `rizzdb-column` → `rizzdb-log` path dependency | Segment-file round trip, corruption and decode-rule tests (exit 1, segment part) | 1, 3 | Reviewed | `8519714`, docs commit "Phase 14 item 2 implemented"; review `f5c2635`, docs commit "Phase 14 item 2 reviewed" |
| 3 | `rizzdb-log`: manifest kind 5 (`DerivedState::Persisted`, decode rules), `min_replay_from`/`files()`/`retire_replaced` with derived files, `FileKind::Segment` and `FileKind::Index`, plan checks, `ReplayTarget::derived_replay_from` and replay routing, lease term, `RecoveryReport` fields; `FixtureBuilder` writes derived entries and files | Manifest tests (exit 1, manifest part); routing unit tests (record applied only to derived; validated only for tables); retention unit test (exit 4a) | — | Implemented | `14ebff1` |
| 4 | Index file and writer reconstruction (`rizzdb-txn`): write from `IndexRoot`, `IndexWriter::from_file` (X1–X10, inversion, `UNKNOWN`), replay-exact apply, end-of-replay settle (point reads and ordered-scan paths); `check_writer` strengthened (bits of a D row = its dirty codes; clean rows exact) and the debug assertion; index `heap_bytes` | Index-file round trip and corruption tests (exit 1, index part); replay-exact + settle proptest; settle-path equivalence | 3 | Reviewed | `0997e19`; review `9f1b7ef`, docs commit "Phase 14 item 4 reviewed" |
| 5a | Engine checkpoint decisions and install: per-table last-mutation timestamps, `RepPersist` with epoch, the capture over `section.sync`, the decision table, install of the derived map (install check, `RepPersist` update, retirement), no-op rule, `checkpoint_flushing` | Decision-table tests (exit 2) with stub writes; work-bound test (exit 8, CI part); retention tests 4b, 4c | 3 | Reviewed | `04428c2`, `b515649`, docs commit "Phase 14 item 5a implemented" (item 3 review fixes: `1ea4e4a`); review `7c9d8b6`, `5e9dc02`, docs commit "Phase 14 item 5a reviewed" |
| 5b | Representation file writes in the checkpoint (projection from `merge_cursor`, index file), `CheckpointStats` per kind, `Engine::representation_bytes`, content-equality hook in the interleaving tests | Content equality (exit 2); `CheckpointStats` vs files on disk with concurrent commits; `representation_bytes` vs the counting allocator | 2, 4, 5a | Reviewed | `57b6a46`, `19a12ed`, docs commit "Phase 14 item 5b implemented" (item 5a review fixes: `7c9d8b6`); review `4f02b38`, docs commit "Phase 14 item 5b reviewed" |
| 6 | Engine recovery: open derived components (load, P3 fallbacks, `load_representations`), replay into private loaded writers under `catch_unwind`, end-replay order (authorities, then index settle), re-persist `RepCapture`s before `finish`, attach at engine start, report fields | Exit-3 open tests (every fallback case); raise-across-incarnations test; recovery matrix with derived fixtures, including retention 4d (both rule-A orders); differential suites with reopen steps | 5b | Reviewed | `70f9d39`, docs commit "Phase 14 item 6 implemented" (carried findings: 5a review M1 and L3, item 3 review L3); review `e1ffb2c`, docs commit "Phase 14 item 6 reviewed" |
| 7 | Harnesses and first measurement of every measured criterion (one run each, before the campaign): `rizzdb-memory larger-than-memory --representations` (build stage, third reader, verification of representations, `representation_bytes` per sample), `rizzdb-experiment recovery --storage lsm` loaded vs rebuild (plus the large-D run), write amplification 600 s, latency 60 s; results compared with the spec's estimates in the implementation notes (a miss stops the phase for a spec amendment, 13b retro) | One run of each with figures and the estimate comparison recorded | 6 | Reviewed | `eb1c276`, `b53ba67` (docs); review: commit "Phase 14 item 7 review fixes", docs commit "Phase 14 item 7 reviewed" |
| 8 | Crash and retention campaign: crash at every operation (exit 5 cases), crash-loop harness asserting loaded representations and content equality, crash loop 20/20 over seeds 1–10, process-kill 20/20, `RIZZDB_LSM_TINY` suite, 13b-database fixture test | Exit 4, 5, 9 (crash and regression parts) | 6 | Reviewed | `7a5cfc9`, docs commit "Phase 14 item 8 implemented"; review: commit "item 8 review fixes", docs commit "Phase 14 item 8 reviewed" |
| 9 | Final measurements and close: 4× run × 3 seeds, recovery times × 3, write amplification 600 s × 3 at `--l0-phase` 1–3, latency × 3, 10-minute correctness run; `docs/archive/experiments/phase-14-results.md`; spec results and retro; P1 plan and README | Exit 3, 6, 7, 8, 9 (measured parts) | 7, 8 | Implemented | docs commit "Phase 14 closed" (measurements at `01029be`) |

**Parallelism.** Items 1 and 3 touch different crates and may run in parallel; 2 after 1; 4
after 3 (it needs `FileKind::Index`; item 2 needs `FileKind::Segment` from 3 as well, otherwise only `index.rs` and a new `index_file.rs`); 5a after
3, in parallel with 1, 2 and 4; 5b joins them. Reviews of item N may run while N+1 is implemented (13a retro), with fixes as separate
commits.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 1** (`8f39846`). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **Every column is stored per block**, not only the row ids: a block holds its row ids (`base`
  plus FOR-packed offsets), and per column its validity (`Vec<bool>`) and data (`Int64` base +
  packed offsets, `Text` packed codes, `Float64`/`Bool`/`Json` plain vectors); the sorted
  dictionaries stay per column. The builder then seals a block without ever growing a
  whole-column vector (no doubling slack, no reallocation copies during a build), and the
  in-memory layout matches the file's blocks (item 2). Public signatures and results are
  unchanged; `Segment::block_rows()` is new (for item 2's writer).
- **The builder buffers typed values, not `Value`s:** per open block the row sequences, per
  column a typed vector and validity; zone maps are updated on `push`. This is less than the
  spec's "one block of values". `Text` codes are insertion-order codes of a per-column
  `HashMap<Arc<str>, u32>` (`u64` until the review, M1); `finish` drains the map into an
  insertion-order vector, frees it, sorts a `u32` permutation, and repacks each block's codes.
  A Text zone value is the interned key, so it shares the dictionary's string (review L1).
  NULL slots keep code 0 and offset 0, as before.
- **Partition 0 only:** `Segment::build` and `SegmentBuilder::push` assert partition 0 and
  strictly ascending, unique ids (`build` sorts first). `position` of an id in another
  partition is `None`, and its `insertion_point` is `len()`, since partition 0 sorts first. The
  old `insertion_points_match_partition_points` test lost its partition-1 rows but keeps the
  partition-1 and partition-2 probes.
- **`MergeCursor::next_chunk(max)`** does O(`max`) work: every segment row and delta entry it
  passes (tombstones and versions newer than the snapshot included) counts toward `max`, plus
  at most one row's entries gathered together, so a chunk may be shorter than `max` or empty
  before the end; `is_done()` reports the end (review L3; item 1 first returned an empty
  vector only at the end, with O(delta) per call in the worst case). Its proptest lives in
  `generation.rs` because it reuses that module's swap helpers (compactions at `max(H, t0)`
  and rewrites at `H`, swapped in through `GenerationBuild`); it also reads cursors opened
  mid-history one chunk per later step while the writer appends, merges runs and swaps
  (review L4).
- **`scan_in_chunks` stays**, for `Authority::scan`, transaction scans and tests. No build uses
  it any more.
- **The build-transient self-test** (`rizzdb-memory build-transient`, run by the `rizzdb-bench`
  test `handover_builds_stream_within_two_chunks`) loads `N` `items` rows and `N` rows of
  `tags (id, name)` with every name distinct. It warms the LSM caches with one full chunked
  scan per table, then builds the projection `(id, category, value)`, the index on `category`
  and the high-cardinality projection `tags (id, name)` through the handover, with no
  executor and nothing committing. A thread polls the counting allocator during each build.
  "Transient" is the peak minus the heap once attached. As changed by the review (M2): the
  bound of a projection build is **two measured chunks** (the largest allocator growth of
  holding one `work_batch` chunk over a full scan of the table: 41–42 KiB, the chunk's
  vector, since the warm caches share the rows) **plus `Segment::builder_transient_bound`**
  (open block, block vector, Text interning); an index build's is two measured chunks. The
  self-test runs at `N / 4` and `N` and also asserts that the low-cardinality builds'
  transients grow by at most their bound's growth plus one chunk (a descheduled sampler can
  miss a chunk's lifetime). Item 1's first bound, two chunks counted **with** their decoded
  rows (189 KiB each, as a read from cold runs would own them), was ≈ 3× slack against the
  measured transient. **The cold-LSM decode path is not measured**: here every chunk's rows
  are shared with the warm caches; a cold build would hold one chunk's decoded rows on top.
  `N` is 200 000 by default and in release test builds; the debug test (both nextest jobs)
  runs `N = 100 000` (≈ 27 s; ≈ 62 s at 200 000 in debug, ≈ 15 s in release; review L2).
  The full 200 000-row run is release-only.
- **Measurements** (200 000 rows, release; the same self-test run on the code before this
  item):

  | Build | Before (collect-all) | After (streaming) |
  | --- | --- | --- |
  | Projection build transient | 29 087 KiB | 118 KiB |
  | Index build transient | 8 192 KiB | 35 KiB |
  | Projection segment after build | 11 881 KiB (59 B/row) | 1 914 KiB (9.6 B/row) |

  The old segment was larger than its 16-byte `RowId`s explain. `Segment::build` collected
  `row_ids` from `rows.into_iter()`, and that in-place collect reused the 40-byte-per-entry
  buffer of the row vector (≈ 10 MiB at 262 144 capacity) without shrinking it. The builder
  removes this.
- **Must-fail checks** (by hand, reverted): (1) remapping `Text` codes to their insertion codes
  in `finish` fails `segments_round_trip` and `builder_equals_the_unpacked_form`; (2) letting
  the merge cursor take entries up to `ts + 1` fails `merge_cursor_equals_merge_scan`; (3) the
  self-test on the pre-item code exceeds its bound (table above). Review fixes: (4) a Text
  zone value cloned from the incoming value fails `builder_equals_the_unpacked_form` (zone
  value shares its string); (5) a `next_chunk` without the work budget fails
  `merge_cursor_calls_are_bounded_by_max`; (6) a `build_segment` (handover builds and compactions)
  that collects its rows before pushing them exceeds the projection bound (6 141 KiB at 50 000 rows, 24 377 KiB
  at 200 000) and fails the flatness check.
- **Review fixes** (`701c199`, Review log rows of item 1): the choices they needed — the
  short-or-empty chunk contract with `is_done()` rather than a documented O(delta) call, the
  computed `builder_transient_bound` in `rizzdb-column` rather than constants in the bench, the
  flatness tolerance of one chunk, and `N = 100 000` for the debug test — are decided by agent
  judgment (delegated 2026-11-02).
- **Self-test after the review** (release, `N` = 200 000; the `N / 4` run in parentheses):

  | Build | Representation | Transient | Bound (2 chunks + builder terms) |
  | --- | --- | --- | --- |
  | `items` projection `(id, category, value)` | 1 917 KiB (494) | 114 KiB (106) | 265 KiB = 83 + 181 (237) |
  | `items` index on `category` | 2 167 KiB (787) | 35 KiB (56) | 83 KiB (83) |
  | `tags` projection `(id, name)`, 200 000 (50 000) distinct names | 4 516 KiB (1 118) | 6 403 KiB (1 622) | 9 773 KiB = 84 + 9 688 (2 543) |

  The `tags` transient is ≈ 33 bytes per distinct value: the interning table at its final
  size (25 bytes × 262 144 buckets = 6 400 KiB), net of the dictionary that `finish`
  allocates only after the map is freed. The bound adds the previous table of the last
  resize (the sampler did not catch that moment).

**Item 2** (`8519714`). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **Interface beside the spec's:** `SegmentFileHeader` gains `next_sequence` (the meta field,
  from the capture's header; the spec's struct lacked it). `load_segment_file` returns
  `LoadedSegment { segment, header }`, `header` holding the file's `written_at`,
  `next_sequence`, `block_rows` and `schema_columns`, so item 6 can make S10's after-replay
  check. `SegmentWriteStats { rows, blocks, bytes, passes, dict_values }`. After the review
  (L3, M2) the loader takes a `SegmentFileExpect` and the writer a `&DeltaRoot`; see "Review
  fixes" below. `rizzdb-column` depends on `rizzdb-log` and `crc32c` (both workspace
  crates already; no new dependency).
- **One block encoder for both:** the block encoding of `SegmentBuilder` moved into a
  `pub(crate) BlockEncoder` (row-id frame of reference, per-column validity, data and zone
  map), which the builder feeds insertion-order codes and the writer feeds final dictionary
  codes. A file block is therefore byte-for-byte the encoding of the in-memory block built
  from the same rows (asserted in the crafting bench), and the loaded segment equals
  `Segment::build` of the rows (round-trip proptests). NULL slots hold zero (offset, code,
  float bits, `false`; JSON length 0, loaded as the builder's `null` JSON).
- **Writer:** pass 1 (only with Text columns) collects a `BTreeSet<Arc<str>>` per Text column
  (transient linear in the distinct values, like the builder's interning); pass 2 looks codes
  up by binary search. The cursor is read in chunks that fill the block being encoded
  (`block_rows − pending`), not in chunks of `work_batch`: no lock is held, and the value
  buffer is then one block; both passes loop on `is_done()` (short or empty chunks, item 1
  review L3). Encoded blocks are buffered and appended at 1 MiB. A root that breaks the
  contract (order, partition, `next_sequence`, types) panics, as `SegmentBuilder::push` does:
  it is a caller bug, and the writer never writes a file its loader would reject. After the
  review (M2) a Text value missing from pass 1 is an error instead (below).
- **Rule names and order:** every reason starts with `"S<n>: "`; block rules add `"block b: "`.
  S1–S8 run on the footer, header and meta region; then each block runs S9–S12 before the next
  block is read.
- **Rule details the spec left open:** S1 also checks the footer's own CRC, its reserved word
  (0) and a length of at least 48 bytes. S3 also requires `meta_offset ≥ 16`. S4 covers every
  parse failure of the meta region (counts beyond the region, `has_values` not 0 or 1, invalid
  zone values), as "meta fully consumed"; changing the column count fails the zone parse (S4).
  Column type tags are kept raw, so an unknown tag fails S5. S9 includes a block shorter than
  its CRC and widths above 64 for the row ids, `Int64` and `Text`; S10 includes a sequence that
  overflows `u64`. **S11 is extended** so that an accepted file decodes to exactly one segment:
  packed padding bits zero (row ids, `Int64`, `Text`), NULL slots zero, `Float64` canonical bits
  (the format says "canonical"), and `Int64` base + offset ≤ `i64::MAX` (`Segment::value` wraps
  while `filter_block` compares in `i128`, so an overflowing offset would make reads and
  filters disagree). S12 checks `has_values` against `null_count` first, then compares the
  zone recomputed from the decoded block (Text zone values are the dictionary's `Arc`s, as in
  a built segment).
- **Fixtures:** `rizzdb_column::file::write_fixture_derived_file` (doc-hidden) is a
  `DerivedFileFn` for `FixtureBuilder::derived_files`: a real segment file for a projection
  (from the model's rows at `written_at`), the placeholder for an index (item 4's writer can
  be composed with it for item 6's recovery matrix).
- **Tests** (`crates/rizzdb-column/src/file/tests.rs`): `written_from_a_root_round_trips`
  (segment ⊕ delta with random histories, cursor at a random `ts`, `t0` above `written_at`;
  rows, `Segment` equality, header, stats); `segments_of_every_type_round_trip` (the item 1
  builder strategy: every type, Text with duplicates, NULLs, empty and 64 KiB strings, 0, 1,
  1 023–1 025, up to 2 500 and 10 000 rows, id gaps up to 2^40); `truncations_and_bit_flips_are_rejected`
  (every cut → S1 length; every bit flip → S2 header, S9 block, S3 meta, S1 footer);
  `empty_and_one_row_segments_round_trip`, `one_pass_without_text_columns`; one test per rule
  `s1_…` to `s12_…` with crafted files whose CRCs are valid (except where the CRC is the check),
  among them a copied file under another id (S2), a byte between meta and footer (S3), trailing
  meta bytes (S4), `written_at > replay_from` and a raised `written_at < replay_from` that
  loads (S6), and every S11 slot rule on hand-built one-column blocks;
  `fixture_derived_files_are_real_segments` (plan names the file, it loads as the model's
  projection at `written_at`).
- **Must-fail checks** (by hand, reverted; a script disabled one check at a time): removing the
  footer-reference check, the header check, the meta layout check, the meta `finish`, the
  representation check, the column check, the `written_at` check, the block offset and row-sum
  checks, the dictionary order check, the block CRC check, the row-id order and
  `next_sequence` checks, the Text code check, the JSON canonical check and the zone
  comparison each fails exactly its rule's test (`s1_` … `s12_`); a writer that writes
  dictionaries in reverse order or JSON text into NULL slots fails the round-trip proptests.
- **Measured** (release, `SimVfs`, block rows 1 024; one run, a temporary ignored test):

  | Projection | Rows | File | Heap after load | Write | Load |
  | --- | --- | --- | --- | --- | --- |
  | 4× run `(k, ver)` | 1.2 M | 4.0 MB (3.3 B/row) | 6.1 MiB | 128 ms (1 pass) | 37 ms |
  | L1-like `(id, category /1 000 values/, value < 10^6)` | 1 M | 6.75 MB (6.75 B/row) | 9.3 MiB | 450 ms (2 passes) | 71 ms |

  Against the estimates: the L1 file `F_p ≈ 7 MB` (criterion 7) holds; the `(k, ver)` heap
  6.1 MiB matches the memory table's 6.2 MiB (the file is smaller because validity is a bit per
  row on disk and a byte per row in memory); loading is within criterion 3's "≤ 50 ms" for the
  4× projection and above it (71 ms) for the L1 shape with a dictionary, still far below the
  1–4 s rebuild. (Re-measured in the review with a committed harness: the 71 ms was a single
  cold run; see "Review fixes".)

**Item 2 review fixes** (`f5c2635`, `Work-Item: phase-14/review`; Review log, item 2). Decided by
agent judgment (delegated 2026-11-02) where the finding left a choice.

- **H1:** S10 requires `base == ` the block's first row id (offset 0) before the order checks.
  Verified first: a file with block 1's base 6 and offsets 2, 4, 6, 8 (ids unchanged) loaded,
  and `position(id 6)` returned `None`; with block 2's base 0 and offsets 16, 18 (a base below
  block 1's) `position` missed ids 8–14. Both crafted files are now `s10_row_ids` cases.
- **L1 (canonical encoding):** S11 adds minimal row-id, `Int64` and `Text` widths, `Int64`
  base = the block's minimum (0 if all NULL), and a dictionary-coverage check after the last
  block (`"S11: column c: dictionary entry i unused"`, a bit per entry set by the fused pass;
  the writer's dictionaries hold exactly the rows' values). **`block_rows`: required equal to
  the engine's** (`SegmentFileExpect::block_rows` from `EngineConfig::block_rows`, S6) rather
  than bounded: the format has one row-to-block layout per block size, and a database reopened
  with another `block_rows` rebuilds its projections (as before Phase 14) instead of serving a
  segment the engine would never build. With these, "an accepted file decodes to exactly one
  segment" holds in the strong sense: the file is the writer's byte for byte (the module
  docs say so). `s11_canonical_encoding`, the S6 and S7 cases.
- **M1:** the meta region is streamed (`put_meta` into a `MetaSink` over the output: running
  `crc32c_append` and length, every piece through `Out::put`, which flushes before a piece
  that would overflow 1 MiB and appends pieces of ≥ 1 MiB directly); dictionary strings and
  `Text`/`Json` zone values go out straight from their `Arc`s (`put_value_to`, equal to the
  codec's `put_value`, unit-tested). Blocks are encoded into a one-block scratch and put the
  same way, so the buffer never exceeds 1 MiB. `meta_region_streams_through_the_buffer`: a
  150 000-value unique Text column (meta region > 3 MiB) reaches the file in appends ≤ 1 MiB,
  and a 1.5 MiB JSON value's block and zone values are the only appends above it; both round
  trip (must-fail: a buffer without the split fails it). **Measured** (release, a temporary
  `rizzdb-memory` mode with a file system that discards the bytes; peak live heap during
  `write_segment_file` minus before; `(id, name)`):

  | Rows, distinct names | Before (`8519714`) | After | Per distinct value beyond 1 MiB, after |
  | --- | --- | --- | --- |
  | 1.2 M, 1.2 M | 89 607 KiB | 49 028 KiB | 41.0 B |
  | 1.2 M, 200 000 | 19 338 KiB | 8 427 KiB | 37.9 B |
  | 200 000, 200 000 | 19 595 KiB | 8 427 KiB | 37.9 B |
  | 1 M, 1 000 | 2 376 KiB | 1 312 KiB | (1 MiB buffer + ≈ 290 KiB block index and block) |

  The remaining O(dictionary) term is pass 1's `BTreeSet<Arc<str>>` and the sorted
  `Vec<Arc<str>>` it becomes (16 B per value through pass 2); it is unavoidable while block
  codes are positions in the sorted dictionary, and is now stated under "Checkpoint
  decisions", Write, and in the memory table (≈ 40 B per distinct value; 0 for `(k, ver)`).
- **M2:** `write_segment_file(vfs, id, &header, &root)` reads `root.merge_cursor(header.
  written_at)` in both passes (the root is immutable, so the passes see the same rows; no
  separate `ts` argument, `written_at` is the one source). A Text value missing from the
  dictionaries and a pass-1/pass-2 row-count mismatch return `CheckpointCorrupted` naming the
  file (not testable without a cursor bug), so item 5b's retire-on-error path runs; `u32`
  length overflows return `Unsupported` (L4). **For item 5b:** build the header with
  `SegmentFileExpect::for_projection(def, table, config.block_rows).header(C,
  next_sequence)`, pass `&root.delta`, and retire the file on every `Err`.
- **L2:** `Decoder::block` unpacks each `Packed` once (`Packed::unpack_into`, sequential) into
  a reused scratch and makes one pass per column: NULL slots zero, Text codes below
  `dict_len` and coverage bits, min and max offsets, valid count; then O(1) checks per column
  (the `Int64` overflow check is `base + max offset ≤ i64::MAX` once per block, so the
  per-row check the finding proposed to skip is gone entirely), and the zone map built from
  min/max, compared by S12. Pass 1 of the writer materializes only the Text columns
  (`MergeCursor::next_chunk_of`, crate-private, in `view.rs`: the one change outside
  `file.rs`/`segment.rs`). **Re-measured** with `measure_write_and_load` (committed, ignored;
  `cargo test -p rizzdb-column --release --lib file::tests::measure_write_and_load -- --ignored
  --nocapture`; minimum of 9 runs, three invocations, on a shared machine at load ≈ 10–12):

  | Projection | Rows | File | Heap | Write before → after | Load before → after |
  | --- | --- | --- | --- | --- | --- |
  | 4× `(k, ver)` | 1.2 M | 4.16 MB (3.47 B/row) | 6.3 MiB | 85–108 ms → 84–88 ms | 39–40 ms → 7.8–7.9 ms |
  | L1-like `(id, category, value)` | 1 M | 6.77 MB (6.77 B/row) | 9.3 MiB | 336–528 ms → 311–342 ms | 38–43 ms → 11.1 ms |

  Before the fix the medians under load were 54–71 ms (4×) and 57–98 ms (L1), and the first
  runs of a process 52–96 ms, which is how the original single run measured 71 ms. Loading is now well within
  criterion 3's ≤ 50 ms sub-estimate for both shapes. The write is dominated by the per-row
  dictionary work (the `BTreeSet` insert and the binary search, ≈ 10 string comparisons each)
  and `Segment::value` decoding through the cursor; pass 1 reading only the Text column did
  not change it measurably (no target; ≈ 0.3 s per million rows with Text, once per
  checkpoint and projection).
- **L3:** `SegmentFileExpect { projection, table, columns, schema_columns, block_rows }` is the
  loader's input (`for_projection(def, table, block_rows)`, `header(written_at,
  next_sequence)`); `SegmentFileHeader` is only what a file stores (`expect()` for tests).
  `block_rows` joined the expectation for L1. **For item 6:** the after-replay S10 check reads
  `LoadedSegment::header.next_sequence` (the expectation has none).
- **L4:** `rizzdb_log::codec::data_type_tag` replaces the local `type_tag`. The block and
  `Json` length `expect`s became `Unsupported` errors: no row-size limit rules them out (a
  committed row is bounded by the 16 MiB record limit, ADR 0002, but a block holds
  `block_rows` rows, so 1 024 large `Json` values exceed a `u32` block length). The remaining
  `expect`s (block rows and NULL counts in a `u32`) are bounded by `block_rows: u32`.
- **Must-fail checks** (a script disabled one check at a time, reverted): the base check fails
  `s10_row_ids`; the row-id width, `Int64` width, `Int64` base (both the valid and the all-NULL
  case), `Text` width and coverage checks each fail `s11_canonical_encoding`; the `block_rows`
  equality fails `s6_written_at_and_block_rows`; removing the buffer split fails
  `meta_region_streams_through_the_buffer`; a wrong `Json` tag in `put_value_to` fails
  `streamed_values_equal_the_codec`; removing the `Int64` overflow check fails
  `s11_slot_values`.

**Item 3** (`14ebff1`). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **`FileKind::is_small()`** (system, table, index): `SmallFileWriter::create` and
  `open_small_file` refuse `Segment` as they refuse `Run` (the segment file has its own
  `NXSF` footer). `FileKind::ALL` has five kinds, so cleanup of retired ids, the orphan scan
  and `holds_data` see `.seg` and `.idx` files without further change.
- **Manifest API beside the spec's:** `DerivedEntry` and `DerivedState::Persisted` are `Copy`;
  `DerivedState::{persisted, replay_from}`, `RepKey::file_kind` (projection → `Segment`, index →
  `Index`), `ManifestV2::persisted_derived()` and `ManifestV2::max_replay_from()` (used by
  `StopBefore`; its value is unchanged by derived entries, P3). `files()` lists derived files
  after the table files, in key order. The kind 5 rule `replay_from ≤ checkpoint_ts` is checked
  by `validate`, so `encode` refuses such a manifest too; the file id rules come from the
  existing check over `files()`. Kind 6 and above are `Unsupported`, and so is a kind 4 or 5
  entry with an unknown `rep` or a kind 4 entry with an unknown `state` (review L2: a newer
  binary may add a representation or a derived state within the known kinds; `decode_checked`
  still names the rule).
- **Install check:** `Checkpointer::install` checks every file of `next.files()`, which now
  includes derived files: referenced unchanged **with the same kind** (review L1), or allocated
  by this checkpointer and listed. It stays "allocated by this checkpointer", not "created by
  this checkpoint attempt" (review L1, decided by agent judgment (delegated 2026-11-02)): LSM
  flushes allocate run ids between installs, and a run flushed while one checkpoint installs is
  named by the next one, so the checkpointer cannot tell attempts apart. The per-attempt rule
  for derived files is the engine's install check of item 5a (`check_derived_file`: a kind 5
  entry names a file of its kind that the current manifest references or that the attempt's
  `ComponentFiles` created). `retire_replaced` retires a derived file whose entry was rewritten
  or turned `rebuild-required`. `CheckpointStats::{segment_bytes, index_bytes}` are counted by the
  install (the `add_file` match is exhaustive); item 5b tests them against the files on disk.
- **Routing:** a record with a table-applied mutation is validated and applied once, as in 13a,
  with `prevs` from `validate` (`None` for tables that skip it); the target routes each mutation
  to its tables and loaded derived writers. Only when no table applies and some
  `derived_replay_from(table) < ts` is `apply` called with `prevs` all `None` and no
  validation. The "WAL ends before a component's replay point" check names derived components
  as `Projection(..)`/`Index(..)`. Since a kind 5 point is at most the system's, the system
  check always fires first, so the derived clause is a guard, not a separate test.
- **Lease term:** added only where 13a writes a lease (some replay bytes, not the upgrade
  path). `RecoveryReport::components` is `1 + tables + persisted derived entries`.
- **`RecoveryReport` fields** are defined here and stay empty or 0 in `rizzdb-log`
  (`MirroredDurable` has no derived components); item 6 fills them.
- **The full-state wrapper** (`Checkpointer::write_from_with`, `MirroredDurable`) still writes
  kind 4 for every representation. When it recovers a database with kind 5 entries, it replays
  from their point (its tables skip the records they hold), turns them `rebuild-required` and
  deletes their files (`a_full_state_recovery_releases_persisted_derived_entries`, with a crash
  at every operation).
- **`FixtureBuilder`:** `derived_at(key, replay_from)`, `derived_carried(key, written_at,
  replay_from)` and `derived_files(Arc<DerivedFileFn>)`. The writer gets the file id, the key and
  the model at `written_at`, so it can build a real segment or index from the rows; items 2, 4
  and 6 pass the real encoders. The default `write_placeholder_derived_file` writes a header,
  a tag and a footer of the kind's layout, which `rizzdb-log` never decodes. Derived files get
  ids after the table files. The builder refuses `written_at > replay_from`, `replay_from >
  system_at`, a representation that does not exist at `written_at`, and a table that changes
  between the two points. The log-level recovery matrix gained four derived cases (behind its
  table, at `checkpoint_ts`, ahead of its table, two at different points with a torn tail), which
  also run with a crash at every operation.
- **Tests:** manifest codec proptests now draw kinds 4 and 5 mixed (round trip, truncations, bit
  flips; `min_replay_from`, `max_replay_from` and `files()` include kind 5 only).
  `persisted_rules_are_named` crafts every kind 5 rule; `a_13b_manifest_decodes_unchanged`
  pins the kind 4 bytes. `persisted_derived_entries_hold_the_wal_and_rebuild_required_ones_do_not`
  covers exit 4a and the log-level part of 4b. `plan_checks_and_counts_persisted_entries` covers
  the creation check, `components` and the lease. `replay_routes_records_to_derived_components`
  is the routing test: delete records applied only for a derived component are not validated
  and carry `prevs` all `None`; table records are validated once.
- **Must-fail checks** (by hand, reverted): (1) disabling the derived-only apply branch fails
  `replay_routes_records_to_derived_components` (derived-only records `[]` instead of `[10,
  12]`); (2) leaving derived entries out of `min_replay_from` fails seven tests, among them the
  retention test, the routing test and the recovery matrix.

**Item 4** (`0997e19`). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **Module layout:** the format is `rizzdb-txn/src/index_file.rs` (`IndexFileHeader`,
  `IndexFileExpect`, `write_index_file`, `read_index_file`, `IndexWriter::from_file`); the
  writer side (`from_loaded` with the inversion, `apply_replay`, `settle`, `heap_bytes`) is in
  `index.rs`, next to the writer's private tables. Until items 5b and 6 call them, these items
  carry `cfg_attr(not(test), allow(dead_code))`. `from_file` returns the file's fixed fields
  with the writer, so item 6 can make the after-replay `next_sequence` check (X8).
- **Rule names and order:** every failure is `CheckpointCorrupted` with a reason starting with
  its rule (`"X7: bitmap of value 0: chunk keys not strictly ascending"`); the 13a envelope
  errors of `open_small_file` are prefixed `X1:`. Checks run in the order the body is read: X1
  (envelope), the fixed fields (X2 footer count, X3, X4, then X6 before any value is decoded),
  each value and bitmap as it streams (X5, X7, X8), then X2 (body consumed exactly) and the
  body CRC (`X1: body CRC`) at the end, and X9 and X10 in the inversion, after the CRC. A body
  bit flip may therefore be reported by a rule met before the CRC; every truncation and bit
  flip is still rejected (test). `column` is written as `u32` (spec) and must fit `ColumnId`
  (`u16`), else X3.
- **Inversion:** a row of D without any bit also gets `UNKNOWN` (the spec's "the latest value
  of a row in D is unresolved"), so the settle reads it (it is deleted at the file's point).
  `ValueCodes::new` caps its limit at `u32::MAX − 1`, so no code is `NONE` or `UNKNOWN`
  (`max_index_codes`' default was already that).
- **Replay-exact apply** on a row of D only adds its new bit and code and resolves `latest`
  (put or delete); `rows`, `root.rows` and `lower` are left to the settle. It calls the
  `inject_rep_panic` hook after the first mutation, like the commit-path apply, so item 6 can
  test the replay-panic fallback.
- **`settle` is the whole end-of-replay step of a loaded index** (also with an empty D): it
  resolves the unresolved rows (point reads in ascending order while they are at most
  `max(work_batch, rows / 64)`, `rows` being the root's value from the file; else one ordered
  `scan_chunk` pass merged with them, which stops once every unresolved row is passed), keeps
  only each D row's latest bit (and sets it, idempotently, so a settled row is exact whatever
  the file held), clears D and the writer maps, and sets `lower = visible_ts` and `rows`. A
  `SettlePath` argument forces either path for tests. At the code limit (the authority returns a
  value never interned) it returns an error since the review (L3), which item 6 treats like a
  settle read error.
- **Writer row rules:** `IndexWriter::check_rules` (test only) asserts for every row: the bits
  of a row of D = its dirty codes (which include its known latest value), the bits of a clean
  row = its latest value. `check_writer` in the index tests calls it (equality, was ⊆). The
  debug assertion (`debug_check_row`, after every apply, replay apply and prune-install row) is
  bounded per call: it checks the codes' bits when the row has at most 256 codes, and the
  equality (one walk over the value map) when the index also holds at most 256 values. The
  hot row of `hot_row_index_prune_is_bounded` has 50 000 codes, which made an unbounded check
  quadratic. Overhead on `index_differential` (debug): 47.5 s with the check, 46.7 s without.
- **`IndexWriter::heap_bytes`** is an estimate in O(values + chunks): latest-value pages,
  interned values (slots, strings, about 64 B per hash entry), bitmaps (Roaring
  `serialized_size` plus about 48 B per chunk and the value slot), D and the writer maps (about
  64 B per entry, 4 per code). Item 5b checks the engine total against the counting allocator.
- **Fixtures:** `rizzdb_txn::testing::write_derived_file` is a `FixtureBuilder` derived-file
  writer with the real index encoder (the exact index at `written_at`: D empty, `lower =
  written_at`, `next_sequence` and `schema_columns` from the model); projection entries get
  the `rizzdb-log` placeholder (item 2's `write_fixture_derived_file` covers them; item 6 can
  compose the two). `fixture_index_files_load_as_the_model` loads one.
- **Not checked at load (known):** X8 bounds sequences by the file's own `next_sequence`; the
  comparison with the recovered table after replay is item 6's. (Before the review, a crafted
  file naming a huge sequence made the loader allocate latest-value pages up to it; the pages
  are sparse since, review L2.)
- `crc32c` became a dependency of `rizzdb-txn` (the streaming body CRC; already a workspace
  dependency of `rizzdb-log` and `rizzdb-lsm`). `rizzdb_log::codec::data_type_tag` is public and
  gained `data_type_from_tag`.
- **Tests** (`crates/rizzdb-txn/src/index_file_tests.rs`): `index_files_round_trip` (proptest,
  64 cases: random histories with pinned snapshots and prune passes at the horizon over three
  indexes — `Int64`, `Text` with empty and 64 KiB values, `Bool` — each written from its
  writer's root and loaded back equal by value: bitmaps, D, dirty codes, latest outside D,
  `lower`, `rows`; D unresolved); `a_large_index_file_round_trips_across_read_slices` (10 000
  values, 20 000 rows, a 1.9 MB body, plus `heap_bytes` bounds); `x1_…` to `x10_…` (each rule
  crafted with valid CRCs); `every_truncation_and_bit_flip_is_rejected`;
  `replay_exact_then_settle_equals_a_fresh_build` (proptest, 64 cases: written at `C`, more
  history, the WAL after `C` replayed into the loaded writer, settled by `Auto`, `Points` and
  `Scan`, each equal to a fresh build from the authority at `visible_ts`, and the two forced
  paths equal: the settle-path equivalence); `fixture_index_files_load_as_the_model`.
- **Must-fail checks** (by hand, reverted): (1) a settle that keeps every dirty code's bit
  fails `replay_exact_then_settle_equals_a_fresh_build` (minimal input: one commit before and
  one after the file); (2) a replay-exact apply that keeps a clean row's old bit fails it
  through the debug assertion (`row 14: bits`); (3) an inversion that treats rows of D as
  clean fails the round trips, the crafted base file and the replay test (eight tests); (4) a
  prune install that removes a bit but keeps its code fails
  `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code` through `check_writer`
  with the debug assertion off (`row 0 of D: bits = dirty codes`; the old ⊆ check accepted
  it) and through the debug assertion with it on (`row 0: code 1 has no bit`).
- **Review fixes** (code review of item 4, each decided by agent judgment, delegated
  2026-11-02; rows in the Review log):
  - **X7, one container of key 0 (M1):** `index_file::one_container_of_key_zero` checks the
    portable Roaring header of every chunk after `deserialize_from` (cookie 12346: `size = 1`
    and the first key 0; cookie 12347: `cookie >> 16 = 0` and the key after the one run-flag
    byte 0); the `max() < 2^16` check runs before it, so a single container of key ≥ 1 reports
    its maximum. `PBitmap::push_chunk` documents that its `max()` check relies on it.
  - **`LoadedIndexWriter` (L1):** `from_file`/`from_loaded` return a `LoadedIndexWriter` with
    only `apply_replay`, `settle(self, ..) -> (IndexWriter, Settled)`, `root` and
    `heap_bytes`; it does not implement `SyncWriter`, and `IndexWriter` has no replay-exact
    apply or settle (private `replay_exact`/`settle_loaded`). Type-level, so no runtime
    assertion; item 6 holds `LoadedIndexWriter`s in `EngineReplay` and attaches what the
    settle returns.
  - **Sparse latest-value pages (L2):** `LatestValues` keeps its 4 096-row pages in a
    `BTreeMap` by page number instead of a dense `Vec`, so memory is bounded by the rows
    present (≤ one 16 KiB page per row, which the writer of a file also held), not by the
    highest sequence. Decided over an upper bound before load because none is known then:
    under rule A the table component's `next_sequence` may be below the file's, and the
    recovered table's is known only after replay. The cost is an O(log pages) lookup per
    apply instead of an index (≈ 3 node levels at 1 M rows); live writers no longer allocate pages
    below their lowest row.
  - **Settle at the code limit (L3):** `ValueCodes::try_intern` (`intern` panics through it);
    the settle returns `Unsupported` ("engine limit: index … interns at most … distinct
    values (end-of-replay settle)"), which item 6 treats like a settle read error (rebuild;
    the rebuild then hits the limit and disconnects as today). `apply_replay` still panics at
    the limit; replay runs under `catch_unwind` (reason "replay panic"), so item 6 needs that
    as specified.
  - **Global bit count (L4):** the writer counts `bits` (every bit change goes through
    `set_bit`/`clear_bit`) and `expected_bits` (per row of D its dirty codes, per other row 1
    if it has a latest value; updated per touched row by `touched`, recomputed at load and
    settle); `debug_check_row` asserts them equal for any index size, so an extra bit is
    caught even where the per-row walk is skipped (> 256 values).
  - **Tests (L5):** NULL values are not reachable from engine histories (indexed columns are
    NOT NULL, ADR 0008, `schema.rs:218`), so `null_values_round_trip_and_replay` covers them
    on a crafted root (round trip, replayed NULL puts on a clean row and a row of D, settle);
    the replay proptest asserts `scanned == (resolved > max(work_batch, rows / 64))` for
    `Auto`, `resolved` = the D rows replay left unresolved, and `scanned == (scan_chunks > 0)`
    (`Settled::scan_chunks` added); `replay_cases_are_not_vacuous` runs 24 fixed seeds of the
    same case and requires D rows resolved by the authority (525), by replayed puts (417) and
    deletes (102), and ordered scans of several chunks (69);
    `x7_a_chunk_is_one_roaring_container_of_key_zero` (keys `[1, 0]`, `[0, 0]`,
    `[0xFFFF, 0]`, run-format `[1]` and `[1, 0, 0]`, in value bitmaps and D, each accepted by
    `deserialize_from`; a run container of key 0 loads); `a_row_far_above_the_others_costs_one_page`;
    `a_settle_past_the_code_limit_is_an_error` (both paths); `a_settled_writer_applies_commits_like_a_built_one`;
    `the_global_bit_count_catches_an_extra_bit_in_a_large_index` (`index.rs`, debug only).
  - **Must-fail checks** (by hand, reverted): (1) without the one-container check,
    `x7_a_chunk_…` fails (`[1, 0]`: "the file loaded"); (2) dense pages (every page below the
    row allocated) with the far row at `2^24` fail `a_row_far_…` (67 281 640 heap bytes; at
    `2^40` it would allocate 4 TiB, so the check uses `2^24`); (3) a settle through `intern`
    panics in `a_settle_past_the_code_limit_is_an_error`; (4) without the global assertion,
    `the_global_bit_count_…` does not panic; (5) an `Auto` threshold of `2 × limit` fails the
    replay proptest (`path Auto`) and `replay_cases_are_not_vacuous` (the old assertion
    `Auto => settled.scanned` was a tautology); (6) a history without deletes fails
    `replay_cases_are_not_vacuous` (`d_delete: 0`); (7) calling `apply_private` on a
    `LoadedIndexWriter` does not compile (E0599).

**Item 5a** (`04428c2`, `b515649`). Each point below is decided by agent judgment (delegated
2026-11-02) unless the spec fixed it.

- **Module `persist.rs`:** `RepPersist` (four std atomics, Relaxed: its writer, the install
  under the manifest mutex, and its reader, the capture, are ordered by the checkpoint-run
  mutex), `RepRoot`, `RepCapture`, `CapturedRep` (key, decision, the epoch and `RepPersist`
  values the capture read, the handle) and `decide`, the decision table's rows after "not
  attached" as a pure function (unit test `the_decision_table_in_order`). `RepPersist` lives in
  `RepControl` as `persist: Arc<RepPersist>`, so it outlives rebuilds (the epoch tells
  incarnations apart) and the capture of an attached writer reaches it through
  `SyncWriter::control()`; for a representation not attached the handle is taken from the
  projection and index maps **after** the commit section (leaf locks, no new edge under the
  section).
- **`persist_root`** builds the root from the writer's state (`ProjectionWriter`: the live
  generation's `DeltaRoot`, `lower`, `from_compaction`; `IndexWriter`: `root.clone()`), O(1),
  instead of keeping the published `Arc`: between commits the writer's state is exactly what
  its last `publish` (or attach, swap, merge or prune install) published, and the capture runs
  in the commit section. A writer returning `None` (test writers) is treated as not attached.
- **Last-mutation timestamps:** `Store::last_mutation: BTreeMap<TableId, AtomicU64>` beside
  `tables`, inserted (0) by `add_table`, stored by `Store::apply_commit` for every table of the
  commit (after the authority applies, same commit section), read by the capture under the
  store read lock it already holds. Recovery tracks, per table, the last commit **passed to
  `EngineReplay::apply`** (every mutation of it, also ones only a derived component will apply
  once item 6 routes them) and sets the values after `from_parts`.
- **Capture:** `capture_checkpoint(flushing)` reads `wal_appended` once (also the checkpoint
  task's mark) and records `tables + representations` as the capture's steps
  (`Engine::checkpoint_capture_steps`, doc-hidden, for the work-bound test).
  `checkpoint_flushing` passes `flushing = true` (`checkpoint_run_with`); plain checkpoints and
  the stalled helper's pass `false`.
- **Install:** the derived map is built from the decisions only (every representation of the
  header has one); `Raise` and `Keep` require the current entry to be the persisted entry the
  capture read (`replay_from` equal; `CheckpointCorrupted` of the manifest otherwise, an engine
  bug since only serialized checkpoints write derived entries). `check_derived_file` is the
  per-attempt install check (release builds too): a kind 5 entry names a file of its kind the
  current manifest references, or one the attempt's `ComponentFiles` created (review of item 3,
  L1). `RepPersist` is updated after `install` under the manifest mutex: `Write` → `{C, F,
  wal_now, capture epoch}`, `Raise` → `{C, F kept, wal_now, capture epoch}`, `Keep` →
  unchanged, `RebuildRequired` → cleared. On an error nothing is updated and the attempt's
  files (the representation files included: they are allocated through `ComponentFiles`) are
  retired.
- **Stub writes:** `persist::write_rep_file` writes `rizzdb-log`'s fixture placeholder of the
  key's kind (`write_placeholder_derived_file`: envelope header, `written_at` and id, a footer
  of the kind's layout), synced, before the checkpoint's `sync_dir`. Nothing decodes it before
  item 6; item 5b replaces the body with the segment and index file writers (the captured
  `RepRoot` is held until the write ends already). Until then a database's kind 5 entries name
  placeholders: a reopen does not load them (item 6), every representation starts with
  `RepPersist` empty and its first attached capture writes; a re-persist turns them all
  `rebuild-required` (recovery step 5 with nothing loaded).
- **Recovery's re-persist** carries one `CapturedRep` per representation, all
  `RebuildRequired` without a handle (no engine yet); item 6 adds `Write`/`Raise` for loaded
  writers.
- **Crash-loop CI seed:** the representation files change the operation indexes of the LSM
  crash loop, so seed 278 no longer reached the `A + 1` recovery path (`with_in_flight` 0);
  seeds 278–314 recover only at `A`, and 315, the first of a debug-build search from 278,
  reaches it (7 at `A`, 1 at `A + 1`, 2 checkpoints, 794 LSM components checked; the path
  keeps its deterministic test in `checkpoint.rs`).
- **Tests** (`tests/persisted_decisions.rs`, reference tables, 1 KiB WAL segments):
  `not_attached_then_written_then_raised` (rows 1, 2, 4; a reopen after a raise, then the
  first attached capture writes since nothing was loaded), `a_rebuilt_representation_is_written_not_raised`
  (row 3, no commit at all), `keep_below_the_threshold_write_when_flushing_or_past_it` (rows
  5–7: keep holds the WAL; `checkpoint_flushing` writes the changed projection and raises an
  unchanged index; a sweep of one-row commits keeps below `cwb / 2` and writes past it),
  `the_no_op_rule_writes_a_newly_attached_representation`,
  `a_raise_across_a_disconnect_and_rebuild_is_a_write` (review finding 14-1, the 5a part: the
  reopen and content check of the spec's test are item 6's),
  `a_rebuild_between_capture_and_install_makes_the_next_checkpoint_write` (checkpoint hook),
  `a_disconnected_representation_releases_the_wal` (exit 4b: injected panic, no executor,
  segments 4+ → ≤ 2, file deleted), `the_wal_an_attached_representation_holds_stays_bounded`
  (exit 4c: the task's rule plus one extra checkpoint `0.45 × cwb` after each write, the worst
  case; at `cwb` = 8 KiB, 5 writes and 6 keeps, at most 12 794 bytes on disk against 1.5 × cwb
  + one segment = 13 312; the `F + cwb` term needs real files, item 5b). `work_bound.rs`
  asserts 4 capture steps (2 tables, 2 representations) and both representations persisted
  (exit 8, CI part; `Commit` holds report no work, as
  `checkpoint_rows_are_read_outside_the_commit_section` asserts). With `RIZZDB_LSM_TINY=1` an
  earlier stalled-helper or task checkpoint may write them first and this one keep them, so the
  test does not require `replay_from = C` (`b515649`).
- **Must-fail checks** (by hand, reverted): (1) without the epoch check,
  `a_rebuilt_representation_is_written_not_raised`,
  `a_rebuild_between_capture_and_install_makes_the_next_checkpoint_write` and
  `a_raise_across_a_disconnect_and_rebuild_is_a_write` fail (the last one keeps the entry: sound
  but not the required write); (2) the spec's hand check, the epoch check removed and
  `last_mut` replaced by a writer-side change mark (no change seen since the rebuilt writer
  attached), makes `a_raise_across_a_disconnect_and_rebuild_is_a_write` raise the stale file
  (`FileId(5)` kept); (3) the no-op rule without its derived clause fails
  `the_no_op_rule_writes_a_newly_attached_representation`; (4) ignoring `flushing` fails
  `keep_below_the_threshold_write_when_flushing_or_past_it`. "Capture outside the commit
  section" is item 5b's content-equality hand check.
- **Review fixes** (`7c9d8b6`, `5e9dc02`, `Work-Item: phase-14/review`; Review log rows of
  item 5a). Each
  is decided by agent judgment (delegated 2026-11-02) where the finding left a choice.
  - **4c bound (M2):** `the_wal_an_attached_representation_holds_stays_bounded` now runs the
    task's rule plus extra checkpoints at random points (2 % of the commits that keep
    `since < threshold`, seeded by `RIZZDB_SEED`, 3 seeds) and at the **worst point**, the last
    commit after a write that still keeps `since < max(cwb / 2, F)` (the next one, of the same
    size, would cross it). It asserts after **every commit** the spec's bound with its terms
    spelled out: `held ≤ max(cwb / 2, F) + cwb + one segment + one commit's frames`, `F` the
    current file's length. Derivation: after a write at WAL position `W`, a keep happens only
    at `since < threshold`; it restarts the task's count, so the next task checkpoint comes
    after at most `cwb` plus one commit (the task sees the volume after the commit that crossed
    it) and writes (`since ≥ threshold` then, also when `F > cwb`: a second keep moves the
    point by another `cwb` but the write follows once `since ≥ F`); the segment holding `W`
    is kept whole (its bytes before `W` are less than one segment: otherwise the next frame
    would have started a new segment and the old one would be deleted); a single writer
    appends nothing during a checkpoint. Two shapes: 10 rows (`F` ≈ 220 B, `cwb` = 8 KiB:
    held up to 13 184 of 13 418 bytes, 98 %) and 400 rows (`F` ≈ 1 609 B > `cwb / 2` with
    `cwb` = 2 KiB: up to 4 508 of 4 787, 94 %, the `F + cwb` term). The old limit
    (`1.5 × cwb + 2 segments + 512`) had a segment of slack and no `F` term; its "worst case"
    at `0.45 × cwb` was not the worst. Must-fail (by hand, reverted): the bound without the
    `F` term (`1.5 × cwb + segment + commit`) fails the 400-row shape (4 274 > 4 202); without
    the segment term it fails the 10-row shape (12 443 > 12 394).
  - **Capture allocations (L1):** `rizzdb-bench/tests/capture_bound.rs` (in `rizzdb-bench`,
    whose `stats_alloc` counting allocator it reuses: no new dependency, no `unsafe`) sets the
    doc-hidden `EngineInner::set_capture_probe` (called with `true` right after the capture
    entered the commit section and `false` right before it leaves; single thread, no executor)
    and counts the allocations in between: 20 allocations, 3 164 bytes for two tables with
    a projection and an index both written, at 20 rows and at a 20 000-row segment (after a
    compaction) with a 20 000-entry delta and an index with a large D under a held snapshot;
    18 allocations, 2 812 bytes when both are kept. `checkpoint_capture_steps` stays (the
    count of decisions); the O(1) cost per step is now measured, not only inspected. The
    probe's cell (a leaf mutex) is read before the capture enters the commit section
    (`5e9dc02`), so the capture takes no new lock under it.
    Must-fail: a projection `persist_root` that clones its segment allocates 163 / 107 742 at
    20 000 rows (fails the equality); the 5a order (root taken before the decision) makes a
    keep allocate as much as a write (fails `a keep takes no roots`).
  - **Decide first (L2):** `SyncWriter::persists()` (false by default, true for the projection
    and index writers) replaces `persist_root().is_some()` as the attached test; the root is
    taken only for `Write`.
  - **Mismatch fallback (L4):** a `derived_entry` error (a `Raise`/`Keep` whose current entry
    is not the one `RepPersist` described, or a `Write` without its file: engine bugs) is a
    `debug_assert!`; release builds install kind 4 for that representation and clear its
    `RepPersist`, so the checkpoint succeeds, the WAL the entry held is released and the next
    attached capture writes. A `Write` cannot be installed instead: the capture took no root
    for a `Raise` or `Keep` (L2), and a root taken later would not be the state at `C`. Unit
    tests `raise_and_keep_need_the_entry_the_capture_read`,
    `a_kind_5_entry_names_a_file_of_its_kind_from_the_manifest_or_this_attempt` (a stale
    same-kind file of a failed attempt, the other kind's file, another length) and
    `a_persist_mismatch_falls_back_to_rebuild_required_then_writes` (`should_panic` in debug
    builds, the fallback and the next write in release; must-fail: the 5a error path fails
    it in release).
  - **No checkpoint task without LSM tables (L6):** not changed: a database without LSM
    tables (reference storage) never had automatic checkpoints, so its tables hold the WAL
    until a manual checkpoint as well; spawning the task for representations alone would
    still leave the tables holding it. Stated under "Retention bound".
  - **Per-kind disk reporting (item 3 review, Low):** `experiments::file_kind` names `.seg` and
    `.idx`; `LatencyReport::representation_file_bytes` gives the segment and index file bytes
    of the window and with the debt step (from `CheckpointStats`), for criterion 7's separate
    report.

**Item 5b** (`57b6a46`, `19a12ed`: the content-equality helper under loom). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **Writes:** `persist::write_rep_file(vfs, id, key, &header, block_rows, &root)` replaces the
  5a placeholder: a projection's file is `write_segment_file(vfs, id,
  &SegmentFileExpect::for_projection(def, &table.def, block_rows).header(C, next_sequence),
  &root.delta)` (item 2 review, M2), an index's `write_index_file` from its `IndexRoot`, the
  definitions and `next_sequence` from the capture's header (catalog at `C`).
  `CheckpointCapture` carries `EngineConfig::block_rows` (S6). The writes run in step 4 after
  the table files, each after a short `allocate`, with no engine lock; every error retires
  the attempt's files through the 5a path (`ComponentFiles::created`). The checkpoint test
  hook (`before_read`) now also runs before each representation write, so tests commit,
  collect garbage and run maintenance (swaps, prunes) between the capture and each write.
- **A projection file does not depend on when the root is taken after `C`**, only an index
  file does: `merge_cursor(C)` filters delta entries newer than `C`, and the checkpoint pin
  keeps compactions at `t0 ≤ C`, while an index root has no timestamps outside D. The hand
  check therefore needed both directions (below).
- **`Engine::representation_bytes`** (`RepresentationBytes { segments, deltas, indexes }`,
  `total()`): per attached projection `Segment::heap_bytes` and `DeltaRoot::heap_bytes` of the
  published root; per index `IndexRoot::heap_bytes` of the published root plus
  `IndexShared::tables_bytes`, an O(1) estimate of the writer's tables (latest-value pages,
  interned values, D maps at 64 / 100 bytes per entry) that the writer stores at every
  publication (`live_root`). Not counted: representations that are not attached (their
  builds), a swap's follower and old generations held by readers. The first index estimate
  (serialized container sizes + 48 bytes per chunk) reported 0.65 of the allocator's figure:
  a chunk costs its `Arc<RoaringBitmap>`, a container vector of at least four 32-byte slots
  and array stores by capacity, and every bitmap has its own `PMap` node. `PBitmap::heap_bytes`
  now counts those (from `RoaringBitmap::statistics`, whose byte figures are corrected for
  roaring 0.10's units) and `PMap::node_bytes` walks the nodes (capacities, entries inline).
  `IndexWriter::heap_bytes` (item 4) is now `IndexRoot::heap_bytes + tables_bytes`, so its
  D-map term is the O(1) estimate (one code per row of D) instead of a walk.
- **Self-test** `rizzdb-memory rep-bytes [--rows N]` (`rizzdb-bench` test
  `representation_bytes_match_the_allocator`, 100 000 rows, ≈ 12 s in debug): idle engine, no
  executor, warm caches; the reported growth of each build against the live-heap growth:

  | Build | 100 000 rows: reported / allocator | 1 M rows |
  | --- | --- | --- |
  | projection `(id, category, value)` | 985 / 969 KiB (1.017) | 9 527 / 9 536 KiB (0.999) |
  | index on `category` | 1 327 / 1 309 KiB (1.014) | 9 369 / 9 378 KiB (0.999) |

  Must-fail: the item 4 bitmap estimate gives 850 / 1 309 KiB (0.649) and fails ±25 %.
- **Content equality** (`rizzdb_txn::testing::check_derived_files(vfs, block_rows, rows_at)`,
  doc-hidden): for every kind 5 entry of the newest manifest, a segment file is loaded with
  S1–S12 and its rows in `RowId` order must equal the projection of the table's rows at the
  file's `written_at` (`rows_at`, e.g. `ShadowValidator::state_at`); an index file is read
  with X1–X8 and must have, at `written_at`, a bit of every live row's value, exactly the
  live value's bit for every row outside D, every row of D below the file's `next_sequence`
  (inserted, so mutated, at or below `written_at`), and `rows` equal to the live rows; then
  `LoadedIndexWriter::from_loaded` must accept it (X9, X10). Used in
  `checkpoint_files_equal_the_validated_state` (16 seeds: random histories with DDL, GC under
  pins, crashes and reopens; the representations attach through `maintain()`; plain and
  flushing checkpoints; a validator with history; the run must check more than 10 segment and
  10 index files and at least one raised or kept entry: one run checked 587 segment and 628
  index files, 303 with `written_at < replay_from`), `commits_between_checkpoint_chunks`
  (projection and index attached; the hook commits, collects garbage and runs maintenance
  before every chunk read and before each file write: both files hold the state at the
  checkpoint's `C`, which also shows that no file write holds the commit section, since the
  hook's commits would deadlock) and the `CheckpointStats` test below (after every checkpoint,
  with two threads committing). The crash loop and recovery checks are items 6 and 8.
- **Hand check "capture outside the commit section"** (exit criterion 2, deferred from 5a; by
  hand, reverted): (1) the capture takes the roots after leaving its commit section, after
  the checkpoint hook committed once (a commit that raced in), in a second commit section:
  `commits_between_checkpoint_chunks` fails on the index file (`X8: bitmap of value 0: chunk 0
  holds a row at or above next_sequence 20`: the inserted row is in the root but not in the
  header); the projection file still equals the state at `C` (above). (2) The projection's
  root taken before the capture's section, with one commit in between (a temporary test with
  a validator with history): `rows at written_at 4 differ: 10 in the file, 11 in the state`.
- **`CheckpointStats` per kind** (`tests/persisted_writes.rs`,
  `checkpoint_stats_equal_the_files_on_disk_while_two_threads_commit`): `t (k, v, s Text)` with
  the projection of every column (two writer passes) and an index on `v`, reference tables,
  two threads committing upserts and deletes throughout 24 checkpoints (every third
  flushing); after each, the bytes counted per kind since the previous one equal the on-disk
  lengths of the files the new manifest names for the first time (each also equal to its
  `FileRef::len`), and every derived file passes content equality (more than 30 checked).
  One run: `seg` 6 499, `idx` 30 111, `sys` 5 040, `tbl` 182 242 bytes. Must-fail: segment
  bytes counted as run bytes fails at checkpoint 0 (`run: 557` against `seg: 557`). A failed
  assertion stops the committers (a drop guard), so the test cannot hang.
  `representation_bytes_report_the_attached_representations` checks the parts' presence and
  the delta's growth.
- **Fixtures:** `rizzdb_txn::testing::write_derived_file` now writes real segment files for
  projections too (through `rizzdb_column::file::write_fixture_derived_file`, with
  `rizzdb_column::BLOCK_ROWS`), so item 6's recovery matrix gets real files of both kinds.
- **Measured** (release, `SimVfs`, the L1 setup of 1 M rows with its projection `(id,
  category, value)` and index on `category`, `checkpoint_flushing` after 50 changed rows; a
  temporary harness timing the hook before each write; min–max of 4 rounds, two invocations,
  the second on a quiet machine):

  | Representation | File | Write (quiet) | Write (machine load ≈ 11) |
  | --- | --- | --- | --- |
  | projection (1 M rows, 2 passes, 1 000-value dictionary) | 6 750 376 B (6.75 B/row) | 314–365 ms | 485–635 ms |
  | index (1 000 values) | 2 188 961 B | ≈ 4 ms (with `sync_dir` and the install) | 4–20 ms |

  The file sizes match criterion 7's estimates (`F_p` ≈ 7 MB, `F_i` ≈ 2 MB); the projection
  write matches item 2's 311–342 ms for a segment of this shape (the delta of 50 entries adds
  nothing measurable). Both run outside every engine lock.

**Item 5b review fixes** (`4f02b38`, `Work-Item: phase-14/review`; Review log rows of item 5b).
Each is decided by agent judgment (delegated 2026-11-02) where the finding left a choice.

- **M1, help checkpoints:** verified: `help` (`storage.rs`) → `try_checkpoint` →
  `checkpoint_holding_run` captured like a plain checkpoint, so a stalled committer wrote
  representation files inside `commit()`. `CheckpointKind::{Plain, Flushing, Help}` replaces the
  `flushing` flag; `persist::decide_capture` downgrades a help checkpoint's `Write` (Keep for a
  persisted entry of the current epoch, else `RebuildRequired`; "Checkpoint decisions"). **The
  checkpoint task's install is not split** from its representation writes: 13a step 5 and this
  spec install one manifest per capture (the system file, every table entry and every derived
  entry at one `C`), and an install of the table part before the writes would be a second
  manifest at the same `C` with its own crash points and no-op rule — a protocol change, not a
  fix. So with an executor, runs flushed meanwhile are named after the representation writes;
  item 7's latency run measures that path (with the large L1 projection), and the help path
  without an executor is covered by the downgrade. ADR 0014 gets an amendment note. Tests:
  `persist::tests::a_help_checkpoint_never_writes`;
  `lsm_storage::a_help_checkpoint_writes_no_representation_file` (no executor, tiny memtables:
  (a) the representations on the stalled entry-less table, never persisted: help checkpoints
  install kind 4 and no `.seg`/`.idx` exists; (b) persisted representations on a table changed
  past a 1 KiB `checkpoint_wal_bytes` while another, entry-less table stalls: help checkpoints
  keep both entries and write no segment or index bytes; then `checkpoint_flushing` writes
  both). Must-fail: a capture that ignores the kind fails (b).
- **L1:** `write_and_install` keeps the attempt's `ComponentFiles` in a drop guard (`Attempt`)
  that retires every file it created unless `install_capture` set `installed` right after
  `Checkpointer::install` (an error or a panic unwinding through a write). Test
  `a_panicking_checkpoint_retires_the_files_it_created` (the checkpoint hook panics before the
  index write; the attempt's system, table and segment files are orphans, and the next
  checkpoint's cleanup deletes them); must-fail: the guard set as installed keeps the orphans.
- **L2:** `CheckpointStats::derived_mismatches` (`Checkpointer::note_derived_mismatch`) counts the
  5a L4 release fallback (before its `debug_assert!`); asserted 0 in
  `checkpoint_files_equal_the_validated_state`, `commits_between_checkpoint_chunks`, the
  `CheckpointStats` test, the help test and after every crash-loop round (before the crash and
  after the recovery's re-persist); `a_persist_mismatch_falls_back_to_rebuild_required_then_writes`
  asserts it is 1 in release builds.
- **L3:** verified: a value's string was counted by `IndexRoot::heap_bytes` (`value_heap`) and
  again by the writer's `ValueCodes::string_bytes` (one `Arc<str>`). `IndexRoot::heap_bytes` no
  longer counts strings; a string shared with rows held in memory (the reference authority) is
  still counted, documented as an upper bound. `rizzdb-memory rep-bytes` adds `tags (id, name)`
  with an index on `name` (every name distinct): at 100 000 rows 50 515 / 47 265 KiB (1.069; it
  was 52 468 KiB, 1.110 before the fix); `items` index 1.011 (was 1.015), projection 1.018. The
  ±25 % self-test could not fail on the double count (no must-fail).
- **L4:** `ShadowValidator::mutated_in(table, row, after, upto)` and
  `testing::check_derived_files_with(.., mutated_in)`: every row of an index file's D must have
  a committed version in `(lower, written_at]` (`None` from a validator without the history
  skips it); used by `checkpoint_files_equal_the_validated_state` (with the validators of
  earlier opens) and the `CheckpointStats` test; the unused `seen` map is gone. Must-fail
  (sanity of the check, not the race): an empty interval `(written_at, written_at]` fails the
  checkpoint test. The race the finding names (a root taken after `C` with an update of a
  clean row under a held snapshot: the row is in D with the new bit) was not re-run by hand
  (it needs the capture surgery of item 5b's hand check): such a row's only version above
  `lower` is the update after `C`, so it has none in `(lower, written_at]` and is rejected. If
  the row also changed in `(lower, C]`, the extra bit stays undetected, and is harmless: a row
  of D may hold a superset of bits (ADR 0008, Phase 7c amendment), so the file is still a
  valid state at `C` (P1).
- **L5:** stated under "Checkpoint decisions", Write: the maintenance pin is held for the whole
  write.
- **L6:** `SegmentWriteStats::max_buffered` (the writer's 1 MiB buffer capacity, or a larger
  piece appended at once) and `write_index_file_buffered` (the index writer's buffer capacity)
  go to `ComponentFiles::note_buffered`, so `CheckpointStats::max_buffered` includes them;
  asserted ≥ 1 MiB after a checkpoint that writes a segment (must-fail: not noting it).

**Item 6** (`70f9d39`). Each point below is decided by agent judgment (delegated 2026-11-02)
unless the spec fixed it.

- **Module `loaded.rs`** holds the derived steps of recovery: `load` (step 2), `apply` (step
  3), `end_replay` (step 4) and the report. Recovery creates the shared states of the
  catalog's representations (`RepStates`: `ProjectionShared`, `IndexShared`, and the engine's
  `SyncStats` and `IndexStats`) **before** loading, because the loaded writers hold them;
  `EngineInner::from_parts` takes them with the writers to attach and the tables'
  last-mutation timestamps (`Recovered { states, attach, last_mutation }`) and creates states
  only for representations created in the replayed tail (`Engine::create` passes an empty
  `Recovered`).
- **Load fallbacks:** every load error makes the representation rebuild with reason
  `"file check: <error>"`: `CheckpointCorrupted` (S1–S12, X1–X10, a missing file is S1/X1),
  and also I/O and `Unsupported` errors (item 4's `from_file` documents I/O as a rebuild; a
  recovery that cannot read its files fails later anyway, at its writes). The reasons are
  `"rebuild-required"` (kind 4), `"rebuild-required (load_representations off)"`, `"created
  in the tail"`, `"file check: …"` (load, or the after-replay `next_sequence` check naming S10
  or X8), `"replay panic (record at <ts>)"` and `"settle read error: <error>"` (a read error
  or the code limit's `Unsupported`, item 4 review L3); since the code review of item 6 also
  `"file read error: …"` (L2), `"replay error (record at <ts>): …"` (L3) and `"rebuild-required
  (re-persist fallback)"` (L1). `derived_rebuilt` is sorted by key;
  tests match the reason by prefix.
- **Replay** routes commit records without cloning them into a `Record`: the projection
  writer's commit-path apply became `ProjectionWriter::apply_commit(&CommitRecord)` (the
  `SyncWriter::apply_private` calls it), the loaded index has `apply_replay_commit`. A loaded
  writer gets a record iff it mutates its table and `ts > ` its own `replay_from` (per-writer
  filter); `derived_replay_from` is the minimum over the loaded writers of the table, so a
  representation dropped by P3 holds nothing. `apply_commit` debug-asserts `ts > ` the
  generation's segment `T0` (true on every path: handover catch-up from `Tb + 1`, swaps at
  `T' ≤ visible_ts`, replay above `replay_from`), so in debug builds a filter bug panics in
  replay and shows as a "replay panic". The `inject_rep_panic` hook fires for a loaded writer
  at a replayed timestamp (`synchronous::with_injection`).
- **End of replay** (after the authorities' `end_replay` and prune): per loaded writer the
  file's `next_sequence` (`LoadedSegment::header`, the index file header) against the
  recovered table's from `Replayed::meta`; an index settles (`SettlePath::Auto`,
  `work_batch`); a projection merges runs (`merge_runs_private`: `merge_runs` and
  `install_merged_run` on its private delta until none is due, nothing published).
- **Re-persist** (when 13a requires one): `Write` from `persist_root()` of the settled or
  merged writer, `Raise` with `persisted.replay_from` = the loaded entry's (so the install's
  `derived_entry` check matches the chosen manifest), `RebuildRequired` for the rest.
  `derived_bytes_written` sums the written entries' file lengths in the installed manifest.
- **Attach at engine start** (step 7): each loaded writer's `RepPersist` is set from its entry
  in the manifest current after the re-persist (or the chosen one): `{replay_from,
  file_bytes = file.len, replay_wal = 0, epoch = control.epoch()}`, then
  `SyncWriter::attach` (root → `Attached` → `applied = visible_ts`) and `SyncReps::insert`,
  all before the `Engine` exists. Representations not attached keep `RepPersist` empty
  (rebuilt through the handover; their first attached capture writes).
- **Last-mutation timestamps (code review of item 5a, M1):** set in `from_parts` while the
  store is built, and the LSM tables' `start_storage` moved after it, so no storage task,
  checkpoint or `RepPersist` exists before they are right; `Store::set_last_mutation` is a
  `fetch_max`. Verified: the race was latent, not reachable — whenever replay applied
  anything, the re-persist puts every loaded entry at `visible_ts`, and a capture that read
  `last_mut = 0 ≤ visible_ts` would raise correctly; without replay every value is 0 anyway.
  The order is fixed regardless (the reasoning depended on the re-persist rule).
- **`load_nanos`** covers step 2 for every derived entry; `settle_nanos` the settles only;
  `derived_bytes_read` the lengths of the files that loaded.
- **Tests** (`tests/persisted_recovery.rs`): `loaded_representations_are_attached_when_open_returns`
  (reference and LSM: `Attached` with `applied = visible_ts` at open, `builds` 0, a loaded D
  settled, forced queries at once, re-persist writes both, a third open replays and writes
  nothing); `the_re_persist_writes_what_replayed_raises_the_rest`;
  `every_fallback_rebuilds_with_its_reason_and_the_open_succeeds` (kind 4, created in the
  tail, corrupt `.seg`, corrupt `.idx`, missing `.idx`, replay panic of each kind, settle read
  error through `ReadFaults` with a tail that does not read the table; only the broken one
  rebuilt, the other attached at open, all re-persisted by the next checkpoint and loaded by
  the next open); `a_dropped_representation_writes_at_its_first_checkpoint_instead_of_raising`;
  `load_representations_off_rebuilds_everything`; `a_tail_mutation_is_written_in_both_rule_a_orders`
  (5a review L3 and exit 4d: LSM, the table held below the representations by rule A and the
  representations kept below the table; the retained WAL starts at the minimum, the tail
  mutation is replayed, the re-persist writes, a commit to another table raises, one to the
  table writes; last-mutation timestamps after recovery); `last_mutation_after_recovery_without_a_tail`;
  `a_raise_across_incarnations_is_a_write_and_reloads_equal` (review finding 14-1 through a
  crash and reopen); `representations_load_across_reopens_like_a_rebuilt_engine` (12 seeds,
  both storages: random upserts and deletes, held snapshots, GC, maintenance, plain and
  flushing checkpoints, clean and crash reopens against a model; every persisted entry loaded,
  only the expected reasons, equal to an engine opened with `load_representations = false`;
  one run: 274 reopens, 460 representations loaded). `tests/recovery_v2.rs`:
  `engine_recovery_loads_derived_components_at_every_point` (the matrix with real files:
  derived behind its table and the system with the mixed record 12 of item 3 review L3,
  ahead of its table under rule A, at `checkpoint_ts` with raised entries, kind 4, created
  after the manifest; whole and torn tails; exact directory, second open writes nothing),
  `engine_recovery_with_derived_components_crashed_at_every_operation` (1 071 crash points,
  no "file check", "replay panic" or "settle read error" after any crash),
  `two_components_on_one_table_skip_what_their_files_hold` (item 3 review L3, per-writer
  filter observed through `inject_rep_panic` at timestamps below and above each component's
  point), `stop_before_with_persisted_derived_entries` (item 3 review L3),
  `a_file_sequence_above_the_recovered_table_rebuilds` (S10 and X8 after replay, crafted
  headers). `tests/differential.rs`: `representations_load_after_crash` (model histories
  with the projection and the index, maintenance and checkpoints at random steps, a crash;
  loaded representations equal the model at the recovered timestamp; 150 seeds). In
  `rizzdb-log`, the vacuous `derived_loaded.is_empty()` of
  `a_full_state_recovery_releases_persisted_derived_entries` became checks of `components`,
  `min_replay_from` and `replayed` (the kind 5 entries hold the WAL), and the routing test
  gained the mixed-record fixture (record 12 validated and applied once, 10 derived-only).
  Changed: `not_attached_then_written_then_raised` (the reopen now loads the raised file and
  a checkpoint keeps it); `checkpoint_files_equal_the_validated_state` checks a kept or
  raised file written before a reopen against the earlier open's validator history.
- **Must-fail checks** (by hand, reverted): (1) without the per-writer filter, seven tests
  fail (the debug `T0` assertion makes it a replay panic) and
  `two_components_on_one_table_skip_what_their_files_hold` fails; (2) a re-persist that raises
  a writer that replayed a mutation fails seven tests, among them the matrix, the rule-A test
  and the differential; (3) without the after-replay `next_sequence` check
  `a_file_sequence_above_the_recovered_table_rebuilds` fails; (4) without setting the
  last-mutation timestamps at start the rule-A test fails (M1 assertion); (5) a
  `derived_replay_from` of `None` (no derived routing) fails six tests; (6) a loaded writer
  attached with `RepPersist` empty fails `not_attached_then_written_then_raised` and the
  rule-A test; (7) replay without `catch_unwind` and (8) a settle error that fails the open
  each fail the fallback test; (9) the spec's hand check for finding 14-1 (epoch check
  removed, `last_mut` replaced by a writer-side change mark, here 0) fails
  `a_raise_across_incarnations_is_a_write_and_reloads_equal` at "written, not raised", and
  with that assertion removed at the reopen's content check (the stale file is loaded).
- **Measured** (release, `SimVfs`, the bench's L1 setup: 1 M rows, projection `(id,
  category, value)` and index on `category`, closed after `checkpoint_flushing()` (D empty at
  close, nothing replayed); a temporary test, three runs; time from `Engine::open` until both
  cover `visible_ts`, no executor):

  | | Run 1 | Run 2 | Run 3 |
  | --- | --- | --- | --- |
  | loaded (8.94 MB read, load 39–40 ms, settle 0 rows) | 63.9 ms | 40.6 ms | 41.3 ms |
  | rebuilt (`load_representations = false`) | 1.688 s | 1.698 s | 1.693 s |
  | ratio | 0.038 | 0.024 | 0.024 |

  Against criterion 3: the estimate was ≤ 0.15 s loaded and 1–4 s rebuilt (ratio ≤ 0.15);
  measured 41–64 ms and 1.69 s, ratio 0.024–0.038, far within the target (≤ 0.5). The large-D
  run is item 7's.
- **For items 7 and 8:** `rizzdb_bench::crash::recovery_times` still measures the rebuild only
  (no `load_representations` switch, a tail of 10 000 commits); item 7's `recovery --storage
  lsm` needs the loaded/rebuilt pair above. The crash loop's `check_representations` waits for
  coverage; item 8 should assert `derived_loaded` after every recovery that found persisted
  entries and the criterion 5 reasons. `EngineConfig::load_representations` is the switch.

**Item 6 review fixes** (`e1ffb2c`, `Work-Item: phase-14/review`; Review log rows of item 6, which also
cover the 5b review fixes `4f02b38`). Each is decided by agent judgment (delegated 2026-11-02)
where the finding left a choice.

- **M1, help keeps capped:** verified in part. A help checkpoint's `Keep` has no WAL limit, but
  help checkpoints do not recur on their own: one runs when an **entry-less** LSM table reaches
  `l0_stop` uninstalled runs, and its install gives that table an entry (flushes then install
  durably), so a later help checkpoint needs another new table. Measured without the cap (no
  executor, 6 000 commits to one new table after a regular checkpoint): one help checkpoint;
  the system component stayed at its `C` (249) while `visible_ts` reached 6 605, so the WAL was
  held by the system component as much as by the kept entries (at 4). Without user checkpoints
  such a database's WAL is bounded by nothing (as before Phase 14); what the keep adds is the
  hold across help checkpoints of a workload that keeps creating tables. Fixed as decided by the
  main session: `persist::decide_capture` keeps only while `wal_now − replay_wal < 2 ×
  max(cwb / 2, F)` (`help_keep_cap`), else `RebuildRequired` (writer attached, `RepPersist`
  cleared, the install releases the WAL, the next regular checkpoint writes). The existing
  `a_help_checkpoint_writes_no_representation_file` (b) now accepts kept or released (its 1 KiB
  `cwb` reaches the cap). Tests: `persist::tests::a_help_checkpoint_keeps_at_most_twice_the_threshold`
  (both terms, both epochs); `lsm_storage::help_checkpoints_hold_the_wal_at_most_twice_the_threshold`
  (no executor, `cwb` 128 KiB, a new entry-less table per round until its help checkpoint, a
  write to the represented table every 10 commits; at every help checkpoint a kept entry holds
  `< cap` (+ an eighth for segment headers) and a released one `≥ cap`; kept past the threshold
  at three help checkpoints, released at 147 667 B of a 131 072 B cap, three help checkpoints
  after it stay `rebuild-required`, no segment or index bytes written, both writers attached, a
  regular checkpoint writes both). Must-fail: an uncapped keep fails both tests. Criterion 4c,
  "Checkpoint decisions", "Retention bound", the ADR 0018 note and the ADR 0014 note updated.
- **M2:** `crash_every_operation` takes a `check` run on the crashed recovery and the second
  one; the derived matrix's asserts `derived_loaded == case.loaded` and
  `check_loaded_representations` (forced projection scans and index lookups equal the row store,
  which equals the model). Must-fail: a loader that treats every entry as `load_representations`
  off when an unreferenced `.seg`/`.idx` (a crashed re-persist's orphan) is in the directory
  passes the test without the check and fails it at op 76 of the first case.
- **L1:** `recovery::attach_inputs` builds step 7's inputs; a ready writer whose entry in the
  current manifest is not persisted (only the release fallback of the re-persist's install,
  5a L4) is dropped and listed as `"rebuild-required (re-persist fallback)"` (list re-sorted),
  so the representation rebuilds through the handover. Unit test
  `a_writer_without_a_persisted_entry_is_rebuilt_not_attached`; must-fail: the old
  `unreachable!` panics.
- **L2:** a load's `Error::Io` gets the reason `"file read error: …"` (`loaded::load_reason`; a
  missing file is S1/X1, checked against the directory listing, so it stays "file check"). It
  still rebuilds instead of failing the open: tables fail the open on an unreadable file because
  they are the authority, a representation file is derived and its rebuild reads only the tables
  (as the settle's read errors already do). Criterion 5's forbidden reasons gain "file read
  error" (`assert_no_content_fallback`). `load_one` documents that a changed `block_rows` (S6
  equality) and a lowered `max_index_codes` (X6) rebuild. Test
  `a_file_read_error_rebuilds_with_its_own_reason` (a `Vfs` failing `.idx` opens; the
  projection loads, the index rebuilds and answers like the row store); must-fail: the reason
  "file check".
- **L3:** `replay_exact` interns with `try_intern` and returns `Unsupported` ("engine limit: …
  (replay)"); `LoadedIndexWriter::apply_replay`/`apply_replay_commit` return `Result`, and
  `loaded::apply` drops the writer with `"replay error (record at <ts>): …"` (criterion 5
  forbids it after a crash). `load_one`, `merge_runs_private` and the settle stay outside
  `catch_unwind`, documented at `load_one`: they return every rule violation, read error and
  code-limit error as an `Err`, so a panic there is an engine bug that should fail the open.
  Test `a_replay_past_the_code_limit_is_an_error`; must-fail: `intern` panics.
- **L4:** the re-persist `debug_assert_eq!`s the writer-side `replayed` mark against
  `last_mutation[table] > replay_from` (`Ready` carries its table). The decision stays on the
  mark (equal by the per-writer filter). Must-fail: a mark set for every other timestamp fails
  five recovery tests.
- **L5:** a help checkpoint keeps a persisted entry of an earlier epoch too (subject to the M1
  cap); `RepPersist::replay_from > 0` always names a file this engine wrote or loaded, and the
  kept entry is sound across incarnations. Unit test updated (`a_help_checkpoint_never_writes`:
  epoch 4 → keep); must-fail: requiring the epoch fails it.
- **L6:** `EngineConfig::load_representations` documents that `false` is destructive: with a
  re-persist every entry becomes `rebuild-required` and its file is retired; without one the
  first checkpoint after the rebuild replaces the files.
- **L7:** `IndexWriter::set_bit` takes the code and inserts the interned value
  (`ValueCodes::value`), at every caller (build load, commit apply, replay, settle).
  `IndexWriter::check_rules` asserts every value-map key shares its string with its code's
  value (Text and Json). Test `a_re_added_value_is_the_interned_one` (a value loses its last bit
  in replay and is put again with a fresh `Arc<str>`); must-fail: a copied key fails it and
  three replay tests through `check_rules`.

**Item 7** (harnesses and first measurement, one run each, release build, 4 cores, runs one at
a time). Each point below is decided by agent judgment (delegated 2026-11-02).

- **`rizzdb-experiment recovery --storage lsm`** (`crash::recovery_loaded_vs_rebuilt`; `--runs N`,
  `--dirty-updates N`): the L1 table (`setup`: 1 M rows, projection `(id, category, value)`, index
  on `category`, LSM storage, `SimVfs`), closed after `checkpoint_flushing()`, opened twice from
  the same durable state (loaded; `load_representations = false`); each figure is `open` until
  both cover `visible_ts`, no executor. The loaded open asserts both loaded, nothing rebuilt,
  `builds` 0. The large-D run holds a read-only snapshot while 100 000 single-row category
  updates of random keys commit (100 per transaction) and while `checkpoint_flushing()` writes
  the index, so its D holds every changed row. The reference-storage `recovery` is unchanged.
  Test `loaded_recovery_runs_complete_at_small_scale` (5 000 rows, both variants).
- **`rizzdb-memory larger-than-memory --representations`** (`LtmOptions::representations`):
  after the load a sampled **build stage** creates `big_p (k, ver)` and `big_ver (ver)`, waits
  for both to cover and takes **one checkpoint** (so the reopen finds persisted entries even
  when the run is too short for the checkpoint task; without it the small test's reopen found
  them "created in the tail"). Stages are load, build, workload, reopen, verification
  (`heap_max` has five entries; build 0 without representations); the ceiling is `budget + 96
  MiB`, and every sample records `representation_bytes().total()` (`rep_bytes_max` per stage;
  none at the reopen, which has no engine until `open` returns). The **third reader** alternates
  forced projection range scans (`k` in a range of 100, `(k, ver)`, checked by version with the
  key-range rule: `check_version`, the absence rule of `check_read`) and forced index lookups
  `ver = v` for `v` in `4..=max version written`: a first lookup names the keys, their digest
  states are read, a second snapshot's rows are checked like the RowId-chunk reader (content,
  version `v`, bounds), and a key found at `v` whose digest did not change must be found again.
  The reopen asserts both loaded and no build. The **verification** scans the projection in
  ranges of 65 536 keys (presence and version equal to the digest), compares the facet counts
  with the digest's per-version counts, and compares every value's keys (forced `index_scan` of
  `k`, read from the column, not through `Batch::rows`) exactly with the digest; builds after
  the verification must still be 0. The 13b smoke test runs a second time with
  representations.
- **Criterion 3** (`recovery --storage lsm --rows 1000000`, seed 1): loaded **116.6 ms**
  (open 116.6 ms, 8.94 MB read, load 73.8 ms, settle 0 rows), rebuilt **2.620 s**, ratio
  **0.045** (target ≤ 0.5). Estimate: ≤ 0.15 s, 1–4 s, ≤ 0.15: met. The load is above item 6's
  39–40 ms and the ≤ 50 ms sub-estimate (a single cold run; item 2's review saw first runs of
  52–96 ms); it stays well inside the total. **Large D** (`--dirty-updates 100000`, no target):
  95 224 rows settled in 0.956 s (the ordered-scan path, ≈ 10 µs per row), load 131 ms (9.21 MB),
  loaded 1.105 s against 3.038 s rebuilt, ratio 0.364.
- **Criterion 6** (`--budget-mib 64 --seconds 300 --representations --seed 1`, `StdVfs`):
  1 186 000 rows, 268.7 MB live encoded data, 599 998 commits (2 000/s), third reader 12 278
  range scans and 12 194 lookups (4.03 M rows checked), 0 stalls. Heap maxima (MiB): load 20.1,
  **build 63.1**, workload **122.2**, reopen 44.6, verification 55.0; **0 of 406 samples above
  160 MiB**. Representations' reported heap: workload ≤ 23.3 MiB, verification 15.6 MiB. The
  reopen (0.77 s, 19.0 MB of WAL) loaded both, 0 builds; the verification checked 1 213 766
  projection rows and 9 index values (1 213 766 rows) in 0.73 s, 0 builds after it.
  Against the estimates: workload 122.2 against 90–99 typical and ≈ 126 at the worst point
  (the sampled maximum over 300 s is the worst point: met); representations 23.3 against 22.4–31;
  reopen 44.6 against ≤ 60; verification 55.0 against ≈ 72. **Build 63.1 against ≈ 47 (a
  miss of the stage estimate, not of the criterion):** the samples (20.1, 56.8, 60.1, 63.1 MiB,
  representations 0 until attached) and a 10-s rerun show the **block cache** growing from 0 to
  32.0 MiB during the build (the two full scans read every block; the cache is part of
  `memory_budget`, 13b), so the representation share is ≈ 11 MiB against the estimated 13.4.
  The estimate took 13b's load maximum (33.1 MiB, with a partly filled cache) as the base; with
  a full cache the base is ≈ 52 MiB. The ceiling keeps a ≥ 97 MiB margin at the build and ≥ 37
  MiB at the workload's maximum, so no spec change beyond this note. (A first run, with a
  compile competing for the cores and an earlier verification that read the index through
  `Batch::rows`, reached 375 615 commits and 133.7 MiB in the verification, still 0
  violations; the row-per-key `Batch::rows` added ≈ 60 MiB, fixed before the run above.)
- **Criterion 7** (`latency --seconds 600 --storage lsm --l0-phase 1`): WAL / logical 2.338,
  (WAL + files + manifests) / logical 11.46, **debt-inclusive 14.12 = 6.04× WAL-only** (target
  ≤ 10×; estimate ≈ 5.9–6.0×, 13b at K = 1: 5.55×). Representation file bytes: window 7.26 MB
  segment + 2.29 MB index (one rewrite each, estimate `F_p` ≈ 7 MB, `F_i` ≈ 2 MB), with the debt
  step 14.68 + 4.65 MB (the second write each, as estimated). 977 commits/s.
- **Criterion 8** (`latency --seconds 60 --storage lsm`): p99.9 holds Store 32 µs, Authority
  64 µs, Projection 1 µs, Index 1 µs, Registry 32 µs, Subscription 8 µs, Lsm 2 µs (all ≤ 1 ms;
  Commit 2.05 ms, excluded); single-row `commit()` p50 / p99 / p99.9 49 µs / **244 µs** / 1.12
  ms (target p99 ≤ 5 ms; estimate "unchanged from 648–679 µs": lower).
- No measured criterion missed its target; item 9 repeats each × 3.

**Item 8** (crash and retention campaign). Each point below is decided by agent judgment
(delegated 2026-11-13).

- **Crash at every operation** (`rizzdb-txn/tests/persisted_crash.rs`; LSM tables, 1 KiB WAL
  segments, `work_batch` 16, no executor): a checkpoint writing a new `.seg` and `.idx`
  (`checkpoint_flushing` after changes, both files replaced; 52 crash points), a checkpoint
  turning the index `rebuild-required` (disconnected by `inject_rep_panic`, the projection
  written; 42), a checkpoint raising both (only another table committed: same files, higher
  `replay_from`, nothing written; 47), and a recovery that loads both files, replays a tail of
  10 commits, settles the index's loaded D and re-persists while rule A holds the LSM table
  below the representations (asserted on the fixture's manifest; 140). After each crash: the
  rows equal the fixture's, `derived_loaded` equals the durable manifest's persisted entries
  (read before the open), no forbidden reason (criterion 5's five), loaded representations
  `Attached` with `upper = visible_ts`, forced projection scans and index lookups equal the
  row store; then a commit, a second recovery checked the same way, a flushing checkpoint and
  the exact-directory check. Must-fail: without the segment file's `sync` before the install
  the write case fails. Retention 4a–4d were covered by items 3, 5a and 6 (`persisted_decisions`
  4b and 4c, the recovery matrix's both rule-A orders); the campaign adds no retention test.
- **Crash loop** (`rizzdb_bench::crash`): after every checkpoint and every recovery the files of
  the durable manifest's persisted entries are checked for content equality
  (`check_derived_files_with` against the shadow state at `written_at`; states of files kept or
  raised across a recovery come from the previous validator or from a map of the held files'
  states); before every open the durable manifest's persisted entries are read, and the
  recovery must load exactly them with no forbidden reason (asserted; must-fail: with
  `load_representations = false` the first such recovery fails). An LSM loop now checkpoints
  with probability 0.03 per step instead of 0.003, so most recoveries find persisted entries and
  halts land in representation writes (at 0.003 seed 1 had 1 checkpoint and 2 loading
  recoveries in 20 iterations); the reference loop keeps the P0 rate. New counters
  `derived_files_checked`, `recoveries_loading`, `representations_loaded`. The CI test's LSM
  seed moved from 315 to 332 (the first from 316 reaching `A + 1` at the new rate) and asserts
  the new counters.
- **Process-kill** (`process_kill.rs`): before each reopen the child's durable manifest's
  persisted entries are read; the reopen must load exactly them, with no forbidden reason; at
  least one recovery must load (debug and release, reference and LSM: 20/20 each, 19–20 of 20
  recoveries loaded persisted representations).
- **13b database** (`a_13b_database_rebuilds_then_persists_its_representations`): a database
  whose every derived entry is kind 4 with a WAL tail (written by this engine with the
  representations not attached at the checkpoint, which installs exactly 13b's entries; the
  kind 4 codec is unchanged and item 3 decodes a 13b manifest) opens, rebuilds both through the
  handover ("rebuild-required", one build each), the next checkpoint persists both (kind 5),
  and a reopen loads them with no build.
- **Campaign** (`release-checked`, `rizzdb-experiment crash --storage lsm --iterations 20
  --seed 1..10`): **200/200** recoveries at the acknowledged commit (no halt fell in an
  unknown-outcome commit that recovered); per seed: commits 677–1 354,
  checkpoints 19–41, re-persists 16–20, derived files checked 74–120 (976 in all),
  recoveries that loaded persisted representations 16–20 per seed (**188 of 200**, each
  loading both), 49–78 s per seed. Process-kill 20/20 (above). The `RIZZDB_LSM_TINY=1` suite is
  part of every push's definition of done.

**Item 9** (final measurements and close; release binaries of `01029be`, 2026-11-13, one run
at a time; [results](../experiments/phase-14-results.md)). Every measured criterion met in all
three runs: criterion 3 ratio 0.034–0.037 (large-D 0.36, no target); criterion 6 workload
maximum 120.4–125.7 MiB against 160 MiB, 0 violations, both representations loaded at every
reopen with no build, every representation row verified; criterion 7 6.04× / 5.98× / 6.05× at
`--l0-phase` 1–3; criterion 8 p99.9 holds ≤ 128 µs, single-row `commit()` p99 148–244 µs;
criterion 9 the 10-minute correctness run 0 divergences, the crash campaign of item 8 (200/200,
process-kill 20/20) and the full definition of done with and without `RIZZDB_LSM_TINY=1`. The
README has no P1 milestone to tick; the P1 plan's Phase 14 section records the close.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 14-1 (critical) `Raise` unsound across a disconnect and re-attach between checkpoints: `last_change` was written only by the attached writer, so commits in `(C1, Tb]` of a rebuilt representation were invisible and a stale file was raised (`root.rs:374`, handover) | "Unchanged" now reads the **table's** last-mutation timestamp (commit section, every commit); `RepPersist::epoch` records the incarnation at the capture whose install wrote the entry, and an epoch mismatch forces `Write`; the install stores the capture's epoch, so a rebuild between capture and install also forces the next write; decision 4, decision table, test "Raise across incarnations" with a must-fail hand check |
| spec | agent review 1 | 14-2 (high) recovery order contradicted the code: `finish` creates the WAL `from_parts` needs, and the quarantine requires `min_replay_from ≥ visible_ts` with derived entries included (`rizzdb-txn/src/recovery.rs:316`, `rizzdb-log/src/recovery.rs:965`) | Recovery reordered: re-persist from the private loaded writers via `RepCapture`s in the recovery capture, then `finish`, then `from_parts` attaches; `RepPersist` and last-mutation initialization specified |
| spec | agent review 1 | 14-3 (medium) the derived `StopBefore` clause was unreachable (kind 5 `replay_from ≤ checkpoint_ts = system replay_from`, `rizzdb-log/src/recovery.rs:631`) | Clause and its test removed; P3 states why derived points never exceed the system's; WAL gaps stay corruption as for other components |
| spec | agent review 1 | 14-4 (medium) settle cost unestimated; D not bounded by the prune trigger under long snapshots | Settle by point reads up to `max(work_batch, rows/64)` rows, else one ordered scan merged with D; `settle_rows`/`settle_nanos` reported; criterion 3 estimate includes it; a large-D run (snapshot held) is measured; the "bounded by the prune trigger" claim removed |
| spec | agent review 1 | 14-5 (medium) a stateless `scan_chunk` over `newest(ts)` makes the checkpoint write quadratic (`view.rs:141`) | Replaced by a stateful `DeltaRoot::merge_cursor` over `DeltaCursor`; memory restated |
| spec | agent review 1 | 14-6 (medium) decode rules incomplete: index identity, types, chunk values `< 2^16`, sequences `< next_sequence`, code limit (panicking `intern`), no `schema_columns` in the index file (ADR 0020); segment bytes between meta and footer outside every CRC; ids vs entry; block rows; all-NULL zones | Enumerated rules S1–S12 and X1–X10, each tested; `schema_columns` added to the index file; `meta_offset + meta_len == len − 32`; `has_values` flag for all-NULL zones; the code limit checked before interning |
| spec | agent review 1 | 14-7 (medium) item 5 depended on recovery (test 4d) and was too large; size M understated | 4d moved to item 6; item 5 split into 5a (decisions, install) and 5b (file writes, stats); size L |
| spec | agent review 1 | 14-8 (medium-low) `UNKNOWN` encoding and `rows` unspecified; codes cannot compare equal after prunes (`index.rs:315`) | Sentinel `u32::MAX − 1`, `rows` counts known codes, `root.rows` recomputed at the settle; round-trip compares codes restricted to values with bits |
| spec | agent review 1 | 14-9 (low-medium) D re-sorted by `seq` "in chunks" needs all of D in memory; `since` unused after the settle | D stored as a `PBitmap` of sequences (already ordered); loaded D rows get no `dirty_since`/`dirty_by_ts` |
| spec | agent review 1 | 14-10 (low) criterion 7 baseline taken from the phase-0 runs; setup flush and debt prefix not stated (`experiments.rs:1521, 1571`) | Baseline 5.55–5.71× at `--l0-phase` 1–3 → estimate ≈ 5.9–6.0×; setup's `checkpoint_flushing` and the `"0"` prefix stated |
| spec | agent review 1 | 14-11 (low) criterion 3 estimate inconsistent about replay and re-persist | Measured after `checkpoint_flushing()`: nothing replayed, no re-persist in the timed path; estimate restated |
| spec | agent review 1 | 14-12 (low) memory estimate omitted the checkpoint write and index container copies; MB/MiB mixed | Added (+3.5 MiB); all in MiB; worst point ≈ 126 MiB, margin ≥ 34 MiB |
| spec | agent review 1 | 14-13 (low) criterion 4c and the design disagreed on the bound's terms | Both name one segment, the frames appended during one checkpoint and those in flight; the test is single-writer |
| spec | agent review 1 | 14-14 (low) "D ⊆ rows changed after the last settled point" undefined; test 4b racy with an executor | Defined against the shadow history; 4b runs without an executor |
| spec | agent review 1 | 14-15 (low) P1 exit criterion 2 effectively narrowed (resident representations, heap allowance) but only flagged | Recorded in `p1-plan.md` (Phase 14 section) as the Phase 13 narrowing was |
| spec | agent review 1 | 14-16 (low) capture lookups unspecified (representation without state; map lock edge) | The capture iterates `section.sync`; a representation of `header` without a writer is `RebuildRequired`; no new lock edge |
| spec | agent review 2 | 14-17 (high) S10/X8 rejected valid files when rule A holds the table below the representation (the component's `next_sequence` is at the table's `replay_from`, `manifest.rs:155`) | Both files store the table's `next_sequence` at `written_at`; row ids are checked against it, and after replay it must be ≤ the recovered table's |
| spec | agent review 2 | 14-18 (medium) `RepPersist` unspecified for representations not loaded at open: a rebuilt one could raise a corrupt file | Every representation not loaded at open starts with `replay_from = 0` (first capture writes); test added |
| spec | agent review 2 | 14-19 (medium) criterion 5's "`derived_rebuilt` empty" contradicts expected kind 4 and tail-created rebuilds | Criterion 5 forbids only the reasons file check, replay panic, settle read error |
| spec | agent review 2 | 14-20 (medium) the decision table's re-persist row is not the rule recovery uses | Row removed; the table points to recovery step 5; re-persist decisions tested with recovery |
| spec | agent review 2 | 14-21 (low-medium) stale "truncation" reason | Replaced by "settle read error" |
| spec | agent review 2 | 14-22 (low) stale "D with last-change timestamps" (ADR amendment 2) | "D as row sequences" |
| spec | agent review 2 | 14-23 (low) bound term misnamed in the Reopen memory row | `max(1.5 × cwb, F + cwb)` ≈ 96 MiB |
| spec | agent review 2 | 14-24 (low) index `lower` tied to the settle | `lower = visible_ts` and `rows` recomputed for every loaded index at end of replay |
| spec | agent review 2 | 14-25 (low) "generation 1" could collide with `next_generation` (`projection.rs:140`) | Loaded writer takes `shared.next_generation()` |
| spec | agent review 2 | 14-26 (low) `SyncWriter` cannot expose roots (`synchronous.rs:26`) | New method `persist_root(&self) -> Option<RepRoot>` |
| spec | agent review 2 | 14-27 (low) `FileKind::Segment` needed by item 3; test 4a listed twice | Both kinds in item 3 (item 2 depends on 3); 4a only in item 3 |
| spec | agent review 2 | 14-28 (low) replay seals delta runs without merging them (`projection.rs:521`) | Loaded projections merge runs at end of replay |
| spec | agent review 2 | 14-29 (low) X7 accepted a value with zero chunks | `chunk_count ≥ 1` per value |
| 1 | agent code review | M1 (medium) the builder's Text interning `HashMap<Arc<str>, u64>` and the `finish` peak (map table alive while the collected `Vec`, the remap and the dictionary are allocated) make the transient O(distinct) with a large constant (1.2 M unique strings ≈ 50 MiB table + 29 MiB `Vec`), not stated in the spec (`segment.rs:588, 635–642, 748–775`) | Verified in part, fixed in 701c199. The O(distinct) transient and its absence from the spec were real. The `finish` claim was partly wrong: the map was the temporary of `into_iter().collect()`, freed at the end of that statement, so only the 24-byte `Vec` coexisted with the table; the remap (8 B) and the dictionary came after. Changes: `u32` codes (pending block codes and remap halve; a map slot stays 24 bytes with padding); `finish` drains the map into a 16-byte insertion order and frees it before the `u32` permutation, remap and dictionary; `Segment::builder_transient_bound` computes the term (≈ 45–86 B per distinct value, the resize of the table dominating); stated under "Builds" and in the memory table (0 for the 4× run's `(k, ver)`); the self-test gained `tags (id, name)` with every name distinct, bound 2 chunks + the computed term (6 403 KiB measured, 9 773 KiB bound at 200 000 names) |
| 1 | agent code review | M2 (medium) the self-test bound is ≈ 3× slack (two chunks counted with decoded rows the warm caches share) (`memory.rs:131–158`) | Fixed in 701c199: bound = 2 × the measured chunk (largest allocator growth of one chunk over a full scan, 41–42 KiB) + `builder_transient_bound` (open block, block vector, interning); runs at `N / 4` and `N` and asserts the low-cardinality transients grow by at most their bound's growth plus one chunk (sampler noise under contention, observed 20–56 KiB for the index). Measured / bound: 114/265 KiB (projection), 35/83 (index), 6 403/9 773 (tags). The cold-LSM decode path is noted as unmeasured (implementation notes); must-fail: a collect-all `build_segment` exceeds the bound and fails the flatness check |
| 1 | agent code review | L1 (low) Text zone maps clone the incoming value instead of the interned `Arc`, while `heap_bytes` counts them as 0 (`segment.rs:657–661, 353–357`) | Fixed in 701c199: the zone value is the interned key; the builder proptest asserts every Text zone value is pointer-equal to its dictionary entry (must-fail checked) |
| 1 | agent code review | L2 (low) the self-test runs 200 000 rows in debug in both nextest jobs | Measured: ≈ 62 s in debug with the review's additions (two sizes, `tags`), ≈ 15 s in release. Fixed in 701c199: the test passes `--rows 100000` in debug builds (≈ 27 s, sizes 25 000 and 100 000, still in the flat regime; 10 000 rows was not), 200 000 in release; documented in the test and the implementation notes |
| 1 | agent code review | L3 (low) `MergeCursor::next_chunk` skips tombstones and newer versions without counting toward `max`, so a call is O(delta) (`view.rs:503–547`) | Fixed in 701c199: every passed segment row and delta entry counts (plus at most one row's entries gathered at once; `DeltaCursor` gathers one row per step and counts visited entries); chunks may be short or empty before the end, `is_done()` reports it; `debug_assert!(ts >= segment.t0())` in `merge_cursor`; unit test `merge_cursor_calls_are_bounded_by_max` (must-fail checked); spec interface and notes updated, so item 5b's writer loops on `is_done()` |
| 1 | agent code review | L4 (low, optional) no interleaved proptest of a partially consumed cursor while the writer moves on | Added in 701c199: `merge_cursor_equals_merge_scan` opens cursors mid-history and reads one chunk per later step through appends, run merges, compactions and rewrites, comparing with the `merge_scan` of the root taken at opening |
| 1 | agent code review | Nit: `build_segment` inlined a copy of `project()` (`projection.rs`) | Fixed in 701c199: `project_into(&mut Vec)`, used by `project` and `build_segment` |
| 3 | agent code review | L1 (low) the install check ignores the file kind and accepts any id this checkpointer allocated, not only this attempt's (`checkpoint.rs:564–588`) | Fixed in 1ea4e4a (`Work-Item: phase-14/review`): the old map is keyed `FileId → (FileKind, FileRef)` and a carried file must keep its kind (test: a segment file named by an index entry is refused, must-fail checked). Per-attempt tracking at the checkpointer is not possible (LSM runs are allocated by flushes between installs and named by a later install), so the checkpointer keeps "allocated by this checkpointer" (doc and item 3 notes reworded); the per-attempt rule for derived files is the engine's `check_derived_file` (item 5a) |
| 3 | agent code review | L2 (low) an unknown `rep` or kind 4 `state` decoded as Invalid (fallback), not Unsupported (`manifest.rs:296–300, 847`) | Fixed in 1ea4e4a: `unsupported_entry` classifies an unknown `rep` (kinds 4, 5) and an unknown kind 4 `state` as `Unsupported`; `unknown_versions_are_unsupported_not_invalid` covers all three (must-fail checked) |
| 3 | agent code review | L4 (low) doc lines over 100 characters (`checkpoint.rs:663`, `files.rs:8`, `files.rs:349`) | Fixed in 1ea4e4a (rewrapped) |
| 2 | agent code review | H1 (high) S10 never checks that a block's `base` is its first row id, which `Segment::position` (binary search over the bases) relies on; a crafted file with a shifted base and compensated offsets loads and `position` misses rows (`file.rs:724–740`, `segment.rs:360–372`) | Verified (both crafted files loaded; `position(id 6)` was `None`, and with a base below an earlier block's ids 8–14 were missed). Fixed in f5c2635: S10 requires offset 0 first; two crafted `s10_row_ids` cases (must-fail checked) |
| 2 | agent code review | M1 (medium) the writer holds the encoded meta region twice (`Meta::encode()` `Vec` copied into the output buffer) (`file.rs:576–606`) | Verified. Fixed in f5c2635: the meta region is streamed in pieces with a running `crc32c_append` through the ≤ 1 MiB buffer (pieces ≥ 1 MiB appended directly; strings and `Json`/`Text` zone values from their `Arc`s); `meta_region_streams_through_the_buffer` checks every append ≤ 1 MiB for a > 3 MiB meta region (must-fail checked). Measured peak transient for a unique Text column over 1.2 M rows: 89 607 → 49 028 KiB; the remaining ≈ 40 B per distinct value (pass 1's dictionary) is stated in the spec's Write step and memory table |
| 2 | agent code review | M2 (medium) the two passes are consistent only by convention (`source: &dyn Fn() -> MergeCursor`), and a dictionary miss panics (`file.rs:461–466, 557–566`) | Verified. Fixed in f5c2635: `write_segment_file(vfs, id, &header, &root)` calls `root.merge_cursor(header.written_at)` in both passes (`written_at` is the one timestamp; no separate `ts`); a dictionary miss or a row-count mismatch between the passes is `CheckpointCorrupted`, so 5b's retire-on-error runs; fixture caller updated; 5b usage documented in the item 2 notes |
| 2 | agent code review | L1 (low) non-canonical encodings accepted: packed width above the minimum, `Int64` base below the minimum or nonzero in an all-NULL block, any `block_rows`, unused dictionary entries | Verified. Fixed in f5c2635: S11 checks minimal widths (row ids, `Int64`, `Text`), `Int64` base = minimum (0 if all NULL) and dictionary coverage (all cheap in the fused pass); S6 requires `block_rows` equal to the engine's (decided by agent judgment (delegated 2026-11-02): equality, not a bound; a reopen with another block size rebuilds). The "exactly one segment" claim now holds byte for byte. `s11_canonical_encoding` and S6/S7 cases, each check must-fail checked |
| 2 | agent code review | L2 (low) load 71 ms against the spec's ≤ 50 ms sub-estimate; `decode_block` makes several passes per column (`file.rs:742–840`) | Verified in part: re-measured (min of 9, release) the old loader at 38–43 ms; the 71 ms was a single run (first runs 52–96 ms, medians under machine load 54–98 ms). Fixed in f5c2635 anyway: each `Packed` unpacked once, one fused pass per column (NULL zero, codes, min/max, count), the `Int64` overflow check once per block from the max offset, zone maps from min/max; writer pass 1 materializes only Text columns. Load 39–40 → 7.8–7.9 ms (4×), 38–43 → 11.1 ms (L1); write 84–88 ms and 311–342 ms, unchanged within noise (the per-row dictionary work dominates) |
| 2 | agent code review | L3 (low) `SegmentFileHeader` doubles as expectation and header; `for_projection` returns `next_sequence: 0` (`file.rs:89–111`) | Fixed in f5c2635: `SegmentFileExpect { projection, table, columns, schema_columns, block_rows }` (`block_rows` added for L1) with `for_projection(def, table, block_rows)` and `header(written_at, next_sequence)`; noted for item 6 to read `LoadedSegment::header.next_sequence` |
| 2 | agent code review | L4 (low) duplicate `type_tag`; `u32` length `expect`s (`file.rs:142–153, 395, 523`) | Fixed in f5c2635: `rizzdb_log::codec::data_type_tag`; block and `Json` lengths return `Unsupported` (no row-size limit rules them out: the 16 MiB record limit, ADR 0002, bounds one row, a block holds `block_rows` rows) |
| 4 | agent code review | M1 (medium) X7 bypass: roaring 0.10.12 `deserialize_from` does not check that container keys ascend or are unique and `max()` reads only the last container, so chunks keyed `[1, 0]`, `[0xFFFF, 0]` or `[0, 0]` pass X7/X8 yet yield sequences ≥ `next_sequence`, can exhaust memory in `from_loaded`, and duplicate keys break `len`/`contains`/`remove` (`index_file.rs:257–285`, `pbitmap.rs` `push_chunk`) | Verified against `roaring-0.10.12/src/bitmap/serialization.rs` (`deserialize_from_impl` pushes containers in file order; only array order and bitmap cardinality are checked). Fixed in `9f1b7ef`: after `deserialize_from`, `one_container_of_key_zero` checks the serialized header (cookie 12346: `size = 1`, key 0; cookie 12347: `cookie >> 16 = 0`, key 0), after the `max() < 2^16` check; X7 in the spec extended; `push_chunk` documents the reliance. Test `x7_a_chunk_is_one_roaring_container_of_key_zero` (five crafted chunks, each accepted by `deserialize_from`, in value bitmaps and D; a run container of key 0 loads); must-fail checked. Decided by agent judgment (delegated 2026-11-02): header check over a `from_sorted_iter` rebuild (O(1), no copy) |
| 4 | agent code review | L1 (low-medium) a loaded, unsettled writer can be used like an attached one: a commit apply overwrites loaded dirty codes, a prune never visits loaded D rows, a settle of an attached writer clears D rows older snapshots need (`index.rs:583`, `install_prune`, `settle`) | Verified (loaded D rows have no `dirty_since`, so `apply_mutation` re-inserted `dirty_values` from `latest`). Fixed in `9f1b7ef`, the preferred variant: `LoadedIndexWriter` (from `from_file`/`from_loaded`) has only `apply_replay`, `settle(self) -> (IndexWriter, Settled)`, `root`, `heap_bytes`; it does not implement `SyncWriter`, and `IndexWriter` has no replay apply or settle. Type-level: calling `apply_private` on it does not compile (must-fail checked); test `a_settled_writer_applies_commits_like_a_built_one`. Decided by agent judgment (delegated 2026-11-02) |
| 4 | agent code review | L2 (low-medium) loader memory bounded only by the file's own `next_sequence` (dense `LatestValues` pages): one crafted row at `2^40` aborts on allocation (`index.rs:277–285`) | Verified (`resize_with` allocated every page up to the highest). Fixed in `9f1b7ef`: `LatestValues` pages in a `BTreeMap` by page number, memory bounded by the rows present (≤ one 16 KiB page per row, as the writer of the file held); noted at X8 in the spec and next to `IndexFileHeader::next_sequence`. Decided by agent judgment (delegated 2026-11-02) over an upper bound known before load: none is (under rule A the table component's `next_sequence` may be below the file's; the recovered table's is known after replay only); cost an O(log pages) lookup per apply. Test `a_row_far_above_the_others_costs_one_page`; must-fail checked (dense pages: 67 MB at `2^24`) |
| 4 | agent code review | L3 (low) `settle` interns through `ValueCodes::intern`, which panics at the code limit, so item 6 would rely on `catch_unwind` (`index.rs:977, 992`) | Verified. Fixed in `9f1b7ef`: `ValueCodes::try_intern`; the settle returns `Unsupported` ("engine limit: … (end-of-replay settle)"), the writer is dropped; note for item 6 in the implementation notes (treat like a settle read error; `apply_replay` still panics at the limit, under the specified `catch_unwind`). Test `a_settle_past_the_code_limit_is_an_error` (both paths); must-fail checked. Decided by agent judgment (delegated 2026-11-02) |
| 4 | agent code review | L4 (low) the 256-value bound (`ROW_CHECK_VALUES`) skips the "no extra bit" check for every index with more than 256 values (`index.rs:1156`) | Verified. Fixed in `9f1b7ef`: the writer counts `bits` (all bit changes through `set_bit`/`clear_bit`) and `expected_bits` (D rows' dirty codes plus one per other row with a latest value, updated per touched row, recomputed at load and settle); `debug_check_row` asserts equality for any index size. Test `the_global_bit_count_catches_an_extra_bit_in_a_large_index` (296 values, debug only); must-fail checked |
| 4 | agent code review | L5 (low) tests: (a) nullable columns with NULLs in round trip and replay; (b) the `SettlePath::Auto => settled.scanned` assertion is a tautology; (c) the replay proptest is not provably non-vacuous; (d) M1 crafted cases; (e) item 4 implementation notes and must-fail checks in the spec | (a) Partly wrong: indexed columns are NOT NULL (ADR 0008, `schema.rs:218` rejects an index on a nullable column), so no engine history holds a NULL index value; the format allows NULL (X5), so `null_values_round_trip_and_replay` covers it on a crafted root (round trip, replayed NULL puts on a clean and a D row, settle). (b) Fixed in `9f1b7ef`: `scanned == (resolved > max(work_batch, rows / 64))` with the file's `rows`, `resolved` = rows replay left unresolved, `scanned == (scan_chunks > 0)` (`Settled::scan_chunks` added); must-fail checked (a `2 × limit` threshold fails). (c) Fixed: `replay_cases_are_not_vacuous` runs 24 fixed seeds and requires authority-resolved D rows (525), D rows resolved by replayed puts (417) and deletes (102), multi-chunk scans (69); must-fail checked. (d) See M1. (e) The notes and must-fail checks were in the spec (item 4 Implementation notes); extended with "Review fixes" and their must-fail checks |
| 3 | agent code review | Low (item 3 review, folded into the item 5a fixes) `crates/rizzdb-bench/src/experiments.rs` `file_kind` (~863) classifies `.seg`/`.idx` as "other" | Fixed in `7c9d8b6`: `seg` and `idx` kinds; the latency report adds `representation_file_bytes` (window, with debt) from `CheckpointStats` |
| 5a | agent code review | M2 (medium) the 4c test asserts `CWB*3/2 + 2*segment + 512`, not the spec's `1.5×cwb + one segment`, and its "worst case" extra checkpoint at 0.45×cwb is not the worst (`tests/persisted_decisions.rs` ~456, ~467) | Verified. Fixed in `7c9d8b6`: extra checkpoints at the true worst point (last commit keeping `since < max(cwb/2, F)`) and at seeded random points; the spec's bound asserted after every commit with its terms (`max(cwb/2, F) + cwb + one segment + one commit`), with a small file and with `F > cwb/2` (the `F + cwb` term, real files since 5b); measured at 98 % and 94 % of the bound; both terms must-fail checked. The spec's bound needed no amendment; the derivation is in the item 5a review-fix notes |
| 5a | agent code review | L1 (low) the work-bound `capture_steps` assertion is tautological (`lib.rs` ~2394) | Fixed in `7c9d8b6`: `rizzdb-bench/tests/capture_bound.rs` counts the capture's allocations inside the commit section (`set_capture_probe`, `stats_alloc`): equal at 20 rows and at a 20 000-row segment with a 20 000-entry delta and a large D (20 allocations, 3 164 B); must-fail checked (a segment clone in `persist_root`: 163 allocations) |
| 5a | agent code review | L2 (low) `persist_root()` built inside the commit section for every attached representation even when the decision is Raise/Keep (`lib.rs` ~2355) | Fixed in `7c9d8b6`: decide first (`SyncWriter::persists`), root only for `Write`; a keep allocates two fewer (`capture_bound.rs`, must-fail checked with the 5a order) |
| 5a | agent code review | L4 (low) a `RepPersist`/manifest mismatch in `derived_entry` makes every later checkpoint fail with `CheckpointCorrupted`, the WAL grows unbounded (`lib.rs` ~2739–2750) | Fixed in `7c9d8b6`: `debug_assert!`; release installs kind 4 and clears `RepPersist` (the next attached capture writes; a `Write` now is impossible without the root at `C`, decided by agent judgment); negative unit tests for `derived_entry` and `check_derived_file` (stale same-kind file of a failed attempt, other kind, other length) and the fallback in both profiles (must-fail checked in release) |
| 5a | agent code review | L6 (low) a database without LSM tables has no checkpoint task, so Kept entries hold the WAL until a manual checkpoint; not stated | Spec line added under "Retention bound" (docs commit "Phase 14 item 5a reviewed"). Not changed, decided by agent judgment (delegated 2026-11-02): such a database never had automatic checkpoints and its full-state tables hold the WAL too, so a task spawned for representations alone would not bound it |
| 5a | agent code review (carried into item 6) | M1 (medium) `set_last_mutation` runs after `EngineInner::from_parts` while `start_storage` may already run, so a capture could read `last_mut = 0` and raise a stale file once loaded writers attach with `replay_from = R` (`recovery.rs` ~388–405) | Verified: latent, not reachable (whenever replay applied anything the re-persist puts every loaded entry at `visible_ts`, so a raise on `last_mut = 0` is correct; without replay every value is 0). Fixed in `70f9d39` anyway: the replayed map goes into `from_parts` and is set while the store is built, `start_storage` after it, before any `RepPersist` is set; `Store::set_last_mutation` is a `fetch_max`; tests `a_tail_mutation_is_written_in_both_rule_a_orders` and `last_mutation_after_recovery_without_a_tail` (must-fail checked) |
| 5a | agent code review (carried into item 6) | L3 (low) no test of a mutation in the WAL tail, a reopen, and the next checkpoint writing (not raising), in both LSM rule-A orders | Fixed in `70f9d39`: `a_tail_mutation_is_written_in_both_rule_a_orders` (table held below the representations, and representations kept below the table; the re-persist writes, a commit to another table raises, one to the table writes; exit 4d), must-fail checked |
| 3 | agent code review (carried into item 6) | L3 (low) missing tests: a mixed record (validated for one table, derived-only for another's representation), a `StopBefore` recovery with kind 5 entries, per-writer filtering with two components on one table at different points; the vacuous `derived_loaded.is_empty()` in `rizzdb-log/tests/recovery_v2.rs` ~1324 | Fixed in `70f9d39`: the mixed record in the `rizzdb-log` routing test and the engine matrix (index content), `stop_before_with_persisted_derived_entries`, `two_components_on_one_table_skip_what_their_files_hold` (filter observed through injected panics below and above each point; must-fail checked); the full-state test checks `components`, `min_replay_from` and `replayed` |
| 5b | agent code review | M1 (medium) a stalled committer's help checkpoint (`storage.rs` ~734–755 → `try_checkpoint` → `checkpoint_holding_run` → the representation write loop) writes representation files inside `commit()` (0.3–0.6 s per 1 M-row projection); with an executor the checkpoint task names frozen runs only after every representation file is written | Verified. Fixed in `4f02b38` as decided by the main session (agent judgment, delegated 2026-11-02): help checkpoints never write representation files (`Write` → `Keep` for a persisted entry of the current epoch, else `RebuildRequired`; the next regular checkpoint writes); tests `a_help_checkpoint_writes_no_representation_file` (two shapes, must-fail checked) and `a_help_checkpoint_never_writes`. The checkpoint task's install is not split from the writes: one manifest per capture is the 13a/Phase 14 protocol, a split is a design change; item 7's latency run measures it with the L1 projection. Spec ("Checkpoint decisions", item 5b review-fix notes) and ADR 0014 amendment note updated |
| 5b | agent code review | L1 (low) a panic mid-write orphans the attempt's files until restart (`write_and_install` retires `files.created()` only on `Err`) | Verified. Fixed in `4f02b38`: drop guard `Attempt` retires them unless the install completed; test `a_panicking_checkpoint_retires_the_files_it_created`, must-fail checked |
| 5b | agent code review | L2 (low) the 5a L4 release fallback is silent (`lib.rs` ~2777–2790) | Fixed in `4f02b38`: `CheckpointStats::derived_mismatches`, asserted 0 in the content-equality tests, the `CheckpointStats` test and the crash loop; 1 in the release fallback test |
| 5b | agent code review | L3 (low) `representation_bytes` double-counts index strings (`ValueCodes::string_bytes` and `value_heap` in `IndexRoot::heap_bytes`, one `Arc<str>`); strings shared with table rows are counted | Verified (1.110 of the allocator for a unique Text index at 100 000 rows). Fixed in `4f02b38`: `IndexRoot::heap_bytes` counts no strings (1.069); strings shared with resident rows documented as an upper bound; `rizzdb-memory rep-bytes` gains the high-cardinality Text index |
| 5b | agent code review | L4 (low) `check_derived_files` cannot catch an index root taken after `C` when only updates race; unused `seen` (`testing.rs` ~690–750) | Fixed in `4f02b38`: `check_derived_files_with` + `ShadowValidator::mutated_in` require a committed version in `(lower, written_at]` for every row of D, used by the checkpoint and `CheckpointStats` tests; `seen` removed; sanity must-fail checked |
| 5b | agent code review | L5 (low) the maintenance pin is held for the whole representation write, delaying GC, prune and compaction horizons | Documented in `4f02b38`'s docs commit (spec, "Checkpoint decisions", Write); no commit waits for it |
| 5b | agent code review | L6 (low) the segment writer's buffer is not reported to `max_buffered` (`persist.rs` ~216) | Fixed in `4f02b38`: `SegmentWriteStats::max_buffered` and `write_index_file_buffered` go to `note_buffered`; asserted ≥ 1 MiB, must-fail checked |
| 6 | agent code review (also over the 5b review fixes `4f02b38`) | M1 (medium) help checkpoints' `Keep` (`persist.rs` ~189 `decide_capture`, `storage.rs` ~738–750) holds the WAL without limit in an LSM database without an executor whose user never checkpoints; the reopen replays the whole tail into the loaded projection's delta (criterion 6's estimate) | Verified in part: the keep has no limit, but help checkpoints do not recur by themselves (one per entry-less table reaching `l0_stop` uninstalled runs; its install gives the table an entry). Measured without the cap: 6 000 commits after a regular checkpoint gave one help checkpoint, and the system component (at 249, `visible_ts` 6 605) held the WAL as much as the kept entries (at 4): without user checkpoints nothing bounds that WAL, as before Phase 14. The keep matters across help checkpoints of a workload that keeps creating tables. Fixed in e1ffb2c as decided by the main session (agent judgment, delegated 2026-11-02): a help `Keep` only while the entry holds back `< 2 × max(cwb/2, F)` since its `replay_wal`, else `RebuildRequired` (writer attached, the install releases the WAL); tests `a_help_checkpoint_keeps_at_most_twice_the_threshold`, `help_checkpoints_hold_the_wal_at_most_twice_the_threshold` (no executor, help checkpoints only, checked at each), must-fail checked; criterion 4c, "Checkpoint decisions", "Retention bound", ADR 0018 and ADR 0014 notes updated |
| 6 | agent code review | M2 (medium) the derived crash test (`recovery_v2.rs` ~1407–1421, `crash_every_operation` ~232) does not assert `derived_loaded == case.loaded` or the loaded content after a crash | Verified. Fixed in e1ffb2c: `crash_every_operation` takes a check run on the crashed and the second recovery; the derived matrix asserts `derived_loaded` and `check_loaded_representations` (equal to the row store, which equals the model). Must-fail: a loader that skips loading when a crashed re-persist's orphan is present passes without the check and fails with it |
| 6 | agent code review | L1 (low) if the re-persist's install falls back to kind 4 (release, 5a L4), the attach map hits `unreachable!` (`recovery.rs` ~467) | Verified (release builds only; debug asserts first). Fixed in e1ffb2c: `attach_inputs` drops the writer and records `"rebuild-required (re-persist fallback)"`, list kept sorted; unit test, must-fail checked |
| 6 | agent code review | L2 (low) a load's I/O error becomes "file check" (`loaded.rs` ~161–166); `block_rows` / `max_index_codes` changes undocumented | Verified. Fixed in e1ffb2c: reason `"file read error: …"` (a missing file stays S1/X1); still a rebuild, not a failed open, decided by agent judgment (delegated 2026-11-02): a table file is the authority, a representation file is derived and its rebuild reads only the tables (as for settle read errors); criterion 5's crash tests forbid the new reason; `load_one` documents the S6 and X6 rebuilds. Test with a `Vfs` failing `.idx` opens, must-fail checked |
| 6 | agent code review | L3 (low) `replay_exact` uses panicking `intern` (`index.rs` ~912); `load_one`, `merge_runs_private`, `settle` outside `catch_unwind` | Verified. Fixed in e1ffb2c: `try_intern`, `Unsupported` "(replay)", the writer dropped with `"replay error (record at <ts>): …"` (forbidden after a crash); not wrapped, decided by agent judgment (delegated 2026-11-02): they return every rule, read and limit failure as `Err`, a panic there is an engine bug that should fail the open (documented at `load_one`). Test `a_replay_past_the_code_limit_is_an_error`, must-fail checked |
| 6 | agent code review | L4 (low) the re-persist's Write/Raise uses the writer-side `replayed` mark (`recovery.rs` ~411) | Fixed in e1ffb2c: `debug_assert_eq!` against `last_mutation[table] > replay_from` (`Ready` carries the table); the decision keeps the mark, equal by the per-writer filter. Must-fail: a wrong mark trips the assertion in five recovery tests |
| 6 | agent code review | L5 (low) a help checkpoint with an epoch mismatch installs `RebuildRequired` though `Keep` is sound for a loaded or written entry | Verified (`RepPersist::replay_from > 0` only for files this engine wrote or loaded; "Why `Keep` is sound across incarnations"). Fixed in e1ffb2c: Keep (subject to the M1 cap); the old epoch stays, so the next regular capture writes; unit test, must-fail checked |
| 6 | agent code review | L6 (low) `EngineConfig::load_representations = false` with a WAL tail retires the persisted files, undocumented | Verified. Documented in e1ffb2c (destructive: the re-persist retires the files, else the first checkpoint after the rebuild replaces them) |
| 6 | agent code review | L7 (low) `set_bit` inserts the caller's `Value`, so a re-added value keeps a second `Arc<str>` that `heap_bytes` does not count (`index.rs` `insert_bit` ~481–485, `apply_mutation` ~661, `replay_exact` ~912–918) | Verified (`PMap::update` stores the key only on insertion; the interned `Arc` is the first row's). Fixed in e1ffb2c: `set_bit(code, seq)` inserts `ValueCodes::value(code)` at every caller; `check_rules` asserts each key shares the interned string; test `a_re_added_value_is_the_interned_one`, must-fail checked (also three replay tests) |
| 7 | agent code review | L1 (low) the build stage never sampled after the representations attached, so `rep_bytes_max[build]` was always 0 (`ltm.rs` build stage) | Fixed (commit "item 7 review fixes"): one sample after the build's checkpoint; a 10-s rerun records 10.2 MiB for the build stage (estimate: segment 6.2 + index writer 6.9 = 13.1 MiB without the delta) |
| 7 | agent code review | L2 (low) the reopen's `builds == 0` is read when `open` returns, before a handover rebuild could start, so it cannot fail (`ltm.rs` reopen) | Fixed: the harness asserts `verified_reps.3 == 0` (builds read after the verification); the field's doc says what the reopen figure measures |
| 7 | agent code review | L3 (low) the third reader's lookup checks completeness only for keys its first lookup returned | Not changed, decided by agent judgment (delegated 2026-11-13): an exact concurrent completeness check needs the digest's per-version key set at a snapshot, which the digest cannot give without a full pass per lookup; the verification (no writers) compares every value's key set exactly, and the forced range scans check completeness by key concurrently |
| 7 | agent code review | L4 (low) item 7's work-item row named no commits | Fixed: `eb1c276`, `b53ba67` |
| 7 | agent code review | L5 (low) an unneeded `clippy::cast_precision_loss` allow (`crash.rs`) | Fixed: removed |
| 7 | agent code review | L6 (low) the verification's index pass holds a value's row ids twice and its key column (≈ 35 MiB for `ver = 1`), beyond the spec's one-range estimate | Not changed, decided by agent judgment (delegated 2026-11-13): measured verification maximum 55.0 MiB against the 72 MiB estimate and the 160 MiB ceiling; the index API has no ranged lookup, and adding one only for the harness is out of scope; recorded here so item 9's runs read the verification figure with it |
| 8 | agent code review | L1 (low) criterion 5's forbidden reasons and the durable manifest's persisted entries were copied into four test files (`crash.rs`, `persisted_crash.rs`, `process_kill.rs`, `recovery_v2.rs`) | Fixed (commit "item 8 review fixes"): `rizzdb_txn::testing::CONTENT_FALLBACKS`, `content_fallbacks(report)` and `persisted_derived(vfs)`, used by all four |
| 8 | agent code review | L2 (low) the campaign never reached the `A + 1` path (`with_in_flight` 0 on seeds 1–10) | Not changed, decided by agent judgment (delegated 2026-11-13): criterion 5 asks for 20/20 per seed, not for both outcomes; the `A + 1` path with an LSM table and persisted representations is covered by the CI seed 332 (`crash_loop_recovers_every_time_with_lsm`, asserting `with_in_flight ≥ 1` and `recoveries_loading ≥ 1`) and deterministically by `checkpoint.rs`'s WAL-interleaving crash test; recorded in the notes |
| 8 | agent code review | L3 (low) `derived_files_checked`'s doc named only checkpoints and re-persists | Fixed: "after every checkpoint and every recovery" |
| 8 | agent code review | L4 (low) `check_derived` copies the simulated file system again after `durable_holds` did | Not changed, decided by agent judgment (delegated 2026-11-13): one extra copy per checkpoint and recovery (≤ 41 per seed), the campaign runs 49–78 s per seed; sharing the copy would couple the two checks' halt-budget handling |
| 8 | agent code review | L5 (low) the 13b test built an unused `Expected` | Fixed: compares the rows directly |
| 8 | agent code review | L6 (low) the rebuild-required crash case does not assert that the kind 4 install released the index's WAL | Not changed, decided by agent judgment (delegated 2026-11-13): criterion 4b (`a_disconnected_representation_releases_the_wal`) asserts it; criterion 5's case checks recovery after every crash point, which the release does not change |

## Retro

- **The estimate-before-implementation rule paid off.** Every measured criterion landed within
  its estimate except the 4× build stage, whose miss (the block cache's share, not the
  representations') was found in item 7 and explained in one rerun, without touching the
  design. Keep it; also estimate the *base* a stage starts from, not only its increment.
- **Harnesses deserve the same review as engine code.** Item 7's review found a vacuous
  assertion (builds read before any rebuild could start) and a missing sample; item 7's own
  first run measured a harness artifact (`Batch::rows` materializing 60 MiB). A harness change
  goes through the code review like any item, before its numbers are recorded.
- **Crash-loop rates are part of the test, not of the workload.** At the P0 checkpoint rate the
  LSM crash loop almost never reached a recovery with persisted representations (2 of 20); the
  criterion was satisfied vacuously. Each new crash-loop assertion should come with a counter
  that proves it fired (item 8 added `recoveries_loading`).
- **Restarts happen.** A container restart killed a measurement run mid-way; long runs now go
  through a detached script that writes every output to files, and the work continues from the
  files.
- Open items for Phase 17 and the joint review: the representation-paging move to P2 (Phase 15
  decision 1, recorded in the P1 plan), the verification's whole-value index read (item 7 L6),
  and the decisions logged in `docs/p1-decision-log.md` rows 1–9.
