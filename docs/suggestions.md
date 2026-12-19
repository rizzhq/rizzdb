# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open
: the date, in parentheses the issue it was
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

- 2026-12-19 (ISS-5qah): rizzdb::suite facade_and_server::sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest_{row,column} hit the 5s [profile.ci] terminate-after (5.01s, 5.04s) under full-workspace StdVfs contention during --pre-push; adding binary_id(rizzdb::suite) to the threads-required=2 override in .config/nextest.toml (or shrinking its checkpoint/row count) would prevent contention timeouts.
- 2026-12-19 (ISS-9ae0): Cold --pre-nightly on a 2-vCPU cloud devbox spent 9m13s compiling release-checked and hit the 600s hosted command cap partway through step 1/3 (33/149 slow tests), requiring a second run (139.9s warm); extending --build-only / --no-build from --differentials to --pre-nightly would avoid the 600s cold-build cutoff.
- 2026-12-19 (ISS-218m): Direct cargo/nextest invocations without CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-fuse-ld=mold' invalidate check-closeout.py's warm target/ cache and trigger a full workspace rebuild on Linux x86_64 devboxes; documenting the exact env var in AGENTS.md or exposing a small helper/subcommand in check-closeout.py would avoid accidental cache misses.
