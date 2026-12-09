---
id: ISS-xre9
title: "Independent project review by Carbon"
status: done
priority: P1
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-xre9 — Independent project review by Carbon

## Goal

Conduct a deep, first-principles independent technical evaluation of the entire RizzDB repository
at `38b1a84` (without consulting prior reviews in `docs/reviews/` or `docs/archive/reviews/`),
covering architecture, storage/durability/MVCC invariants, secondary indexes, SQL planning and
execution, resource bounds, `pgwire` and application servers, benchmark fairness, and verification
blind spots, with live release-build reproductions for headline defects, and publish it under
`docs/reviews/2026-12-09-carbon.md`.

## Outcome

Published Carbon's independent whole-project technical review in
[docs/reviews/2026-12-09-carbon.md](../reviews/2026-12-09-carbon.md):

- **Baseline & release measurements (`38b1a84`):** Verified `135,846` production Rust LOC (`105,420`
  core engine + `30,426` apps/bench), `99,732` test LOC, `0` engine/app `unsafe` blocks, `4`
  direct / `17` total external crates on `rizzdb --no-default-features`, release binary sizes
  (`15 MiB` `rizzdb-server` / `rizzdb-otel`, `21 MiB` `rizzdb-demo-shop`), and a clean cold
  `scripts/check-closeout.py --pre-push` run (`1,476 / 1,476` tests passed in `306.6 s` on 2 vCPU).
- **Structural diagnosis & live reproductions (`D1`–`D12`):** Contrasted the deterministically
  verified storage/MVCC core (`MS-0001`–`MS-0004`) against newer feature seams (`bulk_load`, `.fts`
  and `.jbm` sidecars, `JsonShredded`, the 5-way SQL evaluator split, `pgwire`, and triplicated HTTP
  servers), with 12 live release-mode reproductions including `JsonShredded` `u64 > i64::MAX` lossy
  float corruption (`D1`) and parent-path `NULL`s (`D2`), `JsonBitmap` false negatives (`D3`),
  post-`DROP COLUMN` join pushdown (`D4`), concurrent `bulk_load` duplicate primary keys (`D5`),
  `RowCache` first-entry invalidation race (`D6`), `.fts`/`.jbm` lifecycle/async-crash/swallowed-CRC
  and `Database::fts_search` schema-evolution panic (`D7`), `NULLIF` release panic and silent 10×
  mixed-scale `Decimal` corruption across `vec_expr` and `expr_eval` (`D8`), `QueryMemoryPool`
  bypasses and large-table `TRUNCATE` failure (`D9`), CTE/DDL-default/stemmer/Unicode SQL & FTS
  gaps (`D10`), `Database::close` lock retention and `pgwire` `BACKUP TO` / `ROLLBACK TO SAVEPOINT`
  / `SERIALIZABLE` / `25P02` / BSD `O_NONBLOCK` bugs (`D11`), and `overlayfs` `O_RDWR` WAL reads +
  dead `otel_logs` indexes (`D12`).
- **Verification gate:** Cold `scripts/check-closeout.py --pre-push`, uncached
  `XTASK_NO_CACHE=1 cargo xtask check-disallowed`, `scripts/records.py check`, plus hosted push CI
  (`scripts/watch-ci.py`).
