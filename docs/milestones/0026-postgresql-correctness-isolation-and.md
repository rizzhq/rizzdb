---
id: MS-0026
title: "PostgreSQL correctness, isolation, and differential verification"
status: planned
created: 2026-12-11
---

# MS-0026 — PostgreSQL correctness, isolation, and differential verification

## Goal

Fix all SQL integrity, schema-evolution, isolation, and PostgreSQL 16 compatibility defects
uncovered by both Astra's independent SQL integrity review (`ISS-z1w5`) and our live PostgreSQL 16
differential, TLP/4-way metamorphic, Hermitage/concurrent-isolation, and `pgwire` probe, and turn
that probe into a permanent nightly verification gate:

**P0 integrity & data-safety defects (from `ISS-z1w5` and reproduced in PG 16 probing):**
- **Concurrent foreign-key coordination (`ISS-7yc5`):** prevent concurrent parent `DELETE`/key
  `UPDATE` and child `INSERT`/`COPY` commits from leaving dangling foreign keys across `RESTRICT`,
  `CASCADE`, and `SET NULL`.
- **Exact `DECIMAL` predicates (`ISS-6y3w`):** preserve exact fixed-point literal values through
  parsing, type resolution, pushdown, and `SELECT`/`UPDATE`/`DELETE` execution (`0.1 + 0.2 = 0.3`,
  boundary equality, `WHERE c >= 1.50`).
- **Upsert validation & cardinality (`ISS-taen`):** validate proposed `NOT NULL`/`CHECK`
  constraints before conflict handling and reject double-updating one target in a single
  `INSERT ... ON CONFLICT DO UPDATE` statement (`SQLSTATE 21000`).
- **`TRUNCATE` schema contract (`ISS-epex`):** preserve defaults, `CHECK`s, and outgoing foreign
  keys across `TRUNCATE`.
- **Atomic `CREATE TABLE` + `UNIQUE` publication (`ISS-xymt`):** leave no visible table or stray
  indexes when a unique-constraint index collision fails `CREATE TABLE`.
- **`CHECK` binding across `RENAME COLUMN` (`ISS-yebh`):** keep `CHECK` constraints bound to the
  renamed column rather than the old column name.

**P1 PostgreSQL 16 parity & permanent verification gate:**
- **Full 128-bit `DECIMAL`/`NUMERIC` precision (`ISS-0n52`):** lift the `p <= 18` cap to
  `1 <= p <= 38` (`0 <= s <= p`) as documented across storage codecs, expressions, and `pgwire`.
- **PostgreSQL `ORDER BY` NULL ordering (`ISS-mstp`):** implement `NULLS FIRST` / `NULLS LAST`
  syntax (documented as supported but rejected by the parser) and match PostgreSQL's default `NULL`
  ordering (`ASC NULLS LAST`, `DESC NULLS FIRST`) across scans, sorts, and ordered-index pushdown.
- **Regex validation & core `pg_regress` scalar gaps (`ISS-yt0r`):** reject invalid POSIX regex
  patterns with `SQLSTATE 2201B` instead of returning `true`, and implement `IS [NOT] DISTINCT
  FROM`, JSON integer array indexing (`->`/`->>`), `LTRIM`, `RTRIM`, and `POSITION(sub IN str)`.
- **`pgwire` binary `NUMERIC` encoding & `SQLSTATE` parity (`ISS-dkt4`):** encode/decode `NUMERIC`
  in PostgreSQL binary wire format so multi-column `binary=True` queries do not fail, and align
  `SQLSTATE` mappings (`22012`, `2201B`, `22023`, etc.) with PostgreSQL 16.
- **Permanent PG 16 verification suite (`ISS-3ect`):** ship `scripts/verify-pg-compat.py` (curated
  `pg_regress` differential on `row` and `column` tables including `TRUNCATE`/`RENAME COLUMN`/
  `UNIQUE` DDL checks, SQLancer-style TLP + 4-way `PG16`/`row`/`row+idx`/`column+idx` randomized
  oracle, Hermitage + concurrent `FK`/`UNIQUE`/`ON CONFLICT`/`SAVEPOINT` isolation suite, and
  `pgwire` binary/pipelining/`25P02`/`SQLSTATE` checks) and wire it into `nightly.yml`.

Exit criteria and a protocol are set with the user before the milestone becomes active.
