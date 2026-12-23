# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close: the
coordinator proposes a disposition for each open entry (an issue, a change of the process or the
tooling, merging it with another entry, or dropping it with a reason), and the user decides. The
commit that applies the decisions deletes those entries and names in its message where each one
went. An entry that stays open stays here. The git history holds the closed entries, and the
entries up to the first triage are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-23 (ISS-919z): CI fast failed on write_overlay_metamorphic_spill_equivalence_all_access_paths with NotCovered because create_ordered_index builds asynchronously and wait_index_ready(ord_ix) was omitted (masked on fast local devbox). Also add a lint or test-helper guard so tests creating ordered indexes wait for readiness deterministically.
- 2026-12-23 (ISS-svf9): CPU-speed-sensitive test flake: rizzdb-query::fast sql::json_facets::json_path_operators_typed_extractors_cast_and_expr_group_by failed once during pre-push with WriteConflict { table: TableId(1), target: Row(RowId(0)) } on CREATE TABLE categories (line 32), because execute_sql does not retry DDL WriteConflict when a concurrent background index/jbm catalog publish from the preceding CREATE TABLE products (with JSON column) / CREATE INDEX advances the catalog version.
- 2026-12-23 (ISS-kcbg): search_path resolution was duplicated across pg_catalog.rs, bound.rs, ddl.rs, and copy.rs, so fixing schema-first shadowing in CatalogReader::resolve_relation (ISS-w9m1) left DML, DDL, and COPY bypassing view/table/sequence shadowing until two re-audit passes caught them (ISS-mh4r, ISS-kcbg); consolidate object resolution across tables, views, and sequences into one shared helper so all SQL/DDL/COPY paths share a single source of truth.
- 2026-12-23 (ISS-7rsz): Hosted 600s non-daemon command cap was repeatedly hit while watching ~24m nightly.yml runs and nearly hit by check-closeout.py --pre-nightly --build-only (579.5s); also nightly-only regimes (lsm-tiny sim and TSAN) caught two pre-existing bugs (ISS-t4he, ISS-7rsz) only at milestone closeout. Adding a fast cross-segment verify/concurrency smoke in ci.yml and documenting --pre-nightly --build-only/--no-build split or watch-ci resume ergonomics would reduce closeout round-trips.
- 2026-12-23 (ISS-w9m1): crates/rizzdb-query/src/sql/mod.rs testing-only agreement::described_if_rows opened a fresh read-only txn without entering statement.shared(), causing panics only under --features testing when custom search_path was active; route testing-only agreement checks through a shared helper that always inherits Statement context.
