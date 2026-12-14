---
id: ISS-29pn
title: "Primary-key fast path and pg_catalog filters resolve names through BindScope"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-zkp7]
split-from: ISS-hdw2
created: 2026-12-14
adrs: [ADR-0068]
closed: 2026-12-14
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

## Outcome

- The prepared primary-key shortcuts keep their shape analysis on the parsed statement but
  resolve no names themselves: `rizzdb_sql::key_lookup` (`KeyLookup::analyze`, `resolve`) holds
  the shape and resolves its references at execution with the binder's rules, `resolve_named`
  under the table's qualifier and the binder's `ORDER BY` output-name rule, now one shared
  function (`order_output_hits`) that the binder calls too. A reference that does not resolve
  or a column that is not the key falls back to the full path. `pk_fast.rs` went from 784 to
  404 lines (`col_matches_table`, `resolve_fast_path_columns` and the three AST analyzers are
  gone; `key_lookup.rs` is 318 lines).
- The `pg_catalog` part was not name resolution: `coerce_catalog_oid_literals` converts a quoted
  number compared with a catalog OID column, an emulation of PostgreSQL's `unknown`-typed
  literal for catalog queries only. Removing it needs the general literal rule in the binder,
  a dialect decision for the compatibility review: filed as ISS-g946 (MS-0034).
- New test `prepared_key_lookups_name_columns_as_the_binder_does`: aliases, qualifiers, an
  `ORDER BY` output alias that is not the key, unknown and mis-qualified columns, compared
  with the full path. 13 more check queries return the same rows and errors before and after.
- Verification: pre-push and release differentials passed.
- Performance (callgrind, instructions per query, against ISS-zkp7): 8 point, `IN`-list and
  range queries from −5.0 % to +0.4 %, within noise.
- ADR-0068 amended.

