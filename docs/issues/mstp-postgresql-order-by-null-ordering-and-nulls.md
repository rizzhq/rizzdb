---
id: ISS-mstp
title: "PostgreSQL ORDER BY NULL ordering and NULLS FIRST/LAST support"
status: planned
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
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
