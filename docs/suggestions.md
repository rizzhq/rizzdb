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

- 2026-12-19 (ISS-zk20): bench-smoke --scale quick failed with ROWS CHANGED dml/dml_delete_range_100 during debug --pre-push because dml.json sets budget_ms=3000 while dml_insert_row/dml_delete_range_100 mutate row count; a brief host I/O stall stopped the SQL array early under budget_ms so SELECT count(*) differed between baseline and candidate. Disabling budget_ms (or enforcing full SQL array execution on DML plans / --ignore-timing runs) would make the row-digest check host-speed-independent.
- 2026-12-19 (ISS-spb0): check-closeout.py --pre-push and push ci.yml only run dev (debug_assertions=true) builds, so a #[cfg(debug_assertions)]-gated enum variant (ChunkMode::Unaccounted) broke downstream Deploy demo's --release build; add a fast release cargo check or catch cfg(debug_assertions) drift in --pre-push
- 2026-12-19 (ISS-pgq2): Workflow YAML files (.github/workflows/*.yml) are not syntax-checked by --pre-push or check-scripts.py, so an unquoted trailing colon (peak::) in nightly.yml failed only after push to GitHub Actions.
- 2026-12-19 (ISS-spb0): env!("CARGO_BIN_EXE_*") passes local and push nextest but fails with NotFound inside nightly.yml --archive-file jobs (full, storage-column, lsm-tiny); xtask check-disallowed should flag bare env!("CARGO_BIN_EXE_...") without a NEXTEST_BIN_EXE_* lookup.
- 2026-12-19 (ISS-aysw): Hosted nightly.yml real-fs-crash LazyFS build on ubuntu-latest (CMake 4.2+) failed without -DCMAKE_POLICY_VERSION_MINIMUM=3.5 and required [cache]/[cache.simple] in lazyfs.toml; cache or pin LazyFS build checks so workflow-only CMake/config drift surfaces earlier.
- 2026-12-19 (ISS-5twg): EngineInner::admit_storage's stall loop (storage.rs:1069) lacks the frozen-SimClock break that its slowdown loop already has (storage.rs:945), causing manual-maintenance tests using a plain SimClock with non-zero stall_timeout to spin forever when help() fails under injected I/O errors; adding the same guard or defaulting SimClock::before_wait avoids silent hangs.
