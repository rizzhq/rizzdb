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

- 2026-12-20 (ISS-33jz): ci.yml push paths omit docs/postgresql-compatibility.md even though crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs embeds it via include_str!, so docs-only edits to that file bypass push CI and only fail on the next code push or nightly
- 2026-12-20 (ISS-hn93): verify-pg-compat.py and verify-orm-compat.py silently reuse a stale target/debug/rizzdb-server binary if present instead of checking mtime or rebuilding, which can test pre-edit server behavior; defaulting to cargo build (with --no-build to skip) or warning when sources are newer would avoid stale runs.
- 2026-12-20 (ISS-208r): nightly.yml closeout caught three regressions missed by --pre-push (scripts/test-pg-drivers.py Rust tokio-postgres/sqlx harness expecting i64 for INT4 after ISS-hn93, rizzdb-txn::diff schema_evolution::rejected_ddl_changes_nothing expecting InvalidSchema instead of NullViolation after ISS-208r, and rizzdb-bench::resource DeepExpressions/Conjunctions OOM+timeout because vector.rs only handled Int64/Float64 and fell back to cloning/row-eval for Int16/Int32/Float32), plus a ~1-in-37 LazyFS flake from tempfile prefix ending in '-' hitting LazyFS strcasestr('-o'); running a quick Rust driver smoke and smoke resource/diff check in --pre-push would catch wire/DDL/vector regressions before nightly.
- 2026-12-20 (ISS-208r): scripts/watch-ci.py exits 5 on the previous failed nightly.yml run even when a newer workflow_dispatch nightly.yml for HEAD is already queued/in_progress; checking for an active nightly run on HEAD (or skipping exit 5 when HEAD has an in-progress nightly) would avoid false-alarm exit 5 noise during milestone closeout.
- 2026-12-20 (ISS-208r): Corruption-injection tests that open DatabaseConfig::embedded() (background maintenance workers enabled) can race with db.close().unwrap() when a background worker reads the intentionally corrupted file first (caused an extra 20-minute nightly.yml round-trip in facade_and_server.rs, fixed in e3095b1); auditing corruption tests to set workers: 0 unless specifically testing background workers would eliminate similar flakes.
