# ADR-0103 — Engine-scoped SQL plan and write-template caches

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)
- **Amended by:** [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)
- **Related:** [ADR-0041](0041-foundation-crate-and-index-crate.md)

## Context

[ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md) introduced a SQL `PlanCache` and a parameterized write-template cache (`write_template`)
keyed by `(CatalogVersion, sql/shape, param_types)` inside `rizzdb-query`. Originally both caches
lived in process-global `OnceLock` statics. Every freshly created `Engine`/`Database` starts its
catalog at `CatalogVersion(1)`, so two independent embedded databases in the same process—or a
database dropped and recreated at the same path—produce identical `(CatalogVersion, sql,
param_types)` keys with different schemas and `TableId` layouts, causing cross-database plan
collisions, wrong-table reads, or silent write corruption. In addition, `version_of` only checked
for multiple schemas when a `Statement` context was attached, allowing direct `Txn` callers with
multi-schema catalogs to reuse ambiguous unqualified plans.

## Decision

1. **Per-engine ownership:** `EngineInner` assigns each engine instance a process-unique monotonic
   `engine_id: u64` and owns a lazy `sql_caches: OnceLock<Box<dyn Any + Send + Sync>>` slot (keeping
   `rizzdb-txn` strictly below `rizzdb-exec` and `rizzdb-query`, preserving [ADR-0041](0041-foundation-crate-and-index-crate.md)).
   `rizzdb-query` stores both `PlanCache` and `WriteShapeCache` inside that per-engine slot, with no
   process-global plan or write-shape statics.
2. **Prepared-statement memo scoping:** `Memo` and `WriteMemo` record `engine_id` alongside
   `(CatalogVersion, param_types)` so a prepared statement handle can never hit a memoized plan
   compiled against a different `Engine` instance.
3. **Unconditional multi-schema bypass:** `version_of` returns `None` whenever
   `txn.live_schemas().len() > 1` regardless of whether a `Statement` context is attached, and also
   returns `None` whenever an attached `Statement` uses a non-default `search_path`.

## Alternatives considered

- **Process-global static keyed by `(engine_id, CatalogVersion, ...)`:** Prevents cross-database
  collisions, but retains stale `Arc<Prepared>` / `Arc<PreparedWrite>` plans from dropped embedded
  databases until LRU eviction and creates unnecessary global mutex contention across independent
  databases. Per-engine ownership scopes cache lifetime to the `Engine` instance while keeping
  `engine_id` for memo validation.

## Consequences

- Independent `Engine`/`Database` instances in the same process—and drop-and-recreate cycles at the
  same path—are strictly isolated across `SELECT`, `INSERT`, `UPDATE`, `DELETE`, and prepared
  statements, with zero cross-engine lock contention and immediate memory reclamation on drop.
- No crate dependency edges change (`rizzdb-txn` exposes only an opaque `'static + Send + Sync`
  extension slot).

## Amendments

### 2026-12-23 — [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

Seeds per-engine `PlanCache` with CSPRNG SipHash-1-3 (`SipMap`) and skips caching SQL texts above 64 KiB.
