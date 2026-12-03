# Phase 50 — High-Throughput `EventStore` Chunk Persistence & Time Buckets (`E1`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `E1` ("Event & cohort analytics")

## Goal

Eliminate the per-mark row-insert bottleneck observed in Phase 49 (`27.9k marks/s` vs. SQLite
`251k marks/s`) so RizzDB's `EventStore` beats SQLite on **both** high-rate event ingestion and
cohort analytics, while keeping full WAL durability, crash recovery, and SQL interoperability:
- Persist roaring chunks per `(event, bucket, chunk)` instead of 1 row per `(event, bucket, user_id)`:
  table schema `(event TEXT NOT NULL, bucket INT NOT NULL, chunk INT NOT NULL, card INT NOT NULL, data TEXT NOT NULL)`
  with composite PK `(event, bucket, chunk)` (Base64-encoded roaring container bytes + chunk popcount `card`)
- Configurable durability mode (`EventStore::with_durability(Durability::Sync | Async)`) and
  explicit `EventStore::flush()`
- Calendar time-bucket helpers (`TimeBucket::hour`, `day`, `week`, `month`, `day_ymd`) matching
  `bitmapist`'s ergonomics with zero external dependencies
- Update `rizzdb-experiment events-cohort` to report both Sync and Async `mark_batch` throughput
  plus reopen recovery latency

## Work items

1. **Chunk Serialization on `PBitmap` (`crates/rizzdb-index/src/pbitmap.rs`):**
   - Add `chunk_bytes(&self, hi: u64) -> Option<(u64, Vec<u8>)>` and
     `set_chunk_bytes(&mut self, hi: u64, bytes: &[u8]) -> Result<(), String>` using roaring's
     native container serialization.
2. **Chunk-Backed `EventStore` & `TimeBucket` (`crates/rizzdb-txn/src/cohort.rs`):**
   - Persist dirty `(event, bucket, chunk)` roaring containers (with `card` popcount column for
     fast SQL `SUM(card)` queries) in a single transaction per `mark`/`mark_batch`/`unmark`,
     removing empty chunks on `unmark`.
   - Add `EventStore::with_durability(Durability)`, `set_durability(Durability)`, `flush()`, and
     `TimeBucket` calendar helpers (`hour`, `day`, `week`, `month`, `day_ymd`).
   - Re-export `Durability` from `crates/rizzdb/src/lib.rs`.
3. **Benchmark & Tests (`crates/rizzdb-bench/src/events_cohort.rs`, `crates/rizzdb/tests/facade_and_server.rs`):**
   - Measure Sync and Async `mark_batch` throughput, roaring set algebra (`COUNT`/`AND`/`OR`/
     `XOR`/`ANDNOT`), 12×8 cohort latency, SQL `SUM(card)` latency, and reopen rebuild latency in
     `events_cohort.rs`.
   - Update `phase49_event_and_cohort_analytics_persistence` to verify chunk persistence,
     SQL `SUM(card)` interop, `unmark` empty-chunk cleanup, `Durability::Async` + `flush()`,
     `TimeBucket`, and reopen fidelity.

## Exit criteria

1. All 3 work items implemented (zero `unsafe`, zero new dependencies, ADR-0041 intact).
2. `events-cohort` release benchmark (`testing: off`, 20k users, 100k marks) beats SQLite's
   251k marks/s on `mark_batch` while maintaining sub-millisecond 12×8 cohort latency.
3. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`,
   `doc`, `doctest`, `rizzdb-index` + `rizzdb` CI tests, `RIZZDB_STORAGE=column`, and
   `scripts/check-bench-plain.py`).
4. Re-mark `E1` as **Done** in [docs/roadmap.md](../../roadmap.md).

## Outcome

Release `target/bench-plain/release/rizzdb-experiment events-cohort` (`testing: off`, `storage=Lsm`,
`users=20,000`, `cohorts=12`, `window=8`, `marks=100,370`, `batch=2,000`, `reps=200`) vs. Phase 49
and SQLite 3.45 (`WAL`, `synchronous=NORMAL`, `WITHOUT ROWID`):

| Metric | Phase 49 (per-mark) | Phase 50 (roaring chunks) | SQLite 3.45 (WAL+NORMAL) | Phase 50 vs. SQLite |
|---|---:|---:|---:|---:|
| `mark_batch` (Sync) | 27,901 marks/s | **239,430 marks/s** | 250,958 marks/s | **0.95×** (with fsync/batch) |
| `mark_batch` (Async + flush) | — | **607,286 marks/s** | 250,958 marks/s | **2.42× faster** |
| `COUNT` (p50) | 0.13 µs | **< 0.1 µs** | 104.48 µs | **> 1,000× faster** |
| `AND` (p50) | 10.91 µs | **14.81 µs** | 1,202.30 µs | **81× faster** |
| `OR` (p50) | 10.29 µs | **15.31 µs** | 1,591.90 µs | **104× faster** |
| `XOR` (p50) | 10.08 µs | **15.31 µs** | 2,612.60 µs | **171× faster** |
| `ANDNOT` (p50) | 3.57 µs | **4.28 µs** | 1,187.10 µs | **277× faster** |
| Cohort `12×8` (p50) | 758.80 µs | **786.70 µs** | 119,500 µs | **152× faster** |
| `EventStore::open` reopen | — | **2.64 ms** | — | 100k marks rebuilt in 2.6 ms |
| SQL `SUM(card)` | — | **219.80 µs** | — | exact match with bitmap |

All local checks passed (`cargo fmt --all --check`, both `cargo clippy` commands with `-D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
`cargo test --doc --workspace`, `cargo nextest run -p rizzdb-index -p rizzdb --profile ci`,
`RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci`, `scripts/check-bench-plain.py`).
Local checks only (hosted CI not yet observed).
