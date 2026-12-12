---
id: ISS-rqyp
title: "Preserve case for quoted savepoint names in rollback and release"
status: done
priority: P0
milestone: MS-0027
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-rqyp — Preserve case for quoted savepoint names in rollback and release

## Goal

A successful ROLLBACK TO can preserve a write the caller explicitly rolled back.
Inside BEGIN, insert 1, SAVEPOINT "A", insert 2, SAVEPOINT "a", insert 3, ROLLBACK TO "A",
then COMMIT. An independent reader sees 1 and 2 on both layouts. PostgreSQL 16.2 retains
only 1. See [Astra's probe](../reviews/2026-12-12-astra/probe.py).

Normalize unquoted names once at parsing and retain the decoded case of quoted names.
Use that identity for save, release and rollback. Preserve stack semantics when equal
names shadow one another.

## Behavior

- **Parse-time normalization (`pgwire` and embedded SQL):**
  - Unquoted savepoint identifiers fold ASCII uppercase to lowercase once at parse time
    (`SAVEPOINT A` → `"a"`, matching `a` and `"a"`).
  - Double-quoted savepoint identifiers unescape `""` → `"` (rejecting empty `""`, unterminated
    quotes, or unescaped trailing tokens) and retain exact case (`SAVEPOINT "A"` → `"A"`,
    distinct from `"a"` and `a`).
  - `split_statements` respects double-quoted identifiers so quoted names containing `;` or
    comment markers do not split mid-identifier.
- **Savepoint stack identity (`SessionState` and embedded `Connection`):**
  - `SAVEPOINT`, `RELEASE`, and `ROLLBACK TO` compare normalized names byte-for-byte without
    lowercasing on the stack.
  - Equal normalized names continue to shadow earlier entries (`rposition` selects the most
    recent match), `RELEASE` truncates from the matched entry upward, and `ROLLBACK TO` keeps
    the matched entry active while discarding newer nested savepoints.

## Tests

Exercise distinct quoted names, unquoted A and a, mixed quoted and unquoted spellings,
escaped quotes, release of the inner name, repeated rollback and rollback after an error.
Check the rows from another session after commit and again after reopening on both layouts.

## Outcome

Delivered as specified:
- Normalized unquoted savepoint names once at parse time (`to_ascii_lowercase()`) while preserving
  exact decoded case and `""` quote escaping for double-quoted names across both `pgwire`
  (`crates/rizzdb-server/src/protocol.rs`: `parse_savepoint_ident`, UTF-8-safe
  `strip_leading_keyword`, and double-quote-aware `split_statements`) and embedded SQL
  (`crates/rizzdb-sql/src/parser.rs`: `parse_savepoint_name`).
- Switched savepoint stack lookups in `SessionState` (`crates/rizzdb-server/src/protocol.rs`) and
  embedded `Connection` (`crates/rizzdb/src/lib.rs`) to exact byte-for-byte identity on the
  parse-normalized name, preserving shadowing, `RELEASE` truncation, and `ROLLBACK TO` retention.
- Added end-to-end regression tests across `row` and `column` layouts, independent readers, and
  on-disk restart in `crates/rizzdb-server/tests/suite/implicit_txn.rs` (Simple Query & Extended
  Query, distinct `"A"`/`"a"`, unquoted `A`/`a` shadowing, mixed spellings, escaped quotes,
  semicolons, spaces, keywords, multi-byte UTF-8, inner `RELEASE`, repeated rollback, error
  recovery, and malformed inputs) and `crates/rizzdb/tests/suite/session_and_metrics.rs`.
- Independent fresh-subagent adversarial review caught a UTF-8 char-boundary slicing bug in
  `strip_leading_keyword` and unquoted identifier validation divergence; both were fixed and
  covered by regression tests.
- **Verification gate:** `scripts/check-closeout.py --fast` (1,458 passed, 0 failed),
  `scripts/check-closeout.py --pre-push`, live PostgreSQL 16.16 `scripts/verify-pg-compat.py`
  (361/361 passed), and live Astra `probe.py` against PG 16.16 (`savepoint` and `unquoted` match
  PG 16.16 across `row` and `column`); push CI watched via `scripts/watch-ci.py`.
