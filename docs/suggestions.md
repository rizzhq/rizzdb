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

- 2026-12-23 (ISS-3bhe): compat-smoke.py skips locally when PostgreSQL 19 is absent on the devbox, so a regression in pg_regress/tpch_tiny.sql:336 (TPC-H Q20 nested IN + correlated scalar subquery) was only caught on GitHub CI; consider adding a Rust-native pg_regress smoke test or pre-installing PG in the devbox
- 2026-12-23 (ISS-6tzv): rizzdb-store::lsm::tests::diff::colscan_tests::a_scan_of_columns_small_against_the_cache_leaves_its_chunks hardcoded block_cache = 1/2 of memory_budget and only ran in nightly differentials, missing the ADR-0088 37.5% share change on push CI; consider deriving budget in tests via MemoryShares::from_budget or running colscan_tests in fast tier
- 2026-12-23 (ISS-kgwn): rizzdb-bench::resource::statements_stay_within_the_memory_cap_and_the_deadline (WideRows case 263) hit a transient CPU-contention timeout (3961ms vs 3000ms budget) under 16-way parallel nextest in nightly.yml full; passed immediately on isolated local rerun. Consider giving WideRows slightly more wall-clock headroom or marking the resource test heavy/serial in nextest.
- 2026-12-23 (ISS-kgwn): ci.yml / --pre-push runs whole_engine_sim_smoke only in default row storage mode, so a RIZZDB_STORAGE=column BlobMixed + AllocFailure regression (MemoryBudgetExceeded misclassified as StorageCorrupted) was only caught in nightly.yml storage-column; consider running a 1-seed RIZZDB_STORAGE=column whole_engine_sim_smoke pass in --pre-push / ci.yml.
