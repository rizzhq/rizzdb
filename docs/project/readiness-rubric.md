# Production Readiness Rubric & Deterministic Subsystem Health

This document defines how RizzDB partitions its core codebase into disjoint architectural
subsystems (excluding [`experimental/`](../../experimental/), `rizzdb-bench`, and `rizzdb-demo-shop`),
measures deterministic structural health via `cargo xtask health`
([`tools/xtask/src/health.rs`](../../tools/xtask/src/health.rs)), and evaluates production readiness
using a calibrated 1–10 Behaviorally Anchored Rating Scale (BARS).

Per [Development Process](development-process.md#structural--production-readiness-metrics),
**no new feature milestones activate while any core subsystem is in `Rewrite` or `Harden`
(`Readiness < 7.0`)**, milestones touching a **`Prep on touch`** subsystem pay down its named
structural hotspot first, and every push runs `cargo xtask health --check` against
[`docs/project/health-baseline.json`](health-baseline.json).

---

## 1. Two-Score Model: Weakest-Link Gate (`Readiness`) vs. Engineering Quality (`Health` & `Det-Struct`)

A weighted average hides fatal defects: a subsystem with 9/10 throughput and 9/10 code clarity but
3/10 resource bounds (an OOM bomb on a 1 KB query) is **not** 7.5/10 production-ready. Every
subsystem therefore carries **three distinct numbers**:

1. **`Readiness` (`min` of Gate Dimensions 1–4, 1–10):** Bounded by the weakest safety/correctness
   dimension. Drops automatically on an open structural P0/P1 or Rule-of-3 recurrence; moves **up**
   only on an independent review ([`docs/records/reviews/`](../records/reviews/README.md)) or a
   newly verified oracle class — never by self-grading at milestone close.
2. **`Health` (`avg` of Engineering Dimensions 5–8, 1–10):** Captures code simplicity, DRY-ness,
   efficiency, and operability.
3. **`Det-Struct` (0.0–10.0, 100% automated):** Computed deterministically by
   `cargo xtask health` over the `syn` Rust AST + `proc-macro2` token stream from file modularity,
   SonarSource cognitive complexity and function size, 60-token normalized shingle clone rate,
   static panic surface, and file-verified oracle coverage.

### Action Matrix

| Condition | `Action` | Process rule |
| :--- | :--- | :--- |
| `Readiness < 6.0` and `Health < 5.5` | **Rewrite** *(blocking)* | Blocks new feature milestones; delete & rewrite the broken structure / state machine |
| `Readiness < 7.0` *(all other cases)* | **Harden** *(blocking)* | Blocks new feature milestones; targeted safety, bounds, or oracle fixes |
| `Readiness >= 7.0` and (`Health < 7.0` or `Det-Struct < 5.5`) | **Prep on touch** | Non-blocking; when a milestone touches this subsystem, its first 1–2 issues pay down the named hotspot |
| `Readiness >= 7.0`, `Health >= 7.0`, `Det-Struct >= 5.5` | **Steady** | Maintain via the CI ratchet (`cargo xtask health --check`) |

---

## 2. Eight Evaluation Dimensions

### Gate Dimensions (`Readiness = min`)

1. **Correctness & Invariant Enforcement** — Are invariants enforced by types, single entry gates,
   and RAII guards, or by caller discipline across parallel call sites?
2. **Robustness & Failure Modes** — Behavior under crashes, torn I/O, `ENOSPC`, partial failures,
   hostile wire/SQL inputs, engine poisoning, cooperative cancellation, unwind/panics, and
   trust-boundary security invariants ([ADR-0105](../records/adr/0105-security-invariants-trust-boundaries-pre-auth.md)):
   pre-auth lock/timeout isolation, version-gated cache coherence across DDL and savepoints,
   centralized SQL quoting/deparsing, zero SQL-to-host-filesystem escape, single authorization
   gates on privileged surfaces, and adversarial security review for new or rewritten trust
   boundaries.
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

Run anytime to reproduce exact structural metrics across the core crates (disjoint subsystems;
100% file coverage and structural ratchet enforced on every push by `cargo xtask health --check`
in [`scripts/check-closeout.py`](../../scripts/check-closeout.py) and
[`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)):

```bash
cargo xtask health                      # full markdown report + oracle matrix + top clone pairs
cargo xtask health --subsystem seg-orch # drill into largest files, highest cognitive complexity & longest fns
cargo xtask health --json               # machine-readable JSON for milestone before -> after diffs
cargo xtask health --check              # push gate: 0 unassigned files, valid oracles, ratchet vs health-baseline.json
cargo xtask health --update-baseline    # refresh docs/project/health-baseline.json at milestone close
```

The push ratchet fails if any subsystem gains a new `> 1,500`-LOC file (`big_files > baseline`) or
drops `Det-Struct` by more than `0.2` below [`docs/project/health-baseline.json`](health-baseline.json).

Every `.rs` file is parsed with `syn::parse_file` into a full Rust AST, excluding any item gated
solely under `#[cfg(test|loom|shuttle)]` (including compound `all(...)` / `any(...)` predicates on
`mod`, `fn`, `impl`, `trait`, `struct`, `enum`, `const`, and `static`).

### `Det-Struct` Formula (0.0–10.0, transparent & scale-invariant)

Starting from `10.0`, subtract bounded penalties:

1. **File modularity (max `-2.5`):** `-2.0 * big_file_loc_share` (fraction of subsystem production
   LOC in files `> 1,500` LOC), plus `-0.5` if `max_file_loc > 3,000`.
2. **Function cognitive complexity & size (max `-2.0`):**
   - `-min(1.0, 0.04 * max(0, p95_cog - 15))` using SonarSource Cognitive Complexity (`if`/`match`/
     `for`/`while`/`loop`/`let ... else` = `+1 + nesting`; `else if`/`else`/labeled `break`|`continue`/
     logical-operator sequence switches = `+1`; flat `match` arms incur no extra branching penalty;
     closures increment nesting depth),
   - `-min(0.5, 0.01 * max(0, p95_fn_loc - 60))`,
   - plus `-0.5` if `> 5%` of production functions exceed cognitive complexity `25`.
3. **DRY-ness (max `-3.0`):** `-min(3.0, 0.08 * max(0, (dup_intra + 0.5 * dup_cross) - 3.0))`
   measured via 60-token normalized sliding shingles over `proc-macro2` tokens (stripping comments,
   `#[doc = ...]`, string bodies, AST-excluded test items, and `use ...;` import blocks).
4. **Static panic surface (max `-1.0`):** `-min(1.0, 0.18 * log2(1 + panics_per_10k_prod_loc))`
   counting AST method calls `.unwrap()` / `.expect()` and macros `panic!` / `todo!` /
   `unimplemented!` in production code.
5. **Oracle blind spots (max `-1.5`):** `-min(1.5, 0.50 * oracle_gaps)` for applicable oracle
   columns still missing automated coverage.

---

## 5. Current Subsystem Scorecard (Measured Baseline)

Measured via `cargo xtask health` (`syn` AST + 60-token DRY) across all core production files
(`209,823` prod LOC; **0 oracle gaps** in file-path checks), with BARS scores calibrated by
independent blind review ([`docs/records/reviews/`](../records/reviews/README.md)):

| Subsystem | Prod LOC | Files (>1.5k) | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross | Oracle gaps | `Det-Struct` | BARS `Readiness` | BARS `Health` | Action |
| --- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `sync` Sync & Concurrency | 868 | 6 (0) | 19 (0) | 2 (0) | 8.0% / 6.6% | 0 | **8.4** | **7.5** | **7.9** | **Steady** |
| `log` Log, WAL, Manifest & VFS | 15,887 | 22 (2) | 63 (18) | 19 (27) | 13.3% / 2.0% | 0 | **7.3** | **7.0** | **7.1** | **Steady** |
| `storage` LSM & Columnar Storage | 36,798 | 66 (5) | 76 (43) | 24 (70) | 19.0% / 1.8% | 0 | **6.6** | **7.0** | **6.8** | **Prep on touch** — split `fetch.rs`; dedup slab LRU & `MaintenanceRecovery`; type `colscan/group.rs` |
| `server-ops` Server Runtime, Proto & Facade | 8,318 | 14 (0) | 122 (15) | 27 (16) | 13.2% / 1.6% | 0 | **7.2** | **6.5** | **7.3** | **Harden** ([IS-2y3b](../records/issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md)) — chunk `insert_rows_with_durability`; unify GUC/control & `VERIFY` `42501` |
| `query` Query, Session, DDL & Catalog | 13,121 | 21 (1) | 75 (21) | 22 (25) | 20.6% / 3.3% | 0 | **6.7** | **6.5** | **6.8** | **Harden** ([IS-2y3b](../records/issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md)) — quote `pg_catalog.rs` deparsers, fix `public.` / `* 1000` OID stride, add cancel checks |
| `core` Core Types, Values & Memory | 20,631 | 28 (2) | 61 (21) | 22 (45) | 21.3% / 3.2% | 0 | **5.9** | **6.5** | **6.6** | **Harden** ([IS-dk7q](../records/issues/dk7q-tighten-xtask-memory-vfs-mem-bounded-guardrails.md)) — add dedicated `core` parser fuzz target & `MemoryManager` Loom model |
| `txn-core` Txn, MVCC, Locks & Pipeline | 30,989 | 43 (8) | 85 (46) | 27 (64) | 18.1% / 2.1% | 0 | **4.9** | **6.5** | **6.4** | **Harden** ([IS-4y0p](../records/issues/4y0p-route-fts-build-online-verify-staged-unique.md)) — meter/cancel staged `CREATE UNIQUE INDEX` (`ddl.rs`); pool `txn/spill.rs` FDs |
| `wire-copy` pgwire Framing, SCRAM & COPY | 4,319 | 3 (2) | 115 (8) | 49 (11) | 20.1% / 2.6% | 0 | **4.2** | **6.5** | **5.9** | **Harden** ([IS-2y3b](../records/issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md)) — meter `COPY TO STDOUT` + `write_msg`; fuzz `COPY` & X.509 DER (split `copy.rs` on touch) |
| `exec-core` Exec Core (Scan/Join/Agg/Vec) | 31,032 | 28 (7) | 120 (60) | 54 (101) | 20.4% / 1.7% | 0 | **3.8** | **6.5** | **5.9** | **Harden** ([IS-eeb7](../records/issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md)) — gate unspillable `PreAggJoin` on soft reserve/fallback (split monoliths on touch) |
| `seg-orch` Derived `.seg` Orch & Recovery | 10,934 | 14 (1) | 105 (19) | 34 (24) | 14.6% / 2.4% | 0 | **6.2** | **6.0** | **7.4** | **Harden** ([IS-4y0p](../records/issues/4y0p-route-fts-build-online-verify-staged-unique.md)) — meter parallel FTS build (`fts.rs`) & `verify/cross.rs` blob reads via `MemoryManager` |
| `sql` SQL Frontend, Parser & Binder | 14,576 | 13 (2) | 113 (29) | 38 (42) | 19.0% / 3.0% | 0 | **3.9** | **5.5** | **5.9** | **Harden** ([IS-2y3b](../records/issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md)) — cap view-DAG expansions & add binder cancel (`ir.rs`) (split `parser.rs`/`ir.rs` on touch) |
| `index-fmt` Index Formats & Evaluators | 15,837 | 21 (4) | 94 (26) | 33 (37) | 26.3% / 2.3% | 0 | **4.3** | **5.5** | **5.6** | **Harden** ([IS-hd59](../records/issues/hd59-unify-seg-framing-and-validated-candidates-codec.md)) — unify `.seg` framing & `Candidates` codec (fix FTS `rb.max()` bug); wire `TrackedRoaring` + `Resources` |
| `exec-subq` Exec Subqueries, CTE & Window | 6,513 | 14 (0) | 83 (7) | 24 (9) | 14.5% / 2.6% | 0 | **8.0** | **4.0** | **7.4** | **Harden** ([IS-eeb7](../records/issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md)) — fix P0 `LAG` `VecDeque::with_capacity(off+1)`, meter `MonotonicDeque`, exhaustive spill oracle |

### Top Measured DRY & Cognitive-Complexity Hotspots

`cargo xtask health` independently surfaces remaining copy-paste fault lines (60-token normalized
shingles) and deeply nested control-flow hotspots (SonarSource Cognitive Complexity):

1. **DRY clones:**
   - `crates/rizzdb-index/src/segment/{bitmap.rs, json_bitmap.rs, fulltext/format.rs, fulltext/mod.rs}` — **1,900 combined shared shingles** across segment reader/footer/delta framing (`index-fmt`).
   - `crates/rizzdb-txn/src/fts.rs` ↔ `crates/rizzdb-txn/src/json_bitmap.rs` — **549 shared shingles** in family-specific query/snapshot wiring.
   - `crates/rizzdb-txn/src/txn/commit.rs` ↔ `crates/rizzdb-txn/src/txn/ddl.rs` — **396 shared shingles** in commit/DDL orchestration.
   - `crates/rizzdb-txn/src/bitmap_segments.rs` ↔ `crates/rizzdb-txn/src/fts.rs` — **353 shared shingles** in segment registration/cleanup wiring.
   - `crates/rizzdb-txn/src/ordered.rs` ↔ `crates/rizzdb-txn/src/txn/read.rs` — **346 shared shingles** in ordered-index probing & snapshot checks.
   - `crates/rizzdb-lsm/src/cache.rs` ↔ `crates/rizzdb-store/src/lsm/row_cache.rs` — **270 shared shingles** in sharded cache eviction & `MemorySlot` bookkeeping.
2. **Cognitive complexity & monoliths:**
   - `crates/rizzdb-exec/src/funcs.rs` (`eval_scalar`), `crates/rizzdb-exec/src/join.rs`, `crates/rizzdb-exec/src/select.rs` (3,773 LOC, `exec-core`).
   - `crates/rizzdb-sql/src/parser.rs` (5,103 LOC) and `crates/rizzdb-sql/src/ir.rs` (`sql`).
   - `crates/rizzdb-txn/src/txn/ddl.rs` (4,017 LOC) and `crates/rizzdb-txn/src/recovery.rs` (`txn-core`).
   - `crates/rizzdb-server/src/copy.rs` (2,111 LOC, `wire-copy`), `crates/rizzdb-txn/src/fts.rs` (1,509 LOC, `seg-orch`).
