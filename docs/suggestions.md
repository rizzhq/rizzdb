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

**Triage at milestone close or ≥ 5 open entries**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close or
once 5 or more open entries accumulate (whichever comes first): the coordinator proposes a
disposition for each open entry (an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason), and the user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that stays
open stays here. The git history holds the closed entries, and the entries up to the first triage
are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-11 (ISS-2wpb): ExtClient in crates/rizzdb-server/tests/suite/pgwire_extended.rs omits set_nodelay(true) on its TcpStream (just like PgClient did before ISS-2wpb), causing ~40ms TCP delayed-ACK stalls per query and pushing tests near the 1s CI warning threshold; set_nodelay(true) there would cut pgwire_extended runtime similarly.
- 2026-12-11 (ISS-c4ve): CREATE TABLE (... UNIQUE ...) starts an async ordered-index build on the brand-new empty table; its IndexReady transition ~2ms later bumps the table schema version and causes sporadic SchemaChanged errors on immediate INSERT/UPDATE (hit in dml_foreign_keys_enforcement_and_persistence and dml_insert_on_conflict_upsert_and_unique_constraints). Making empty-table ordered index creation synchronous in rizzdb-txn (or waiting on newly created empty UNIQUE indexes in CREATE TABLE) would eliminate this race for both tests and real ORMs.
