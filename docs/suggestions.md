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

- 2026-12-18 (ISS-gb38): Seven rizzdb-server::suite tests and chunked_memory_bound hit the 5 s profile.ci terminate timeout under transient 4-vCPU contention during pre-push, then passed in 35.8 s on retry; consider checking whether rizzdb-server::suite TCP tests or chunked_memory_bound need lighter debug fixture sizes or a higher terminate timeout.
- 2026-12-18 (ISS-bxvb): check-closeout.py --pre-push only runs default cargo doc (without --all-features), so broken or private intra-doc links inside #[cfg(feature = "testing")] items (such as reference.rs and table.rs) pass --pre-push and would only fail nightly.yml unless checked manually; running cargo doc --workspace --no-deps --all-features in --pre-push (or push ci.yml) would catch feature-gated rustdoc regressions locally.
- 2026-12-18 (ISS-tfnm): slow_read_queries_fail_past_the_query_memory_limit in crates/rizzdb/tests/suite/facade_and_server.rs is skipped by push ci.yml (--profile ci) and only runs in nightly.yml, so an obsolete pre-spill MemoryBudgetExceeded assertion on GROUP BY / COUNT(DISTINCT) was missed until milestone closeout
- 2026-12-18 (ISS-tfnm): rizzdb-sqlbench reports query latencies rounded to 3 decimal places (1 us resolution), so a 6-7 us query like sql_pk_point jumps by +14.3% to +16.7% across a single rounding step and trips bench-smoke.py's 10% gate even with -0.2% callgrind instructions; printing 4-5 decimals (or microseconds) would avoid false-positive sub-ms regressions
- 2026-12-18 (ISS-myfz): Wide-row spill heap blowups (retained SpillFile write buffers across 64 Grace join partitions and uncapped OUT_BATCH_ROWS wide-row spill batches) were caught only in nightly.yml's rizzdb-bench::resource, requiring two 20-minute hosted nightly round-trips during milestone closeout; keeping a fast wide-row spill heap/batch-bound test in push ci.yml avoids late nightly-only discoveries.
- 2026-12-18 (ISS-3mvv): ADR-0090 (PK as ordered unique index) and ISS-eb22 (evictable metadata in BlockCache) broke 16 nightly-only slow tests across rizzdb-log, rizzdb-lsm, rizzdb-txn, and rizzdb-bench that hardcoded IndexId::ZERO/IndexId::new(1), CatalogChange::CreateTable, ordered-index count == 1, or exact data-only BlockCache bytes; none ran in push ci.yml (--profile ci), causing repeated 20-minute nightly closeout round-trips. Avoid hardcoding raw IndexId literals in tests and consider a milestone-closeout local --no-fail-fast slow-tier check before triggering hosted nightly.yml.
- 2026-12-19 (ISS-jxpv): RIZZDB_STORAGE=column and RIZZDB_LSM_TINY=1 run only in nightly.yml, so a HashJoin probe-headroom spill bug and three dictionary-encoding test-sizing mismatches in rizzdb-query::fast were missed until nightly closeout; running rizzdb-query::fast under both env vars takes ~1.5 s in release-checked and catches storage-mode regressions locally.
- 2026-12-19 (ISS-3mvv): nightly.yml runs nextest under [profile.default] with fail-fast enabled, so full, storage-column, and lsm-tiny aborted at the first failing test (e.g. test 70/1205 or 78/2044) and hid downstream failures across five 20-minute nightly closeout runs; setting fail-fast = false (or passing --no-fail-fast in nightly.yml, matching [profile.ci] and [profile.differentials]) would surface all failures in a single nightly run.
