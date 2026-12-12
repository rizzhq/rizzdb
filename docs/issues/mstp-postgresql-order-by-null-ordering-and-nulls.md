---
id: ISS-mstp
title: "PostgreSQL ORDER BY NULL ordering and NULLS FIRST/LAST support"
status: done
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
adrs: [ADR-0029]
closed: 2026-12-12
---

# ISS-mstp — PostgreSQL ORDER BY NULL ordering and NULLS FIRST/LAST support

## Goal

Live PostgreSQL 16 differential testing revealed two closely related `ORDER BY` defects:

1. **`NULLS FIRST` / `NULLS LAST` fails to parse despite being documented as supported:**
   - `docs/postgresql-compatibility.md` (Section 4) lists `ORDER BY (NULLS FIRST/LAST)` as
     **Supported**, yet every query using it (e.g. `ORDER BY x DESC NULLS LAST, id ASC` or
     `ORDER BY grp NULLS FIRST`) fails with:
     `42601: invalid query: unexpected trailing token Some(Ident("NULLS"))`.
2. **Default `NULL` sort order is the exact inverse of PostgreSQL:**
   - On nullable column `x` with values `{10, 30, 40, NULL, NULL}`:
     - `ORDER BY x ASC`: PostgreSQL returns `10, 30, 40, NULL, NULL` (`NULLS LAST`); RizzDB
       returns `NULL, NULL, 10, 30, 40`.
     - `ORDER BY x DESC`: PostgreSQL returns `NULL, NULL, 40, 30, 10` (`NULLS FIRST`); RizzDB
       returns `40, 30, 10, NULL, NULL`.
   - In a 150-query randomized 4-way differential (`PG16` vs. `row`, `row+idx`, `column+idx`), all
     16/150 mismatches came from `ORDER BY a DESC, id ASC LIMIT 12` returning different Top-N rows
     than PostgreSQL whenever `a` contained `NULL`s.

When this issue closes:

- `ORDER BY expr [ASC | DESC] [NULLS FIRST | NULLS LAST]` is parsed, represented in the logical
  and physical plan, and executed correctly in both general sort and Top-N heap operators.
- Default `NULL` ordering matches PostgreSQL (`ASC` defaults to `NULLS LAST`, `DESC` defaults to
  `NULLS FIRST`).
- Ordered-index `ORDER BY ... LIMIT` pushdown strictly respects each key's effective `NULLS FIRST`
  / `NULLS LAST` direction (pushing down only when the index key encoding order matches, and
  falling back to sort otherwise) so `row`, `row+idx`, `column`, and `column+idx` all agree 100%
  with PostgreSQL 16.
- Add unit, fast SQL, and ordered-index differential tests covering `ASC`/`DESC` defaults and
  explicit `NULLS FIRST`/`NULLS LAST` over nullable columns across all storage modes.

## Behavior

- **Four-way `Order` representation (`crates/rizzdb-core/src/ast.rs`, `ADR-0029` amendment):**
  - Extend `Order` with `AscNullsLast` (`ASC NULLS LAST`) and `DescNullsFirst` (`DESC NULLS FIRST`)
    alongside existing `Asc` (`ASC NULLS FIRST`, matching `Value::Ord`) and `Desc` (`DESC NULLS LAST`).
  - Add helper methods `Order::is_desc()`, `Order::nulls_first()`, `Order::new(desc, nulls_first)`,
    `Order::sql_default(desc)`, `Order::cmp_values(a, b)`, and `Order::label()`.
  - Keep existing Rust `Query` builder / `facet_rows` / `tests/model` semantics for `Order::Asc`
    and `Order::Desc` unchanged, while supporting all 4 variants across sort, Top-K heap,
    `UNION` sort, `expr_eval` sort, `facet_rows`, and `tests/model`.
- **SQL parsing & PostgreSQL defaults (`crates/rizzdb-sql/src/parser.rs`):**
  - Parse optional `NULLS FIRST` / `NULLS LAST` after optional `ASC` / `DESC` in `ORDER BY` items.
  - Default SQL `ORDER BY` to PostgreSQL semantics: `ASC` (or omitted direction) -> `Order::AscNullsLast`,
    `DESC` -> `Order::DescNullsFirst`; explicit `NULLS FIRST` / `NULLS LAST` selects the exact
    `Order::new(is_desc, nulls_first)` variant.
- **Ordered-index & PK `ORDER BY ... LIMIT` pushdown (`crates/rizzdb-query/src/plan/`):**
  - `PkRangeFastPath` (`sql/mod.rs`) and `match_pk_order` (`plan/pk_keyset.rs`): primary-key
    columns are always `NOT NULL`, so `Asc`/`AscNullsLast` match forward PK scan and
    `Desc`/`DescNullsFirst` match reverse PK scan.
  - `match_ordered_direction(def, index, m, order)` (`plan/ordered.rs`): for a `NOT NULL` index
    column, both `NULLS FIRST` and `NULLS LAST` match the column's direction; for a **nullable**
    index column, forward scan matches iff `o.is_desc() == idx_desc && o.nulls_first() == !idx_desc`
    and reverse scan matches iff `o.is_desc() != idx_desc && o.nulls_first() == idx_desc` (since
    `key.rs` encodes `NULL_MARK = 0x00` first in ASC and inverted `0xFF` last in DESC). Queries
    whose requested NULL placement disagrees with the index fall back to sort/Top-K cleanly.
  - `fts_pushdown.rs`: `bm25(...)` scores are non-NULL, so `ORDER BY bm25(...) DESC` (`DescNullsFirst`)
    and `DESC NULLS LAST` (`Desc`) both keep the WAND Top-K fast path.

## Tests

- `crates/rizzdb-core/src/ast.rs`: unit tests for all 4 `Order` variants (`is_desc`, `nulls_first`,
  `sql_default`, `cmp_values`).
- `crates/rizzdb-query/tests/fast/sql/ordered_index.rs` & `ddl_dml.rs`:
  - Parse and execute `ORDER BY x`, `ORDER BY x ASC`, `ORDER BY x DESC`, `ORDER BY x NULLS FIRST`,
    `ORDER BY x NULLS LAST`, `ORDER BY x ASC NULLS FIRST`, `ORDER BY x ASC NULLS LAST`,
    `ORDER BY x DESC NULLS FIRST`, `ORDER BY x DESC NULLS LAST` (with multi-column tie-breakers,
    `LIMIT`, `OFFSET`, `GROUP BY`, `UNION`, and Top-K heap) over nullable columns across `row`
    and `column` tables, with and without `ASC`/`DESC` ordered secondary indexes.
  - Verify `NOT NULL` indexed columns and PKs still push down `ORDER BY ... LIMIT` under SQL
    defaults (`AscNullsLast` / `DescNullsFirst`), while nullable indexed columns push down ONLY
    when the index's byte-encoded NULL order matches (`ASC NULLS FIRST` / `DESC NULLS LAST`) and
    fall back to sort otherwise.
- Live PostgreSQL 16 verification on nullable `ORDER BY` + `NULLS FIRST`/`LAST` + `LIMIT` cases.

## Outcome

- Extended [`Order`](crates/rizzdb-core/src/ast.rs) to 4 variants (`Asc`, `Desc`, `AscNullsLast`, `DescNullsFirst`) with `is_desc()`, `nulls_first()`, `new(desc, nulls_first)`, `sql_default(desc)`, `cmp_values(a, b)`, and `label()`, preserving Rust `Query` builder / `facet_rows` / `tests/model` compatibility while threading PostgreSQL NULL ordering through all sort, Top-K heap, `UNION`, `expr_eval`, and facet operators.
- Updated [`Parser`](crates/rizzdb-sql/src/parser.rs) to parse `[ASC | DESC] [NULLS FIRST | NULLS LAST]` and default SQL `ORDER BY` to PostgreSQL semantics (`ASC` -> `NULLS LAST`, `DESC` -> `NULLS FIRST`).
- Amended [`ADR-0029`](docs/adr/0029-ordered-secondary-indexes-as-table-trees.md) and updated [`match_ordered_direction`](crates/rizzdb-query/src/plan/ordered.rs), [`match_pk_order`](crates/rizzdb-query/src/plan/pk_keyset.rs), `PkRangeFastPath`, and `fts_pushdown` so `NOT NULL` / PK columns retain pushdown under SQL defaults while nullable ordered-index columns push down only when their byte-encoded NULL order matches (`ASC NULLS FIRST` / `DESC NULLS LAST`), falling back cleanly to sort otherwise.
- Added unit tests in `crates/rizzdb-core/src/ast.rs` and end-to-end SQL + ordered-index pushdown tests in `crates/rizzdb-query/tests/fast/sql/ordered_index.rs`; updated SQLite differential harnesses to emit explicit PostgreSQL `NULLS FIRST`/`LAST` modifiers for SQLite 3.
- Verified with `scripts/check-closeout.py --fast` (1,446 / 1,446 CI nextest tests, clippy, rustdoc, doctests, `xtask`, `--no-default-features`).


