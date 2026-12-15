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

- 2026-12-14 (ISS-4gts): The MS-0029 rizzdb-sqlbench schema, data generator and plan are not in the repo, so the MS-0032 same-host A/B had to recreate an equivalent 50k-row items suite by hand; store the bench suites (schema/after/plan/generator) used by milestone perf criteria under a tracked path (e.g. crates/rizzdb-bench/suites/) so the closeout A/B reruns exactly the same queries.
- 2026-12-14 (ISS-1mda): Running one tests/pg_regress file locally in a cloud session needed two undocumented workarounds: pip install psycopg[binary] (verify-pg-compat.py exits without it) and running the script as a non-root user because initdb refuses root (useradd + su). docs/testing.md could give the one-file local command (--pg-regress-file, --pg-bin, --expect-pg-major) and the script could drop privileges or print the fix when run as root.
- 2026-12-14 (ISS-gkw3): rizzdb-query sql::json_facets::facet_rows_bitmap_bucket_pruning_pk_walk_and_eq_prefixed_ordered_walk failed once in a full 'cargo nextest run -p rizzdb-query -p rizzdb-sql -p rizzdb-server --profile ci' ([column] expected <= 16 fetched, got 2705) and passed 3/3 alone: a timing-sensitive rows-fetched bound under parallel load.
- 2026-12-14 (ISS-gkw3): Code that cites a new ADR fails check-disallowed until the ADR file exists, which cost one pre-push round; the issue-work flow in development-process.md could say to create the ADR (scripts/records.py adr new) before the first code comment that cites it.
- 2026-12-14 (ISS-d931): Memory-budget SQL tests silently pass when rows are identical or small: the first FREE_BYTES (256 KiB) of a query are never charged, and identical Text values are dictionary-encoded so their bytes never reach the pool. docs/testing.md should say budget tests need distinct payloads well past FREE_BYTES.
- 2026-12-14 (ISS-d931): Sub-50 us benchmark medians on the 2-vCPU devbox swing +-30% between alternations (j_limit_order 35-70 us); a callgrind instruction count (valgrind is installed) settled the A/B. docs/development-process.md Measurements could name callgrind as the tie-breaker for micro-latency A/B on noisy hosts.
- 2026-12-14 (ISS-d931): Local per-crate nextest (-p rizzdb-query -p rizzdb-sql -p rizzdb-server) missed the rizzdb facade's EXPLAIN ANALYZE tests, found only by --pre-push. docs/testing.md could list which crates' suites cover SQL plan text (rizzdb facade) so targeted runs include them.
- 2026-12-14 (ISS-k0cf): check-disallowed wants the '// whole-read:' marker on the line right above the call; inside a method chain rustfmt leaves it above the chain's first line, so fmt-clean code failed pre-push once. Accept the marker anywhere in the enclosing statement, or say in the lint message to bind the read to its own let.
- 2026-12-14 (ISS-h7w8): Callgrind instruction counts of one bench binary vary up to ±4% between runs (e.g. pk_lt_50 196k-211k), so one (21-1)/20 run per side can show a false regression; A/B instruction comparisons need the median of several interleaved runs, and the performance protocol does not say so.
- 2026-12-14 (ISS-4k7w): A cloud worker restart killed a background check-closeout.py --differentials run mid-compile with no trace in its log (it just stopped after 'Compiling'); the gates had to be rerun from scratch. check-closeout.py could write a final status line (or a pid/heartbeat file) so a killed run is distinguishable from a running one.
- 2026-12-14 (ISS-062p): Two nightly runs (52623f1, c0f26a2) failed on regressions that pre-push could not see: the pg-compat join-aggregate path and the rizzdb-sqlbench bin test query_memory_limit_enforces_pool_cap_during_plan_execution run only in nightly.yml. Consider running bin-target unit tests of rizzdb-bench and a short pg-compat smoke in the push ci profile.
- 2026-12-14 (ISS-062p): Blind-audit subagents were refused when writing report.md into the scratchpad audit directory, so the coordinator had to condense their hand-back text into reports by hand; the audit protocol should name a report path the agents are allowed to write.
- 2026-12-14 (ISS-kff7): Records CI rejects a commit whose subject names a planned issue (it must be started first), but nothing local flags it before push unless the full pre-push runs; docs-only commits that file and name new issues skip pre-push in practice. A commit-msg check (or records check reading the pending subject) would catch it locally.
- 2026-12-14 (ISS-ft80): Perf A/B for FTS and JSON pushdowns has no bench dataset: the sqlbench plans (items table) contain no JSON column or full-text index, so each pushdown change needs an ad-hoc dataset and plan built by hand. Add a small JSON + FTS dataset and plan to rizzdb-bench.
- 2026-12-14 (ISS-ft80): rizzdb-sqlbench returns no rows for EXPLAIN / EXPLAIN ANALYZE statements, so a plan check (which pushdown or scan was chosen) cannot be scripted against a bench database; it needs a test or the server.
- 2026-12-14 (ISS-ft80): Calling a VirtualReader-wrapping path (pushdown run) from the generic exec_bound_select recursed in monomorphization (E0275 overflow on Reader for VirtualReader<VirtualReader<...>>); the error names no call chain. A note in the code (or a dyn Reader seam) on which entry points may wrap the reader would save the bisect.
- 2026-12-14 (ISS-xdq4): Per-crate local iteration (cargo build / nextest -p) does not run clippy, so a clippy-only lint (arc_with_non_send_sync) surfaced only in --pre-push and cost a full rerun; a fast 'clippy -p <changed crates>' step in the documented inner loop would catch it
- 2026-12-14 (ISS-29pn): Splitting a planned issue: the split commit names the parent (subject must end with an issue id), so the parent must be 'issue start'ed first, but 'issue new --split-from' does not say so; records check flagged it only at the next pre-push, after the commit was pushed and its Records CI run failed
- 2026-12-14 (ISS-xyhn): rizzdb-sqlbench runs DML plans against the given --dir in place, so a DML A/B mutates the shared bench database and the 21-minus-1 repeat subtraction swings by +-100% (flushes, compaction); a --copy-dir (fresh copy per run) option or a note in docs/references.md would make DML A/B reproducible
- 2026-12-15 (ISS-hdw2): Adding an xtask rule means editing a fixed-length array type ('[(&str, &[&str], Rule); N]') in the fixtures test; a pre-push clippy round-trip caught the stale length. Use a slice (&[..]) so a new rule needs no count edit
- 2026-12-15 (ISS-twgj): Inserting a new fn between an #[allow(clippy::disallowed_methods)] attribute and the fn it covered silently moved the allow; cargo check passes and only the pre-push clippy step caught it. Trailing-comment allows on functions are easy to displace; prefer allows scoped to the statement (as at the other Instant::now sites).
- 2026-12-15 (ISS-05x7): Locating which layer materialized wide rows took ad-hoc gdb stack sampling of a release server at peak RSS (the first guess, the batch stream, was wrong). A small scripts/ helper that runs a statement against a release server and dumps the connection thread's stack once RSS crosses a threshold would make memory-bound findings faster to localize.
- 2026-12-15 (ISS-sq0b): Changing CatalogEntry.def to Arc<TableDef> broke the --cfg loom build of rizzdb-txn (catalog.rs and index/loom_tests.rs), which only nightly.yml compiles; the break was found two nightly runs later at milestone closeout. A 'cargo check --cfg loom' of the loom crates in the push ci profile (or in check-closeout --pre-push) would catch cfg-gated test code when a shared type changes.
- 2026-12-15 (ISS-twgj): The portal shape check (0A000) passed every local and push-CI test but failed four SQLAlchemy numeric tests in nightly orm-compat: no local or push test describes a portal whose rows carry another numeric typmod than its description. verify-orm-compat.py runs locally in ~40 s against a debug server once psycopg and sqlalchemy are installed; docs/testing.md could name it (and pg-compat) as the local check for any pgwire protocol change.
- 2026-12-15 (ISS-7jy8): Planning a multi-milestone restructuring needed a throwaway script to create 31 issues and 6 milestones one records.py call at a time and then fill each Goal by hand; a batch form (e.g. `issue new --from plan.toml`) would make re-planning cheaper.
