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

- 2026-12-09 (ISS-w2e6): A cloud session's own instructions name a session branch to develop on, while AGENTS.md says to push to main also from cloud sessions; the review session had to decide which wins. One sentence in AGENTS.md saying that it overrides a session's designated branch (or that it does not) would remove the guess.
- 2026-12-09 (ISS-w2e6): SQL has no statement to force a flush or compaction (CHECKPOINT is not parsed), so checking a storage-dependent result through psql needed a Rust program over Database::checkpoint/compact_table; a SQL CHECKPOINT/COMPACT would let a reviewer or an slt file cover memtable-versus-run differences.
- 2026-12-09 (ISS-gq5e): scripts/check-scripts.py runs 16 Python test suites sequentially and takes ~35-45 s on every scripts/ change (18 s in demo_measure_test.py and 6.5 s in records_test.py); running script test files concurrently or tightening demo_measure_test.py's wait/subprocess overhead would bring script verification under 10 s.
- 2026-12-09 (ISS-xre9): Building -p rizzdb --release and then -p rizzdb-demo-shop --release in the same target directory recompiles rustix, rustls, and the entire rizzdb-* workspace dependency chain twice (3m26s extra on 2 vCPU) because ureq in rizzdb-demo-shop activates additional features on shared workspace dependencies; unifying the minimal rustix/rustls feature set or documenting single-invocation multi-package release builds would avoid double release compiles.
- 2026-12-09 (ISS-n6tr): Running scripts/check-closeout.py --changed (-p <subset>) right after a --workspace build recompiled upstream workspace crates (rizzdb-log..rizzdb, ~45 s + 22 s clippy) because Cargo unifies different crate features under --workspace vs -p <subset>. Checking which optional/dev features diverge across workspace members (or passing a consistent feature set / separate target dir for --changed) would keep the --changed loop genuinely instant even when alternating with --fast/--pre-push.
