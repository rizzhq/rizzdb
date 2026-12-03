---
id: ISS-0005
title: "Core SQL parser, binder, executor & DDL/DML"
status: done
depends: [ISS-0001, ISS-0003]
---

# ISS-0005 — Core SQL parser, binder, executor & DDL/DML

## Outcome

Zero-dependency SQL parser/binder/executor covering CRUD, DDL (`CREATE`/`DROP`/ `ALTER TABLE`,
`TRUNCATE`, `CREATE`/`DROP INDEX`), `DataType::Bytes` (`BLOB`/`BYTEA`), `PreparedSql` (`$1,
...`), `WITH` CTEs, derived tables, `[NOT] IN`/`[NOT] EXISTS`/scalar subqueries, joins, `GROUP
BY`/`HAVING`, `ORDER BY`, `DISTINCT`, `LIMIT`/`OFFSET`, `CASE WHEN`, arithmetic, and scalar
functions.

## Specs

Phases [34](../archive/phases/phase-34-sql-frontend.md), [36](../archive/phases/phase-36-oltp-read-path-and-prepared-statements.md), [44](../archive/phases/phase-44-sql-expressions-and-pagination.md)–[47](../archive/phases/phase-47-ctes-and-subqueries.md)
