# Production Readiness Rubric & Deterministic Subsystem Health

This document defines how RizzDB partitions its core codebase into disjoint architectural
subsystems (excluding [`experimental/`](../experimental/), `rizzdb-bench`, and `rizzdb-demo-shop`),
measures deterministic structural health via `cargo xtask health`
([`tools/xtask/src/health.rs`](../tools/xtask/src/health.rs)), and evaluates production readiness
using a calibrated 1–10 Behaviorally Anchored Rating Scale (BARS).

Per [`docs/development-process.md`](development-process.md#structural--production-readiness-metrics),
**no new feature milestones are activated while existing core subsystems remain below v1 production
readiness (`Readiness < 7.0`)**, and this scorecard is **mandatorily updated at every milestone
review / close** alongside a `before → after` delta in the milestone's `## Retrospective`.

---

## 1. Two-Score Model: Weakest-Link Gate (`Readiness`) vs. Engineering Quality (`Health`)

A weighted average hides fatal defects: a subsystem with 9/10 throughput and 9/10 code clarity but
3/10 resource bounds (an OOM bomb on a 1 KB query) is **not** 7.5/10 production-ready. Every
subsystem therefore carries **three distinct numbers**:

1. **`Readiness` (`min` of Gate Dimensions 1–4, 1–10):** Bounded by the weakest safety/correctness
   dimension. Any open structural P0/P1 defect caps `Readiness` below `7`.
2. **`Health` (`avg` of Engineering Dimensions 5–8, 1–10):** Captures code simplicity, DRY-ness,
   efficiency, and operability.
3. **`Det-Struct` (0.0–10.0, 100% automated):** Computed deterministically by
   `cargo xtask health` over `proc-macro2` Rust tokens from modularity, 60-token shingle clone
   rate, static panic density, and file-verified oracle coverage.

### Mechanical Action Matrix

| `Readiness` (`min` 1–4) | `Health` (`avg` 5–8) | Decision |
| :---: | :---: | :--- |
| `< 7` | `< 6` | **Delete & Rewrite** — recurring bugs stem from broken structure or copy-pasted state machines |
| `< 7` | `>= 6` | **Targeted Hardening** — sound architecture missing specific guards, bounds, or concurrency fixes |
| `>= 7` | `< 6` | **Refactor / Split Later** — production-safe today, high maintenance drag (monoliths, long functions) |
| `>= 7` | `>= 7` | **Keep** — solid core asset |

---

## 2. Eight Evaluation Dimensions

### Gate Dimensions (`Readiness = min`)

1. **Correctness & Invariant Enforcement** — Are invariants enforced by types, single entry gates,
   and RAII guards, or by caller discipline across parallel call sites?
2. **Robustness & Failure Modes** — Behavior under crashes, torn I/O, `ENOSPC`, partial failures,
   hostile wire/SQL inputs, engine poisoning, cooperative cancellation, and unwind/panics.
3. **Resource Bounds & Predictability** — Strict adherence to `MemoryManager` / `QueryMemoryPool`,
   bounded open file descriptors (`RunFiles` / FD pools), spill completeness, and absence of
   super-linear / exponential CPU or RAM traps.
4. **Verification & Oracle Strength** — Whether automated oracles (`SimVfs`, `ENOSPC` fault
   injection, `Loom`/`Shuttle`, property/metamorphic tests, PG19/reference differentials, fuzzing,
   spill/LTM 32× RAM) systematically catch entire bug classes without major blind spots.

### Engineering Dimensions (`Health = avg`)

5. **Simplicity & Code Elegance** — Conceptual clarity, small cohesive modules and functions,
   explicit state machines, minimal ad-hoc special cases.
6. **DRY-ness & Single Source of Truth** — Absence of duplicated state machines, split-brain type
   representations, or divergent implementations across crates and storage engines.
7. **Efficiency & Scalability** — Algorithmic complexity, latency/throughput against reference
   databases, lock contention/sharding, vectorized/zero-copy execution.
8. **Operability & Lifecycle** — Observability/metrics, graceful shutdown, online `VERIFY`/scrub,
   actionable error diagnostics, and clean format evolution hooks.

---

## 3. Calibrated 1–10 BARS Anchors

Every score is anchored against falsifiable engineering criteria (calibrated against mature
reference engines such as SQLite, Pebble, DuckDB, PostgreSQL, and FoundationDB/TigerBeetle):

- **1–3 (Prototype / Unsafe):** Known silent data-corruption class, trivial OOM/DoS on small input,
  uncontained crash/race, or multi-way copy-pasted state machine that has already diverged under
  faults. Tests cover happy paths only.
- **4–5 (Functional Beta):** Passes normal functional tests, but relies on caller discipline rather
  than types; has known memory/FD/cancel/spill bypasses or >2,000–3,000 LOC monoliths with heavy
  duplication; major oracle blind spots miss fault or concurrency classes.
- **6 (Hardening In Progress):** Sound high-level structure with a small number of known bounded
  defects or localized scalability bottlenecks; no uncontained structural sprawl.
- **7 (Production-Ready v1 Baseline):** Zero known structural P0/P1 defects in correctness, crash
  safety, or resource bounds; RAM/FD/cancel caps enforced end-to-end; clean module boundaries;
  automated oracles cover all primary failure classes.
- **8–9 (Best-in-Class Reference Quality):** Minimal, elegant single-source-of-truth design; API
  misuse prevented by types/RAII; near-zero non-trivial duplication; deterministic simulation +
  concurrency/differential/fuzz oracles with no blind spots; competitive performance.
- **10 (Battle-Tested Gold Standard):** Years of hostile production exposure, exhaustive
  deterministic simulation or formal/MC-DC coverage, crystal-clear minimalism. For active
  pre-1.0 development, **8–9** is the realistic engineering target.

---

## 4. Deterministic Structural Telemetry (`cargo xtask health`)

Run anytime to reproduce exact structural metrics across all 12 core crates (13 disjoint
subsystems; 100% file coverage enforced on every push by `cargo xtask health --check-coverage` in
`scripts/check-closeout.py --pre-push` and `.github/workflows/ci.yml`):

```bash
cargo xtask health                      # full markdown report + oracle matrix + top clone pairs
cargo xtask health --subsystem seg-orch # drill into one subsystem's largest files & functions
cargo xtask health --json               # machine-readable JSON for milestone before -> after diffs
cargo xtask health --check-coverage     # fast push gate: 0 unassigned files & 0 stale oracle paths
```

### `Det-Struct` Formula (0.0–10.0, transparent & scale-invariant)

Starting from `10.0`, subtract bounded penalties:

1. **File modularity (max `-2.5`):** `-2.0 * big_file_loc_share` (fraction of subsystem production
   LOC in files `> 1,500` LOC), plus `-0.5` if `max_file_loc > 3,000`.
2. **Function size distribution (max `-2.0`):** `-min(1.5, 0.02 * max(0, p95_fn_loc - 60))`, plus
   `-0.5` if `> 8%` of production functions exceed `100` LOC.
3. **DRY-ness (max `-3.0`):** `-min(3.0, 0.08 * max(0, (dup_intra + 0.5 * dup_cross) - 3.0))`
   measured via 60-token normalized sliding shingles over `proc-macro2` tokens (stripping comments,
   `#[doc = ...]`, string bodies, inline `#[cfg(test|loom|shuttle)]` modules, and `use ...;`
   import blocks).
4. **Static panic surface (max `-1.0`):** `-min(1.0, 0.18 * log2(1 + panics_per_10k_prod_loc))`
   counting production `.unwrap(`, `.expect(`, `panic!(`, `todo!(`, `unimplemented!(`.
5. **Oracle blind spots (max `-1.5`):** `-min(1.5, 0.50 * oracle_gaps)` for applicable oracle
   columns still missing automated coverage.

---

## 5. Current Subsystem Scorecard (Measured Baseline)

Measured via `cargo xtask health` across all 260 core production files (`192,480` prod LOC):

| Subsystem | Prod LOC | Files (>1.5k) | fn p95 (>100) | Dup intra/cross | Oracle gaps | `Det-Struct` | BARS `Readiness` | BARS `Health` | Verdict |
| --- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `sync` Sync & Concurrency | 942 | 6 (0) | 22 (0) | 7.3% / 8.2% | 0 | **8.4** | **9.0** | **9.0** | **Keep** |
| `log` Log, WAL, Manifest & VFS | 15,372 | 21 (2) | 63 (18) | 13.0% / 2.0% | 0 | **7.4** | **8.5** | **8.0** | **Keep** |
| `storage` LSM & Columnar Storage | 36,043 | 65 (5) | 75 (41) | 18.7% / 1.7% | 0 | **6.8** | **8.0** | **7.8** | **Keep** (+ `IndexSpillFile` CRC) |
| `index-fmt` Index Formats & Evaluators | 14,363 | 20 (3) | 95 (22) | 25.9% / 2.1% | 0 | **5.3** | **7.5** | **6.5** | **Keep** (+ share `.seg` format boilerplate) |
| `wire-copy` pgwire Framing, SCRAM & COPY | 3,877 | 3 (1) | 115 (8) | 19.1% / 2.9% | 0 | **5.8** | **7.0** | **7.5** | **Keep** (+ `COPY public.` fix, pre-derived SCRAM, metered frame) |
| `sql` SQL Frontend, Parser & Binder | 14,897 | 14 (2) | 113 (29) | 19.3% / 3.2% | 0 | **4.7** | **7.0** | **6.5** | **Keep** (delete dead `decorrelate.rs`, bound view expansion, split `parser.rs` later) |
| `exec-core` Exec Core (Scan/Join/Agg/Vec) | 25,077 | 26 (7) | 110 (43) | 19.8% / 2.8% | 0 | **5.3** | **7.0** | **7.0** | **Keep** (+ `STRING_AGG(DISTINCT)` spill, DML metering, unify FK) |
| `txn-core` Txn, MVCC, Locks & Pipeline | 30,227 | 43 (7) | 83 (44) | 18.2% / 2.0% | 0 | **5.8** | **5.5** | **6.8** | **Targeted Hardening** (`await_visible` chunked wait, deadlock scan, `lock_row`, spill CRC) |
| `core` Core Types, Values & Memory | 15,712 | 24 (2) | 62 (19) | 19.9% / 3.4% | 1 | **5.5** | **4.0** | **6.2** | **Rewrite `Array(T)`/`Timestamptz` + fix `MemorySlot` drift** |
| `query` Query, Session, DDL & Catalog | 12,662 | 22 (1) | 77 (21) | 20.6% / 3.7% | 0 | **6.8** | **5.0** | **5.8** | **Targeted Rewrite** (transactional `SessionGucs`, delete duplicate FK/DML) |
| `server-ops` Server Runtime, Proto & Facade | 6,211 | 5 (1) | 114 (11) | 19.8% / 1.7% | 1 | **5.1** | **4.0** | **4.5** | **Delete & Rewrite** (graceful shutdown, event-driven accept, CancelRequest fast-path, streaming portals, facade parity) |
| `exec-subq` Exec Subqueries, CTE & Window | 4,289 | 3 (1) | 132 (9) | 13.4% / 6.7% | 3 | **4.3** | **3.5** | **4.2** | **Delete & Rewrite** (CTE DAG/spool, RAII memory-holding streams, spilling `Window`, volatile memo fix) |
| `seg-orch` Derived `.seg` Orch & Recovery | 12,808 | 8 (5) | 145 (27) | **46.1%** / 2.3% | 3 | **0.8** | **4.0** | **3.5** | **Delete & Rewrite** (single `SegmentedIndexStore<F>`, shared FD pool, retryable lifecycle, unified `ENOSPC` fallback) |

### Top Measured DRY Hotspots (60-token normalized shingles)

`cargo xtask health` independently surfaces the exact copy-paste fault lines:

1. `crates/rizzdb-txn/src/{fts.rs, json_bitmap.rs, bitmap_segments.rs}` — **10,470 combined shared shingles** across the three duplicated `.seg` orchestration stores (`seg-orch` intra duplication = **46.1%**).
2. `crates/rizzdb-index/src/segment/{bitmap.rs, json_bitmap.rs, fulltext/format.rs}` — **1,761+ shared shingles** across segment reader/footer/delta framing.
3. `crates/rizzdb-exec/src/project_set.rs` ↔ `crates/rizzdb-exec/src/window.rs` — **1,064 shared shingles** in row/column batch projection boilerplate.
4. `crates/rizzdb-txn/src/ordered.rs` ↔ `crates/rizzdb-txn/src/txn/read.rs` — **543 shared shingles** in ordered-index probing & snapshot checks.
5. `crates/rizzdb-lsm/src/cache.rs` ↔ `crates/rizzdb-store/src/lsm/row_cache.rs` — **270 shared shingles** in sharded cache eviction & `MemorySlot` bookkeeping.
