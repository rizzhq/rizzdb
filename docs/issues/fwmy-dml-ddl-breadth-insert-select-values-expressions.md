---
id: ISS-fwmy
title: "DML/DDL breadth: INSERT SELECT, VALUES expressions, DEFAULT/CHECK, SAVEPOINT, and embedded transactions"
status: planned
priority: P1
milestone: MS-0020
depends: []
split-from: ISS-ts8q
created: 2026-12-11
---

# ISS-fwmy — DML/DDL breadth: INSERT SELECT, VALUES expressions, DEFAULT/CHECK, SAVEPOINT, and embedded transactions

## Goal

Close the core DML, DDL, and transaction-control gaps hit by real PostgreSQL applications and ORMs
(split from `ISS-ts8q`, incorporating SQL `SAVEPOINT` on top of `TxnSavepoint` introduced in
`MS-0021` / `ISS-njcv`):

- `INSERT INTO ... SELECT ...` and arbitrary expressions in `VALUES (...)`;
- Column `DEFAULT` expressions and table/column `CHECK (...)` constraints persisted in the catalog
  and enforced on writes;
- SQL `SAVEPOINT <name>`, `RELEASE [SAVEPOINT] <name>`, and `ROLLBACK [WORK|TRANSACTION] TO
  [SAVEPOINT] <name>` over both embedded SQL and `rizzdb-server` (used by ORMs for nested
  transactions);
- Uniform `BEGIN`, `COMMIT`, and `ROLLBACK` transaction statements across embedded SQL and
  `rizzdb-server`.
