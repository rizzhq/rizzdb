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

- 2026-12-20 (ISS-tqcm): nextest ci profile slow-timeout hit 4 rizzdb-server pgwire_basic tests (5.6-14.2s) under full-workspace parallel CPU load even though all 4 finish in 0.09-0.27s individually; consider raising per-test slow-timeout or capping rizzdb-server::suite test concurrency in .config/nextest.toml
- 2026-12-20 (ISS-6bgk): validate_skip_tags in scripts/pg_regress_runner.py only checks that planned:ISS-XXXX files exist on disk, not that the referenced issue is still open; stale planned:ISS-bkqg/ISS-hxbe tags survived after those issues closed without failing records.py check or pg_pci_scorecard.py; check issue frontmatter status != done in validate_skip_tags so resolved skips are caught automatically
- 2026-12-20 (ISS-6bgk): crates/rizzdb-server/tests/suite/pgwire_basic.rs had a pre-existing ServerConfig::default() (binding hardcoded port 127.0.0.1:5432) that collided with a second ServerConfig::default() test under parallel CI nextest (Address already in use, causing a CI round-trip); add a test-only helper or xtask check requiring listen_addr 127.0.0.1:0 in rizzdb-server integration tests
- 2026-12-20 (ISS-hxbe): rizzdb-bench::resource push-CI smoke only runs SMOKE_WIDE_CASES (0,1,2,6), so a 20x per-batch heap undercharge in WITH RECURSIVE escaped push CI and only failed in nightly.yml across full/storage-column/lsm-tiny (causing a full nightly round-trip); add a pinned WITH RECURSIVE / LargeInputs smoke case to resource smoke
