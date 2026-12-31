# ADR-0085 — Resource oracle: generated statements under a hard allocator cap and a deadline

- **Status:** accepted
- **Created:** 2026-12-15
- **Amends:** [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md)
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md)

## Context

The query memory pool ([ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md)) and the statement timeout bound what one statement may hold and
how long it may run, but only hand-written cases checked them, and audits kept finding
statements past them: row-reading chunks bounded only by rows (wide rows read whole), left-deep
conjunctions and composed derived-table expressions that overflow the stack or grow
exponentially. A pool charge is an estimate made where an operator remembers to charge, so a
test that only reads the pool cannot see memory nobody charged; only the allocator sees all of
it.

## Decision

1. `crates/rizzdb-bench/tests/resource/` is the resource oracle. Its test binary installs
   `CountingAlloc` ([ADR-0028](0028-counting-allocator-for-rizzdb-memory.md)) as its global allocator.
2. A database is created with a query memory pool of 8 MiB, a statement timeout of 1 s, no
   background workers and a 16 MiB engine memory budget; a fixture of 96 rows of 1 MiB text and
   a narrow 2,000-row table is loaded, checkpointed and read once by every read path, so the
   caches hold what they keep before the first statement.
3. Each statement runs on a thread with `std::thread`'s default 2 MiB stack (a server
   connection's), with the allocator's hard cap set to the live heap at its start plus six
   times the pool (48 MiB). DML runs in a transaction that is rolled back.
4. The statements: six pinned reproducers of the known defect classes (a full scan, a key range
   and a range `DELETE` of wide rows; 6,000 conjuncts; six levels of `x + 1 + …`; thirty levels
   of `x + x`), then generated ones from the seed: wide-row reads and DML, long `AND` / `OR`
   chains on every plan shape, nested derived tables, deep and wide expressions, inputs and
   results far larger than the pool. 400 cases per seed, four seeds per run, row storage for
   even seeds and column storage for odd ones.
5. Findings: a crash (a stack overflow, an abort, a panic), an allocation past the cap (the
   process aborts with Rust's allocation-failure message), or a statement that ends more than
   2 s after its timeout. The cases run in a child process (the test binary re-run on its
   `child_entry` test); when the child dies the parent records the case it was running and
   starts a new child at the next case, so one run reports every finding, each with its SQL and
   a one-line reproduction (`RIZZDB_SEED=… RIZZDB_RESOURCE_CASE=… cargo nextest run
   --cargo-profile release-checked -p rizzdb-bench --test resource`).
   `RIZZDB_RESOURCE_UNCAPPED` measures without the cap and `RIZZDB_RESOURCE_SQL` measures
   statements of one's own on the same fixture.
6. A statement's error (`MemoryBudgetExceeded`, `QueryCancelled`, a limit) is a pass: the oracle
   checks the bounds, not the results (the differentials and [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md) check those).
7. The oracle runs in the default nextest profile (`nightly.yml`'s full suite) and alone
   (`threads-required = "num-test-threads"`), so other tests do not delay its statements.

## Alternatives considered

- **Assert the pool's charges:** misses memory no operator charged, which is what every found
  overrun was.
- **Run against `rizzdb-server` and watch its RSS:** RSS includes the allocator's retained pages
  and the server's other connections; the counting allocator is exact and per statement.
- **One process for all cases:** the first stack overflow or cap overrun would end the run and
  hide every later finding.
- **A cap at the pool itself:** a statement legitimately holds a chunk being read, the rows of
  its write set (bounded by the transaction size limit, 16 MiB) and decoded blocks; measured,
  range DML holds about 34 MB and reads at most about 22 MB, independent of the input size, while
  the defects found go to hundreds of megabytes or grow without a bound.

## Consequences

- Defect classes found: on the parent commits of their fixes the oracle reports wide rows read
  whole, stack overflows on long conjunctions and on composed derived tables, and an
  exponentially composed expression past the cap. On the engine it was added to, it found two
  more wide-row reads: a key-range cursor's first batch of 256 rows and a column group's slice
  sized by rows only (both now bounded, [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md)).
- The cap and the deadline grace are fixed constants; a slow machine can only make a statement
  later, so a `late` finding on a loaded host is checked again before it is filed.
- Revisit the cap multiple when the transaction size limit or the chunk bounds change.

## Amendments

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Pairs the hard-cap resource oracle with the `N`-vs-`4N` allocator Drift Oracle (`delta_tracked >= 0.75 * delta_actual`).
