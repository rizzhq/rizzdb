# Production Readiness Rubric & Deterministic Subsystem Health

This document defines how RizzDB partitions its core codebase into disjoint architectural
subsystems, measures deterministic structural health via
[`scripts/health-report.py`](../scripts/health-report.py), and evaluates production readiness using
a calibrated 1–10 Behaviorally Anchored Rating Scale (BARS).

The goal is an objective, repeatable decision framework for deciding which subsystems **stay**,
which need **targeted hardening**, which need **refactoring**, and which should be **deleted and
rewritten from scratch**.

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
   `scripts/health-report.py` from AST/token modularity, 60-token shingle clone rate, static panic
   density, and verified oracle coverage.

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

## 4. Deterministic Structural Telemetry (`scripts/health-report.py`)

Run anytime to reproduce exact structural metrics across all 12 core crates (13 disjoint
subsystems; 100% file coverage enforced by `--check-coverage` and unit-tested in
`scripts/tests/health_report_test.py`):

```bash
scripts/health-report.py                   # full markdown report + oracle matrix + top clone pairs
scripts/health-report.py --subsystem seg-orch  # drill into one subsystem's largest files & functions
scripts/health-report.py --json            # machine-readable JSON for trend diffs
scripts/health-report.py --check-coverage  # verify 0 unassigned files & 0 stale oracle paths
```

### `Det-Struct` Formula (0.0–10.0, transparent & scale-invariant)

Starting from `10.0`, subtract bounded penalties:

1. **File modularity (max `-2.5`):** `-2.0 * big_file_loc_share` (fraction of subsystem production
   LOC in files `> 1,500` LOC), plus `-0.5` if `max_file_loc > 3,000`.
2. **Function size distribution (max `-2.0`):** `-min(1.5, 0.02 * max(0, p95_fn_loc - 60))`, plus
   `-0.5` if `> 8%` of production functions exceed `100` LOC.
3. **DRY-ness (max `-3.0`):** `-min(3.0, 0.08 * max(0, (dup_intra + 0.5 * dup_cross) - 3.0))`
   measured via 60-token normalized sliding shingles (stripping comments, string bodies, inline
   `#[cfg(test|loom|shuttle)]` modules, and `use ...;` import blocks).
4. **Static panic surface (max `-1.0`):** `-min(1.0, 0.18 * log2(1 + panics_per_10k_prod_loc))`
   counting production `.unwrap(`, `.expect(`, `panic!(`, `todo!(`, `unimplemented!(`.
5. **Oracle blind spots (max `-1.5`):** `-min(1.5, 0.50 * oracle_gaps)` for applicable oracle
   columns still missing automated coverage.

---

## 5. Current Subsystem Scorecard (Measured Baseline)

| Subsystem | Prod LOC | Files (>1.5k) | fn p95 (>100) | Dup intra/cross | Oracle gaps | `Det-Struct` | BARS `Readiness` | BARS `Health` | Verdict |
| --- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `sync` Sync & Concurrency | 942 | 6 (0) | 23 (0) | 5.7% / 6.9% | 0 | **8.6** | **9.0** | **9.0** | **Keep** |
| `log` Log, WAL, Manifest & VFS | 15,651 | 22 (2) | 63 (18) | 12.2% / 1.6% | 0 | **7.5** | **8.5** | **8.0** | **Keep** |
| `storage` LSM & Columnar Storage | 36,039 | 65 (5) | 73 (37) | 17.7% / 1.3% | 0 | **7.0** | **8.0** | **7.8** | **Keep** (+ `IndexSpillFile` CRC) |
| `index-fmt` Index Formats & Evaluators | 14,363 | 20 (3) | 87 (15) | 25.5% / 1.8% | 0 | **5.6** | **7.5** | **6.5** | **Keep** (+ share `.seg` format boilerplate) |
| `wire-copy` pgwire Framing, SCRAM & COPY | 3,877 | 3 (1) | 89 (5) | 17.1% / 3.0% | 0 | **6.4** | **7.0** | **7.5** | **Keep** (+ `COPY public.` fix, pre-derived SCRAM, metered frame) |
| `sql` SQL Frontend, Parser & Binder | 14,894 | 14 (2) | 107 (23) | 18.0% / 2.8% | 0 | **5.0** | **7.0** | **6.5** | **Keep** (delete dead `decorrelate.rs`, bound view expansion, split `parser.rs` later) |
| `exec-core` Exec Core (Scan/Join/Agg/Vec/DML) | 25,076 | 26 (7) | 99 (29) | 18.1% / 2.6% | 0 | **5.6** | **7.0** | **7.0** | **Keep** (+ `STRING_AGG(DISTINCT)` spill, DML metering, unify FK) |
| `txn-core` Txn, MVCC, Locks & Pipeline | 30,225 | 43 (7) | 74 (31) | 16.9% / 1.8% | 0 | **6.1** | **5.5** | **6.8** | **Targeted Hardening** (`await_visible` chunked wait, deadlock scan, `lock_row`, spill CRC) |
| `core` Core Types, Values & Memory | 15,712 | 24 (2) | 59 (17) | 16.9% / 2.6% | 1 | **5.9** | **4.0** | **6.2** | **Rewrite `Array(T)`/`Timestamptz` + fix `MemorySlot` drift** |
| `query` Query, Session, DDL & Catalog | 12,662 | 22 (1) | 53 (15) | 17.9% / 3.3% | 0 | **7.4** | **5.0** | **5.8** | **Targeted Rewrite** (transactional `SessionGucs`, delete duplicate FK/DML) |
| `server-ops` Server Runtime, Proto & Facade | 6,200 | 5 (1) | 98 (9) | 17.6% / 1.4% | 1 | **5.6** | **4.0** | **4.5** | **Delete & Rewrite** (graceful shutdown, event-driven accept, CancelRequest fast-path, streaming portals, facade parity) |
| `exec-subq` Exec Subqueries, CTE & Window | 4,288 | 3 (1) | 96 (5) | 12.4% / 6.3% | 3 | **5.1** | **3.5** | **4.2** | **Delete & Rewrite** (CTE DAG/spool, RAII memory-holding streams, spilling `Window`, volatile memo fix) |
| `seg-orch` Derived `.seg` Orch & Recovery | 12,805 | 8 (5) | 142 (20) | **45.0%** / 2.1% | 3 | **0.8** | **4.0** | **3.5** | **Delete & Rewrite** (single `SegmentedIndexStore<F>`, shared FD pool, retryable lifecycle, unified `ENOSPC` fallback) |

### Top Measured DRY Hotspots (60-token normalized shingles)

The clone detector independently surfaces the exact copy-paste fault lines:

1. `crates/rizzdb-txn/src/{fts.rs, json_bitmap.rs, bitmap_segments.rs}` — **9,967 combined shared shingles** across the three duplicated `.seg` orchestration stores (`seg-orch` intra duplication = **45.0%**).
2. `crates/rizzdb-index/src/segment/{bitmap.rs, json_bitmap.rs, fulltext/format.rs}` — **1,631+ shared shingles** across segment reader/footer/delta framing.
3. `crates/rizzdb-exec/src/project_set.rs` ↔ `crates/rizzdb-exec/src/window.rs` — **1,021 shared shingles** in row/column batch projection boilerplate.
4. `crates/rizzdb-lsm/src/cache.rs` ↔ `crates/rizzdb-store/src/lsm/row_cache.rs` — **262 shared shingles** in sharded cache eviction & `MemorySlot` bookkeeping.
5. `crates/rizzdb-exec/src/fk.rs` ↔ `crates/rizzdb-query/src/sql/fk.rs` — **199 shared shingles** across split-brain FK validation engines.
