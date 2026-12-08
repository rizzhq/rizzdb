---
id: ISS-0175
title: "Push down composite keyset OR bounds on ordered indexes and primary keys"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-08
---

# ISS-0175 — Push down composite keyset OR bounds on ordered indexes and primary keys

## Goal

Composite keyset pagination predicates of the form `(a > v0 OR (a = v0 AND b > v1))` or `(a < v0 OR (a = v0 AND b < v1))` (and their mixed-direction or 3+-column generalizations) are not recognized as index or primary-key range bounds by `ordered_scan` or `pk_range`. As a result, the planner opens an unbounded `(-∞, +∞)` scan over the ordered index and filters every entry until the cursor is reached — or scans the entire index when the cursor is near the end.

In the 1M-product `rizzdb-demo-shop` trace:
- `GET /api/inventory?limit=25&before=0_217` (`WHERE (stock < 0 OR (stock = 0 AND id < 217)) ORDER BY stock DESC, id DESC LIMIT 26`) scans `1,000,604` ordered index entries and takes `1,052 ms` to return 25 rows.
- `GET /api/inventory?limit=25&after=50_1000` (`WHERE (stock > 50 OR (stock = 50 AND id > 1000)) ORDER BY stock ASC, id ASC LIMIT 26`) scans `~470,000` entries (`~368 ms`).

When this issue closes:
- Composite keyset `OR` conjuncts matching an ordered index's columns after its equality prefix (including mixed `ASC`/`DESC` column directions that agree in encoded-key order, 2+ column tuples, and leading-column fallback when the tail direction diverges) narrow the `KeyRange` directly via `KeyRange::index_tuple` + `KeyRange::intersect`.
- Composite primary-key keyset `OR` conjuncts similarly narrow `Scan::RowRange` via `KeyRange::from_values` + `KeyRange::intersect`.
- The original `OR` predicate remains in the residual filter so NULLs on trailing columns and any extra conjuncts inside branches preserve exact SQL semantics.
- `ordered_estimate` uses range estimation whenever `range` is narrower than the equality-prefix range, so unbounded keyset queries also compete accurately in the cost model.

## Behavior

- **`crates/rizzdb-core/src/range.rs`:**
  - Add `KeyRange::intersect(&self, other: &Self) -> Self`, computing the tighter lower and upper encoded-key bounds (preserving `is_empty()` when disjoint).
  - Add `KeyRange::index_tuple(cols: &[IndexColumn], eq: &[Value], tail: &[Value], dir_above: bool, inclusive: bool) -> Result<Self>`, encoding `eq || tail` with `Key::encode_index_prefix` and applying `.succ()` / NULL exclusion on `cols[eq.len()]` consistently with `KeyRange::index`.
- **`crates/rizzdb-query/src/plan.rs`:**
  - Add a recursive keyset `OR` bound extractor over `BoundExpr` for top-level `AND` conjuncts matching a slice of `(ColumnId, IndexColumn)` columns (non-`Float64` key types, non-NULL admitted literals):
    - Recognizes `(c0 op v0) OR (c0 = v0 AND ...)` in any branch order, flat or right-nested, for 2+ columns where every level agrees on encoded-key direction (`dir_above`).
    - When `c0 op v0` is strict (`Gt`/`Lt`) and the remaining branches all pin `c0 = v0` but the tail does not form a matching encoded-key direction, falls back to the sound inclusive leading-column bound `(dir_above, inclusive=true, [v0])`.
    - Supports both `ordered_scan` (after `eq` prefix on `cols[m..]`, intersecting with the existing index `KeyRange`) and `pk_range` (on composite primary keys `def.primary_key` after any leading equality prefix, intersecting with the PK `KeyRange`).
  - Keep `OR` conjuncts in `residual` (only top-level single-column comparisons answered by `eq`/`lower`/`upper` are stripped).
  - Update `ordered_estimate` so a keyset-narrowed `Scan::OrderedIndex` uses `from_range()` instead of falling back to the un-narrowed `eq` prefix bitmap estimate.

## Tests

- Unit tests in `crates/rizzdb-core/src/range.rs`:
  - `KeyRange::intersect` covering overlapping, disjoint, touching `Included`/`Excluded`, `Unbounded`, and empty ranges.
  - `KeyRange::index_tuple` differential checks against brute-force tuple predicates across `ASC`, `DESC`, mixed `(DESC, ASC)`, nullable columns (NULLs on leading and trailing columns), `eq` prefix, and 2–3 column tuples.
- SQL integration tests in `crates/rizzdb-query/tests/sql.rs` (synthetic non-demo schemas, `row` and `column` storage):
  - Forward (`after`) and backward (`before`) 2-column and 3-column keyset pagination on an ordered index (`ASC/ASC`, `DESC/ASC`, and with leading `eq` prefix), asserting exact results against reference full scan and bounded `ordered_entries_asked` (e.g., `< 64` entries on a 2,000-row table instead of `2,000`).
  - Empty keyset range (`stock < 0 OR (stock = 0 AND id < min_id)`) returns 0 rows scanning ~0 entries.
  - Nullable leading and trailing columns in keyset `OR` predicates return exact SQL results (excluding `c0 IS NULL`, including `(c0 < v0, c1 IS NULL)`, excluding `(c0 = v0, c1 IS NULL)`).
  - Composite primary key `(a, b)` keyset pagination narrows `RowRangeScan` and agrees with reference results and uncommitted transaction overlays.
  - Live 1M-product `rizzdb-demo-shop` re-measurement verifying `admin-inventory-before` drops from `~1,050 ms` (`1M` entries) to `< 5 ms`.

## Outcome

Implemented composite keyset `OR` bound pushdown for ordered indexes and composite primary keys:

- **`crates/rizzdb-core/src/range.rs`:** Added `KeyRange::intersect` and `KeyRange::index_tuple` (supporting multi-column prefixes after `eq`, mixed `ASC`/`DESC` directions, and leading-column NULL exclusion), plus exhaustive unit tests across all direction and nullability combinations.
- **`crates/rizzdb-query/src/plan.rs`:** Added recursive keyset `OR` extraction (`parse_keyset_or_branches` / `extract_keyset_tuples`) handling flat and right-nested `OR` chains in any branch order, with sound inclusive leading-column fallback when trailing directions diverge. Wired range intersection into `ordered_scan` (`Scan::OrderedIndex` and `Scan::OrderedIndexIn`) and `pk_range` (`Scan::RowRange` on composite primary keys), kept the `OR` predicate in `residual` for exact SQL NULL semantics, and updated `ordered_estimate` to use range estimation whenever `range` is narrower than the prefix range.
- **`crates/rizzdb-query/tests/sql.rs`:** Added `composite_keyset_or_bounds_on_ordered_indexes_and_primary_keys` verifying forward/backward/empty keyset cursors on `ASC/ASC`, mixed `DESC/ASC`, equality-prefixed, nullable, and composite-PK tables with uncommitted transaction overlays and bounded `ordered_entries_asked`.

Live 1M-product JSON-specs `rizzdb-demo-shop` re-measurement:
- `GET /api/inventory?limit=25&before=0_217`: `1,052.52 ms` (`1,042 ms` DB, `1,000,604` ordered entries) → `11.16 ms` (`7.24 ms` total across 5 DB queries; the keyset query itself `4.28 ms` cold / `< 1 ms` warm, `25` ordered entries — `94×` faster end-to-end, `40,000×` fewer index entries read).
- `GET /api/inventory?limit=25&after=0_212`: `9.10 ms` (`7.19 ms` DB).

Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1513 passed), `cargo nextest run --workspace --release --profile differentials` (133 passed), `scripts/check-bench-plain.py` (13 ok), `RIZZDB_STORAGE=column` on `rizzdb-query` (175 passed; logged pre-existing async `CREATE INDEX` flake in `json_path_operators_typed_extractors_cast_and_expr_group_by` to `docs/suggestions.md`). Loom tests not re-run (no edits to `rizzdb-txn`, `rizzdb-lsm`, or `rizzdb-index`).


