---
id: MS-0026
title: "PostgreSQL correctness, isolation, and differential verification"
status: planned
created: 2026-12-11
---

# MS-0026 — PostgreSQL correctness, isolation, and differential verification

## Goal

Close the PostgreSQL 16 compatibility, SQL correctness, and wire-protocol defects uncovered by a
live PostgreSQL 16 differential, TLP/4-way metamorphic, Hermitage/concurrent-isolation, and
`pgwire` probe against `rizzdb-server`, and turn that probe into a permanent nightly verification
gate.

Three P0 defects surfaced by the same probe are already tracked by independent review issues
(`ISS-7yc5` concurrent `FOREIGN KEY` dangling references under Snapshot Isolation, `ISS-6y3w` exact
`DECIMAL` literal/predicate evaluation, and `ISS-taen` `ON CONFLICT DO UPDATE` `21000` cardinality
validation). This milestone tracks the remaining non-overlapping defects plus the permanent
PostgreSQL 16 verification suite that gates all of them:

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
  `pg_regress` differential on `row` and `column` tables, SQLancer-style TLP + 4-way
  `PG16`/`row`/`row+idx`/`column+idx` randomized oracle, Hermitage + concurrent `FK`/`UNIQUE`/
  `ON CONFLICT`/`SAVEPOINT` isolation suite, and `pgwire` binary/pipelining/`25P02`/`SQLSTATE`
  checks) and wire it into `nightly.yml` (gating `ISS-7yc5`, `ISS-6y3w`, `ISS-taen`, and all
  milestone fixes).

Exit criteria and a protocol are set with the user before the milestone becomes active.
