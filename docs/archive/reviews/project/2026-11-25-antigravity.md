# RizzDB Whole-Project Independent Review (Post-P2 State — Antigravity)

- **Date:** 2026-11-25
- **Reviewer:** Antigravity (independent review agent; full codebase, docs, ADRs, RFC 0001, tests, CI, and benchmark infrastructure inspected directly)
- **Commit reviewed:** `d8db5f3` (post-P2 `main`, spanning P0 Phases 0–7c, P1 Phases 8–17, and P2 Phases 18–27)
- **Scope:** End-to-end assessment of RizzDB as a whole database project — vision vs. reality, full-stack architecture, code quality across all crates, embedded API ergonomics, verification/CI/benchmark infrastructure, documentation/ADR/RFC coherence, development process, and readiness for M6–M8 (SQL, server, replication, partitions, multi-modal indexes, distributed).

---

## 1. Executive Scorecard

RizzDB is an unusually disciplined experimental storage engine. Over P0–P2 (~25 days, 40 ADRs, ~158k LOC in `crates/` + 6.5k LOC in `tests/model`), it has built a crash-safe, lock-rank-checked, loom-verified, zero-`unsafe` MVCC LSM engine (row-primary and column-primary) with flat-combining group commit, ordered and multi-column/banded bitmap indexes, manifest edit logs, online backups, and single-thread analytical scans within 2.4–2.8× of DuckDB on 10–50 M rows.

At the same time, the codebase is at a **classic architectural inflection point** before P3 (query engine, SQL, server): three milestones of rapid feature iteration have created monoliths, stale documentation, a fragmented embedded API, and hardwired single-node assumptions that will become much more expensive to unwind once SQL and a network server sit on top.

| Dimension | Grade | Summary |
| --- | --- | --- |
| **Correctness & MVCC Core** | **A** | Strong SI/MVCC semantics, 3-watermark group commit, 10-rank lock hierarchy, zero `unsafe`/`.unwrap()`, 43 loom tests, reference oracle + `SimVfs` crash loops. |
| **Durability & Recovery** | **A−** | WAL v6 (`errseq`-safe sync, torn-group `synced_through`), Manifest v8 salted edit log + `EditUndo`, zero-listing `Checkpointer`, online backup. Held back by legacy format 1–5/1–7 archaeology and a couple of subtle races (`SpareMaker`, `checkpoint_wal_mark`). |
| **Storage Engine (LSM & Column v2)** | **B+** | Column Run Format v2 (`FusedCheck`, dense/clean groups, heap-charged cache) and ADR 0037 compaction are excellent. Held back by unbounded open FDs (`EMFILE`), `BlockCache` heap-alloc bug, monolithic `run.rs` (3,319 LOC), no LZ4/Zstd compression, and stub RLE. |
| **Indexing & Facets** | **B** | Ordered secondary indexes + exact disjunctive/banded bitmap facets deliver 69× facet speedup with 0 dirty inserts on unrelated writes. Held back by living inside `rizzdb-txn` (~7.9k prod LOC), 100% RAM residency for bitmaps, and a closed 2-variant `IndexKind` with no pluggable representation framework. |
| **Crate & Module Architecture** | **C+** | Clean acyclic DAG, but `rizzdb-txn` became a 47.5k-LOC whole-engine monolith, `EngineInner` is still a 48-field god object across 15 `impl` blocks, `rizzdb-column` is an obsolete 1,258-LOC shell, and `rizzdb-core` holds `query.rs`. |
| **Query Engine & SQL Readiness** | **C** | Prototype single-table rule planner/executor (as planned for P0–P2). Keep typed 8-lane `Kernel`, 3-path facets, and differential suite; rebuild planner/operators from scratch for P3. |
| **Embedded Public API Ergonomics** | **C−** | No facade crate (`rizzdb-embedded`); 4 internal crates required to run a query; footgun `EngineConfig::default()` (`executor: None`); no fallible `Engine::close()`; Unix-only `StdVfs`; ~50 `#[doc(hidden)]` hooks and `Engine: Deref<Target = EngineInner>`. |
| **Testing, CI & Bench Infra** | **B** | Verification *methodology* is A+; execution has clear gaps: CI rebuilds 3× on every `docs/` push, zero nightly/release-checked CI, `history.rs` bloat (3,196 LOC), specific loom blind spots (`Backup`/`FileHold`, `BlockCache`, `BuildJob`, `revoke_horizon_holder`), and thread-safety/silent-failure bugs in the GCP gateway/startup script. |
| **Docs, RFC, ADRs & Process** | **C+** | Exceptional experimental rigor (pre-registered gates, counter gates, mutation checks, GCP prediction model), undermined by massive `README.md` / `RFC 0001` / ADR drift, 4,000-line specs, 8.8 MB of raw dumps in git, and a silently skipped `ultra` review on `27a/2`. |

---

## 2. Strategic Thesis Check: Vision vs. Reality

### 2.1 What RizzDB Has Proven
1. **Universal MVCC + snapshot equivalence across access paths works end-to-end:** row scans, column scans, ordered secondary indexes, and multi-column/banded bitmap indexes all agree with an independent MVCC oracle across randomized histories and crash recoveries.
2. **An LSM engine can serve competitive single-node HTAP:** on honest local NVMe (`c3-standard-4-lssd`), the e-shop benchmark moved from 36 → **1,341 commits/s** (37×), half-load checkout p99 from 884 → **4.51 ms** (196×), filtered facet p99 from 1,015 → **14.64 ms** (69×), equal-work write amplification from 58.4× → **4.16×**, and 10–50 M single-thread analytical aggregates from 53–60× → **2.37–2.84× DuckDB**.
3. **Simulation-first engineering pays off:** `Vfs` / `Clock` / `Executor` seams + `SimVfs` + `tests/model` + `loom` + `scripts/check-disallowed.sh` allowed radical structural rewrites (group commit, composite keys, Column Format v2, retiring projections, manifest edit logs) with zero correctness regressions.

### 2.2 The Silent Pivot in the Core Thesis
`README.md` still frames RizzDB around **multi-representation tables** where a single table simultaneously maintains row pages, column segments + deltas, and indexes (`README.md:24-26, 158-178`). In reality, **ADR 0035 (Phase 25b) retired resident column projections**:
- Today, each table chooses **one** authoritative layout at creation — either **row-primary LSM** or **column-primary LSM** (no conversion between them, no dual row+column copy of the same table) — plus ordered LSM secondary indexes and resident bitmap facet indexes.
- **This is arguably a better, cleaner architecture** (far lower write amplification and memory footprint), **but the project has not updated its public narrative (`README.md`) to own the pivot.**

### 2.3 What Remains Unproven (and High Risk for M6–M8)
- **Multi-table relational queries, joins, SQL semantics, and cost-based optimization (M6–M7).**
- **Real multi-tenant / long-running server operation (M7):** open-FD limits, resident bitmap memory bounds, blocking sync I/O vs. async network server, and background thread scaling.
- **Multi-modal search vision (`README.md:15, 205-235`):** JSON path queries, full-text inverted indexes, approximate vector search (HNSW) with exact MVCC visibility, and versioned extensions do not exist even as trait skeletons.
- **Multi-node / distributed execution (M8):** replication, partitioning, non-contiguous timestamps, and shard-fenced 2PC are structurally at odds with several P0–P2 single-node shortcuts.

---

## 3. Codebase & Architecture Health (All Crates)

### 3.1 Workspace Map (`crates/` + `tests/model`)

| Crate | `src/` LOC | Prod LOC | Inline Test/Loom | External `tests/` | Core Health Issue |
| --- | ---: | ---: | ---: | ---: | --- |
| `rizzdb-core` | 7,789 | ~4,687 | ~3,102 | — | Holds `query.rs` (899 prod LOC); `DataType::Decimal` OOB panic; expensive `NULL` pushes |
| `rizzdb-log` | 24,339 | ~13,251 | ~11,088 | ~1,555 | Legacy format 1–5/1–7 archaeology; monolithic `manifest.rs` (1,777 prod); dead `Vfs::local_dir()` |
| `rizzdb-column` | 2,305 | ~1,258 (+221 oracle) | ~826 | — | Obsolete crate & misnomer; dead `Chunk.shadows` code still runs in `DeltaWriter::push` |
| `rizzdb-lsm` | 12,733 | ~10,845 | ~1,888 | ~6,566 | Monolithic `run.rs` (3,319 prod); `BlockCache::shard` heap alloc; unbounded FDs; no LZ4/Zstd |
| `rizzdb-txn` | **47,469** | **~32,800** | **~14,670** | **~28,137** | **Whole-engine monolith:** LSM authority/colscan (~6.5k prod) + index/facets (~7.9k prod) + 48-field `EngineInner` |
| `rizzdb-query` | 4,309 | ~3,315 | ~994 | ~4,443 | Leaky `Reader` (22 methods using `rizzdb-txn` types); mid-file `mod tests` in `kernels.rs` |
| `rizzdb-bench` | 14,799 | ~14,461 | ~338 | ~2,383 | 19 hand-parsed CLI subcommands mixing crash/correctness harnesses with benchmarks |
| `tests/model` | 6,509 | — | — | 6,509 | `history.rs` (3,196 LOC) overloaded with 17 flags & 38 table-specific `Op`s; `insert_as` bug |

### 3.2 Structural Architectural Debt
1. **`rizzdb-txn` absorbed two entire layers:**
   - **~6,500 prod LOC of LSM/column-scan code:** `crates/rizzdb-txn/src/lsm.rs` (4,011 prod LOC; `LsmAuthority` has 36 fields, 12 mutexes, and a 1,776-line `impl` block), `lsm/colscan.rs` (1,591 prod LOC with **zero transaction dependencies** — belongs in `rizzdb-lsm`), and `lsm/colscan/merge_all.rs` (557 prod LOC of a **test oracle compiled into production**).
   - **~7,900 prod LOC of indexing & facets:** `index.rs` (5,758 LOC = ~2,740 prod mixing 6 responsibilities + ~3,018 inline test/loom), `index_file.rs`, `facets.rs`, `pbitmap.rs`, `pmap.rs`, `synchronous.rs`, `handover.rs`, `build.rs`, `ordered.rs`. Because of this, `rizzdb-txn` directly depends on `roaring`, and `rizzdb-query` must import concrete `rizzdb-txn` types (`IndexKeep`, `BitmapScan`, `FacetRequest`, `FacetCounts`, `Estimate`, `IndexColumn`).
2. **`EngineInner` is still a god object (`crates/rizzdb-txn/src/lib.rs:389-515`):** Phase 19 split `lib.rs` (4,116 → 1,062 LOC), but left **48 flat fields** (including 5 test-only hook mutexes) accessible across **15 `impl EngineInner` blocks in 14 files**.
3. **`rizzdb-column` is an obsolete shell:** After ADR 0035 deleted projections, it holds only the row-tree memtable (~1,258 real prod LOC) while the other memtable (`keylog.rs`) already lives in `rizzdb-lsm` and imports `Arena`/`SetOnce` back from `rizzdb-column`.
4. **Post-Phase 25b trait bloat & leftover downcasts:**
   - `ApplySink` (`crates/rizzdb-txn/src/table.rs:379-440`) picked up 8 ordered-index methods including overlapping `index_backfilled`/`index_is_backfilled` vs. `set_index_complete`/`index_complete`.
   - `TableStorage` (25 methods) and `LsmProbe` (10 methods) have only one implementation (`LsmAuthority`).
   - `SyncWriter::as_any_mut` (`crates/rizzdb-txn/src/synchronous.rs:63`, `index.rs:2072, 2081, 2278`) still downcasts to `IndexWriter` even though `IndexWriter` is the sole remaining implementation.
5. **Production binaries carry test/bench instrumentation:** `MergeAllScan` (557 LOC), `pub mod testing` in `rizzdb-log` and `rizzdb-txn`, `pub mod oracle` in `rizzdb-column`, and unconditional `thread_local!` hot-path counters (`ROWS_MATERIALIZED` at `rizzdb-lsm/src/run.rs:1576`, `FETCHED` at `rizzdb-query/src/exec.rs:100`, `GROUP_KEY_VALUES`/`KERNEL_ROWS` at `rizzdb-query/src/kernels.rs:320-343`).

### 3.3 Concrete Bugs, Races, and Hot-Path Issues Found Directly in Code

| Severity | Location | Issue |
| --- | --- | --- |
| **Bug (Panic)** | `crates/rizzdb-core/src/types.rs:49-54` | `DataType::Decimal { precision: u8, scale: u8 }` exposes public fields bypassing `DataType::decimal()`; `precision > 18` causes an **OOB panic** on `POW10[precision as usize]` (`:31, 460, 520, 639`). |
| **Bug (Panic)** | `crates/rizzdb-core/src/schema.rs:474-481` | `pub fn IndexDef::bitmap_positions()` panics if called on an ordered index. |
| **Bug (Race)** | `crates/rizzdb-log/src/wal.rs:1484-1486` | `SpareMaker::make` does non-atomic `load() > 0` then `fetch_sub(1)` on `spare_skip`; concurrent callers seeing `1` wrap to `u64::MAX`, permanently disabling WAL preallocation. |
| **Bug (Race)** | `crates/rizzdb-txn/src/storage.rs:599-614` | `checkpoint_step` loads `checkpoint_wal_mark` before acquiring `checkpoint_run`; on error after a concurrent explicit checkpoint, line 614 overwrites `checkpoint_wal_mark` backwards. |
| **Bug (Model)** | `tests/model/src/model.rs:749-763` | `ModelTxn::insert_as` omits `self.unique_check(...)` (unlike `insert()`), silently skipping unique-index validation on concurrent history replays. |
| **Perf (Hot)** | `crates/rizzdb-lsm/src/cache.rs:232-236` | `BlockCache::shard` heap-allocates a `Vec<u8>` (`[...].concat()`) on **every** `get`/`peek`/`insert`/`evict` instead of using a stack `[u8; 16]`. Also 16 fixed shards silently skip caching chunks > `capacity / 16` (`:321`). |
| **Perf (Hot)** | `crates/rizzdb-core/src/batch.rs:238, 248-250` | `Column::push` allocates `Arc::from("")` on every `Text` `NULL` and runs a **full `serde_json` parse** (`Json::parse("null")`) on every `Json` `NULL`. |
| **Perf (Hot)** | `crates/rizzdb-txn/src/lsm/colscan.rs:1515-1559, 1376-1377` | `LsmColumnScan::next_chunk` allocates `heads` and `holders` `Vec`s on every merge iteration (`sources.len() <= 21`), and `slice()` allocates `puts`/`positions` `Vec`s for contiguous ranges `p..q` on the bulk fast path. |
| **Perf (Hot)** | `crates/rizzdb-column/src/log.rs:567-577` | Dead projection code (`Chunk.shadows`, `shadows_open`, `shadow_prefix`) still runs on every `DeltaWriter::push` and clones `shadow_prefix` at every chunk boundary despite zero production callers. |
| **Perf (Hot)** | `crates/rizzdb-txn/src/txn.rs:1564-1579` | `Durability::Async` commits release the commit mutex in `sequence()` without calling `publish_ready`, then immediately re-acquire it in `await_visible` (2 mutex round trips instead of 1). |
| **Perf / Liveness** | `crates/rizzdb-txn/src/conflict.rs:16-18` | `ConflictTable::prune_budget` (`batch.max(writes * 2)`) ignores Phase 23 unique secondary index entries (`taken` + `freed`). |
| **Scalability** | `crates/rizzdb-txn/src/executor.rs:58-148` | `ThreadExecutor` spawns **one OS thread per table/index/task**, each sleeping 1 ms in an idle poll loop (1,000 wakeups/s per idle object), and never prunes stopped `Joinable`s from `self.threads` until `shutdown()`. |
| **Perf (Write)** | `crates/rizzdb-lsm/src/encoding.rs:1435-1496` | `candidates()` eagerly materializes every admissible encoding (including full dictionary sorting and `Vec<Value>` cloning on high-cardinality text/JSON) just to discard losing buffers. |
| **Tail Diagnosis** | `docs/experiments/raw/p27-p2-1/eshop-{half-,}nvme.txt` | The "unexplained" 184 ms half-load checkout tail — plus an unreported **2.35–2.45 s** closed-loop tail — isolates in service time exclusively to `checkout` (184.6 ms) and `price_stock` (173.8 ms), the two writers of `products`, because `eshop` runs without an `Executor` or WAL preallocation (synchronous inline help-flushes + WAL rollovers causing head-of-line delay on paced clients). |

---

## 4. Embedded Library Public API Ergonomics

Trying to embed RizzDB today as an external Rust user exposes major usability friction:

1. **No facade crate (`rizzdb` / `rizzdb-embedded`):** Callers must depend directly on 4 internal crates (`rizzdb-core`, `rizzdb-log`, `rizzdb-txn`, `rizzdb-query`) and manually assemble `Arc<StdVfs>` + `ThreadExecutor` + `EngineConfig`.
2. **Footgun defaults:** `EngineConfig::default()` (`crates/rizzdb-txn/src/config.rs:230`) sets `executor: None` — zero background flushing, compaction, GC, index builds, WAL preallocation, or checkpointing, guaranteeing eventual `WriteStalled`.
3. **Awkward storage selection:** `TableDefInput` (`crates/rizzdb-core/src/schema.rs:362-369`) has no `storage: TableStorage` field; callers must pre-register column-primary table names in `EngineConfig::column_primary_tables` before opening the engine.
4. **Unix-only real storage:** `StdVfs` (`crates/rizzdb-log/src/vfs.rs:281`) is `#[cfg(unix)]`-only.
5. **Leaked internals:** `Engine: Deref<Target = EngineInner>` exposes ~70+ methods mixing user API, low-level LSM controls, manifest internals, and ~50 `#[doc(hidden)]` test hooks; `rizzdb-log` and `rizzdb-txn` expose internal and `testing` modules unconditionally.
6. **Missing basic DB primitives:**
   - **No fallible `Engine::close(self) -> Result<()>`:** closing runs only in `Drop for Engine`, silently discarding `seal_wal()` errors (`lib.rs:809`) and abandoning multi-step compactions.
   - **Incomplete `Session` (diverges from Accepted ADR 0039):** `Session` (`accessors.rs:338-383`) omits `read_at(ts)` and `sync()`, and `CloseState::sealed` does not exist.
   - **No savepoints (`savepoint` / `rollback_to`):** `Txn` mutates `writes`/`own_keys`/`indexes` in place with no undo log.
   - **Missing DDL:** no `drop_table`, `truncate_table`, `rename_table`, or storage conversion.
   - **Positional `Row` construction:** callers must supply exact slot-ordered `Vec<Value>`, including `Value::Null` placeholders for **dropped** columns (`schema.rs:305-331`).
   - **No unified observability:** no `tracing`/`metrics`; telemetry is split across ~15 ad-hoc getters (including thread-local `capture_scan_stats`).

---

## 5. Verification, Testing, CI & Benchmark Infrastructure

### 5.1 What Is World-Class
- **Reference MVCC oracle (`tests/model`)** checking SI conflict precedence, schema evolution, composite keys, ordered/unique indexes, banded facets, and 3-valued query evaluation.
- **Deterministic `SimVfs`** with 64 KiB CoW pages, 512 B torn writes, and crash-at-every-operation loops.
- **43 loom models** (35 positive + 8 `#[should_panic]` must-fail twins) across `rizzdb-txn`, `rizzdb-column`, and `rizzdb-lsm`.
- **Self-verifying mechanical lints** in `scripts/check-disallowed.sh` + workspace `unsafe_code = "deny"`, `unwrap_used = "deny"`.

### 5.2 Concrete Gaps & Risks
1. **CI inefficiencies and blind spots (`.github/workflows/ci.yml`):**
   - Triggers 3 full workspace builds (`check`, `lsm-tiny`, `storage-column`) on **every** push to `main`, including pure `docs/` commits (no `paths-ignore`, no `concurrency: cancel-in-progress`), explaining exhausted GitHub Actions minutes.
   - `lsm-tiny` and `storage-column` recompile and re-run all 8 crates (5 of which ignore those env vars) and never test `RIZZDB_LSM_TINY=1` + `RIZZDB_STORAGE=column` together.
   - **Zero `release-checked` or nightly randomized/crash-campaign CI job** (promised in `docs/prototype-plan.md:168`); all large crash campaigns are manual.
   - `AGENTS.md` DoD omits `RIZZDB_STORAGE=column`; `docs/development-process.md:121` omits 6 of the 9 DoD commands.
   - Loom CI filter (`-p rizzdb-txn -p rizzdb-column -p rizzdb-lsm --lib loom`) silently skips any future loom test placed in `rizzdb-log` or named without `loom`.
   - `scripts/check-disallowed.sh:31-51` (`.values()[` slot rule) has no self-test fixture.
   - Zero CI linting/testing for `scripts/bench/gateway/main.py` or `scripts/bench/gce-startup.sh`.
2. **High-risk concurrent protocols WITHOUT loom coverage:**
   - `Backup` + `FileHold` vs. `Checkpointer::cleanup` vs. `Close` (`rizzdb-log` is not compiled under loom).
   - `RepShared::covered_or_wait` / `RepControl::changed` (uses raw `std::sync` condvar).
   - `SnapshotRegistry::revoke_horizon_holder`, `pin_at`, and `SnapshotPin::drop` races.
   - Real `BuildJob` online index build (`build.rs:706-762` is a 30-line toy mock).
   - `BlockCache` + lazy `Block::grown` (`Ordering::Relaxed` at `run.rs:1560, 1665`) + `OnceLock`.
   - `CloseState` nested re-entrancy (`GATE_DEPTH`) and `Engine::sync` vs. `seal_on_close`.
   - `ConflictTable` multi-commit incremental pruning with `KeySpace::Index`; `DurabilityLeader` panic-unwind (`LeaderGuard`); `ThreadExecutor` shutdown / dead-task failover; merged-run installs.
3. **`tests/model/` debt before P3:**
   - `history.rs` (3,196 LOC) has 17 config flags, 3 hardcoded tables, 38 table-specific `Op` variants, and a 34-method `HistoryTarget` trait; `UpdateColumns` is disabled whenever `ddl_ratio > 0.0` (`history.rs:1036`).
   - `tests/model/tests/history.rs` (independent shadow) is frozen at Phase 0 (29/38 ops `unreachable!()`).
   - `Model` does not model async-durability watermarks, crashes/recovery, GC/pin expiry, backup/close, online build windows, or multi-table joins.
4. **GCP Benchmark Harness (`scripts/bench/gateway/main.py` & `gce-startup.sh`) bugs & risks:**
   - **Thread-safety bug:** `gateway/main.py:40, 42, 73-83` shares unsynchronized `AuthorizedSession` (`requests.Session`) and `_key` dict across 8 Gunicorn threads, with **zero HTTP timeouts** on GCP API calls (can stall `_launch_lock` for 120 s).
   - **Silent failure swallowing:** `gce-startup.sh:350, 398-439, 460-465` ignores `duckdb_side` and `fio_disk` failures (broken DuckDB still exits `status=ok`; failed `fio` silently disables the Phase 10 disk gate), suppresses `upload()` errors right before deleting the VM, and has an async `tee` race that can truncate `run.log`.
   - **Security & reproducibility:** unpinned `debian-12` image family (caused Phase 22 kernel drift); Project Editor SA executing arbitrary commit's `gce-startup.sh` as `root`; unverified `curl | sh` rustup and unverified DuckDB SHA-256; `$GH` token passed in `git clone` argv (`main.py:65`) and left in `.git/config` on fallback (`gce-startup.sh:495`); 15 accumulated phase-specific `suite_*` functions.

---

## 6. Documentation, RFC, ADR & Process Health

1. **`README.md` is internally contradictory:** Line 5 ("design / pre-prototype, not a working database") and line 366 ("next step is to turn core invariants into RFC") contradict lines 299–320 (P0, P1, P2 complete, M1–M5 checked, P3 drafted). It still shows `RowId { partition_id, sequence }`, retired column projections (`:158-178`), 4 non-existent crates (`rizzdb-storage`, `rizzdb-row`, `rizzdb-index`, `rizzdb-embedded`), and lists all 10 Open Design Questions as unanswered when 7 of 10 are resolved.
2. **`docs/archive/rfcs/0001-storage-engine.md` is obsolete without a warning banner:** Frozen at pre-P1 (2026-11-02); specifies WAL v2 (now v6), Manifest v2 (now v8 edit log), single-mutex sync commit (now 3-watermark group commit), monolithic `Authority` (now 4 narrow traits), and segment-based column-primary + projections (now Column Run Format v2 + retired projections).
3. **ADR lifecycle drift:** Only 2 of 40 ADRs (`0001`, `0007`) are marked `Superseded`. At least **13 `Accepted` ADRs** (`0002`, `0003`, `0004`, `0006`, `0008`, `0010`, `0012`, `0013`, `0014`, `0015`, `0016`/`0022`/`0030`, `0018`, **`0039`**) are contradicted or silently amended on core decisions — including **ADR 0039**, which promises `Session::read_at`, `Session::sync`, and `CloseState::sealed` that were cut before landing in Phase 26b.
4. **Process friction from P2 (see also `docs/archive/reviews/p2/2026-11-25-antigravity.md`):**
   - Spec bloat up to 3,997 lines (Phase 25, 4 review rounds) and 2,400 lines (Phase 26, 3 rounds), half of which are chronological `Implementation notes`.
   - Mandatory `ultra` code review skipped on `27a/2` (`0766432`, `FusedCheck` trust boundary).
   - LOC cut rules counted test lines alongside production lines, penalizing thorough testing by cutting production features (RLE, hard-linked backups).
   - 50-consecutive-workspace-runs rule burned ~10 hours per series.
   - `docs/experiments/raw/` added **1,127 files / 240,968 lines / 8.78 MB** to `main` (53% of all lines, 75% of all files in the repo).

---

## 7. Architectural Readiness for M6–M8

### Ready Foundations
- Narrow table-storage traits (`TableReader`, `ApplySink`, `DurableComponent`, `Gc`), Column Run Format v2, single `PhysicalType` dispatch, O(1) `ConflictTable` + two GC horizons, 3-watermark group commit, Manifest v8 edit log, and online backup (bootstrap seed for replication).

### Major Friction Points Ahead
1. **Sync blocking engine vs. async PostgreSQL wire server (M7):**
   - `Vfs`, `EngineInner`, `DurabilityLeader`, and `ThreadExecutor` are strictly OS-thread-blocking with `thread_local!` guards (`GATE_DEPTH`, `SECTION`, `HELD`). Calling engine operations directly on `tokio` workers will starve the runtime or corrupt thread-local state across task migrations.
   - `BatchStream<'t>` (`crates/rizzdb-txn/src/batch_stream.rs:40-48`) borrows `&'t Txn<'t>`, `&'t TableDef`, and `&'t ValueRange`, so a server cannot stream rows across PG `Portal` / `Execute(max_rows)` frames without an owned streaming cursor.
2. **Query engine & SQL gaps (M6–M7):**
   - `rizzdb_core::query::Query` is a flat single-table struct (no relational IR, joins, subqueries, expressions, `HAVING`, `DISTINCT`, `OFFSET`, casts, or table statistics for cost-based optimization).
   - Non-aggregate execution materializes all rows in memory (`Acc::Many`), has no top-N heap or spill-to-disk, and is strictly single-threaded (`TableReader::scan` has no range-splitting / morsel API).
   - Missing practical SQL/PG types: `Bytea`, `Int32`/`Int16`, `Decimal(>18 digits / i128)`, `Timestamptz`, `Interval`, `Uuid`, `Array`.
3. **Long-running server resource limits (M7):**
   - 1 open FD per LSM run (`EMFILE` at 50 M lines).
   - 100% RAM-resident bitmap indexes outside `memory_budget`.
   - 1 OS thread per table/index polling every 1 ms in `ThreadExecutor`.
   - Unbounded in-memory `Txn` write sets (until 16 MiB WAL cap) and O(DDL) `CatalogHistory` deep copies.
4. **Hardwired single-node assumptions vs. replication, partitions & distributed (M8):**
   - Dense contiguous `Timestamp(u64)` (`commit_ts == prev + 1`) and a single global `CommitSection` mutex are load-bearing across WAL recovery, publication, and subscriptions — directly conflicting with multi-shard HLC/Raft commits.
   - `PartitionId` was deleted from `RowId` and all on-disk formats (ADR 0025); re-introducing partitions (Phase 36) will require either per-partition `Table` routing (breaking cross-partition `RowId`/unique assumptions) or another breaking format generation.
   - `rizzdb-log` lacks replication LSN/epoch, follower apply mode, and WAL-backed streaming subscriptions (`Subscription` disconnects slow consumers).
   - `IndexKind` is a closed 2-variant enum (`Bitmap`, `Ordered`), `Value::Json` is opaque text, and there is no unified `DataRepresentation` / capability / extension framework for JSON, FTS, or HNSW vector indexes.

---

## 8. Prioritized Action Plan (Before and During P3)

### Immediate (Close P2 cleanly & stop the bleeding)
1. **Run retroactive `ultra` code review on `27a/2` (`0766432`)** (389 lines on `FusedCheck` trust boundary).
2. **Fix CI & stop git bloat:** add `paths-ignore: ['docs/**']` + `concurrency` to `.github/workflows/ci.yml`, scope `lsm-tiny`/`storage-column` to crates that read them (or build once with `nextest archive`), add `RIZZDB_STORAGE=column` to `AGENTS.md`, and stop committing `docs/experiments/raw/` to git (GCS + `run-manifest.json` only).
3. **Refresh top-level truth docs:** update `README.md` (own the ADR 0035 thesis pivot, fix `RowId`, workspace tree, milestones, and resolved open questions), add a `Historical / Superseded by P1–P2 ADRs` banner to `docs/archive/rfcs/0001-storage-engine.md`, mark superseded ADRs (`0003`, `0013`, `0018`, etc.) and reconcile **ADR 0039** with actual `Session` methods.
4. **Update `docs/development-process.md`:** cap spec size (~800 lines + separate execution log) and spec review rounds (max 2); codify batched code reviews with zero silent skips; separate prod vs. test LOC in cut rules; replace the 10 h 50-run rule; tighten delegation stop-and-ask triggers.

### Pre-Query-Engine Foundation (Expand Phase 29 before Phase 30)
5. **Fix the concrete bugs & hot-path allocations listed in §3.3:** `DataType::Decimal` newtype, `Column::push` static NULL singletons, `BlockCache::shard` `[u8; 16]`, `SpareMaker` `fetch_update`, `checkpoint_wal_mark` race, `Durability::Async` single-lock publish, `ConflictTable::prune_budget`, `ModelTxn::insert_as` unique check, and explicit `Engine::close(self) -> Result<()>` + `Session::read_at`/`sync`.
6. **Realign crate boundaries:**
   - Fold `rizzdb-column` into `rizzdb-lsm` and delete dead `Chunk.shadows` code.
   - Move `lsm/colscan.rs` into `rizzdb-lsm` (fix per-iter `Vec` allocs; gate `merge_all.rs` under test/testing).
   - Extract `rizzdb-index` from `rizzdb-txn` (removing `roaring` from `rizzdb-txn` and breaking `rizzdb-query`'s concrete `rizzdb-txn` coupling).
   - Encapsulate `EngineInner`'s 48 fields into sub-structs, split `run.rs` / `lsm.rs` / `index.rs`, and replace `ThreadExecutor`'s 1-thread-per-task 1 ms poll with a shared wakeup-driven worker pool.
   - Introduce a clean **`rizzdb` / `rizzdb-embedded` facade crate** (hiding `EngineInner` internals and gating `testing` hooks behind a feature flag).
7. **Harden the GCP harness & test infrastructure:** fix `gateway/main.py` thread safety + HTTP timeouts + pin `debian-12` image; fail loudly in `gce-startup.sh` on `duckdb_side`/`fio_disk`/`upload` errors and verify DuckDB SHA-256; add loom models for `Backup`/`FileHold` and `BlockCache`; split `tests/model/src/history.rs` before adding joins/SQL.

### Reshape P3 Scope (`docs/p3-plan.md`)
8. **Split P3 into P3 and P4:** Keep **P3** focused on **bounds + crate cleanup + embedded facade + vectorized query engine + hash join + SQL + server/PG wire** (Phases 28–34, including owned streaming cursors and blocking-pool mediation for `tokio`), and move **replication (35) and partitions (36) to P4** — designing replication LSNs and partition identity cleanly as a dedicated distributed-readiness milestone rather than bolting them onto a 10-phase P3.
