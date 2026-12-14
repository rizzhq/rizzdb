---
id: ISS-29pn
title: "Primary-key fast path and pg_catalog filters resolve names through BindScope"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-zkp7]
split-from: ISS-hdw2
created: 2026-12-14
---

# ISS-29pn — Primary-key fast path and pg_catalog filters resolve names through BindScope

## Goal

The prepared-statement fast paths in `pk_fast.rs` (point, `IN` list, range) match `ColRef`
qualifiers against the table's alias and look column names up in the table definition
themselves (`col_matches_table`, `resolve_fast_path_columns`), and `pg_catalog.rs` pushes
`column = 'text'` filters into catalog reads by reading `ColRef` names. These are copies of the
single-table scoping rule that `BindScope` owns.

Done when both resolve their column references through `rizzdb-sql`'s scope resolution (one
rule for qualifiers, case and unknown columns), with no `ColRef` name read left in them, and
the prepared point, `IN`-list and range lookups keep their cost (perf A/B against the previous
commit).
