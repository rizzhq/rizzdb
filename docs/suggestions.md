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

- 2026-12-21 (review 2026-12-21): Six P0 defects (ISS-0yxa, ISS-4vcv, ISS-9h31, ISS-p1va, ISS-20c3, ISS-3h51) and the 16 MiB DML cap were invisible to milestone evidence because user-visible exit criteria (MS-0039 criterion 2, COPY, BACKUP) were measured through the embedded API or a single path; require that a criterion about SQL-visible behaviour is measured through rizzdb-server over pgwire and on both the normal and the chunked commit path.
- 2026-12-21 (review 2026-12-21): The cloud review session had no PostgreSQL server, so six sub-reviewers used PostgreSQL knowledge plus SQLite as the oracle and could not run scripts/verify-pg-compat.py; provide a reference PostgreSQL in the cloud environment setup (or a documented one-command install) so independent reviews can use the live differential.
- 2026-12-21 (review 2026-12-21): docs/reviews/README.md limits companion artifacts to py/sql plus compact JSON/text, but a multi-area review naturally produces per-area markdown write-ups (kept here as AREA-*.md) and review scripts are outside scripts/check-scripts.py (ruff reports 221 findings in this directory, 11+ in earlier ones); state whether per-area markdown is allowed and whether reproducers are lint-exempt frozen evidence.
- 2026-12-22 (ISS-0yxa): Under full parallel nextest --profile ci, rizzdb-server::suite implicit_txn::explicit_txn_mixed_ddl_never_commits_prior_dml_{row,column} hit the 5s CI timeout due to CPU contention (passes in ~0.45s in isolation); consider slightly higher per-test timeout or lighter test load in implicit_txn.
- 2026-12-22 (ISS-4vcv): Under full parallel nextest --profile ci, rizzdb::suite facade_and_server::{phase58_persistent_fulltext_index_ddl_dml_reopen_and_crash_rebuild,online_fts_and_json_bitmap_builds_catch_up_concurrent_commits} hit the 5s CI timeout due to CPU contention (pass in ~0.40s in isolation), costing a full --pre-push rerun; consider a slightly higher ci slow-timeout or per-test override for multi-index build/crash tests.
- 2026-12-22 (ISS-20c3): Hosted cloud VM virtualized /tmp fsync stalls pushed StdVfs tests (even single-file checked_vfs::tests::lock_and_exists_are_forwarded at 2.0s alone, and chunked_memory_bound / demo-shop readahead at 4-6s) over the 5s [profile.ci] slow-timeout, costing a full --pre-push rerun; consider a higher ci terminate-after for StdVfs tests or using a dedicated fsync-serialized nextest test-group.
- 2026-12-22 (ISS-3h51): rizzdb-server::suite disk-backed tests (implicit_txn, pgwire_native_array_binary_roundtrip_and_wal_reopen) intermittently hit the 5s nextest --profile ci timeout on 2-vCPU cloud devboxes even with NEXTEST_TEST_THREADS=2, while passing in ~0.35s in isolation (likely combined accept-loop shutdown latency fixed in ISS-0n4r plus /tmp fsync contention).
- 2026-12-22 (ISS-3h51): Cloud devbox lacks PostgreSQL 19 binaries and psycopg, so check-closeout.py --pre-push skips compat-smoke (step 18); adding pg_regress/uuid_timestamptz.sql coverage or installing PG 19 in the devbox would prevent CI round-trips on PG compat regressions.
- 2026-12-22 (ISS-3h51): pgwire_catalog_and_psql_introspection silently skips its live psql E2E sub-block when psql is not installed, causing repeated push CI round-trips for psql 16 catalog queries (pg_publication_rel.prattrs and pg_partition_ancestors table function typing). Preinstalling postgresql-client in devbox setup or asserting every psql meta-command query directly over PgClient prevents blind CI retries.
- 2026-12-22 (ISS-j2xw): rizzdb-bench::fast ltm_oracle_smoke (2.19s standalone) timed out at 5.009s under nextest --profile ci on 2-vCPU devbox during check-closeout.py --pre-push step 14/18; CPU-speed-sensitive 5s cap
- 2026-12-22 (ISS-1vsk): rizzdb-server lacks a SIGTERM/SIGINT graceful shutdown handler (tracked in ISS-g798 / MS-0024), so stopping the server with proc.terminate() can interrupt an in-flight background flush/compaction and leave an unreferenced .run file that read-only offline verify reports as orphan_file. Prioritize ISS-g798 so graceful shutdown drains background tasks and retire queues before exit.
- 2026-12-22 (ISS-1vsk): In nightly.yml, when macos-smoke fails to acquire a GitHub hosted macOS arm64 runner after 15m (status=completed/cancelled), macos-smoke-retry was still skipped despite always() && needs.macos-smoke.result == 'cancelled' — forcing a manual gh run rerun --failed. Investigate GitHub Actions runner-acquisition cancellation semantics or move macos-smoke to a non-blocking / separate workflow so runner shortages do not fail nightly closeout.
- 2026-12-22 (ISS-1vsk): rizzdb-server has no configurable --write-set-spill-bytes override (hardcoded DEFAULT_WRITE_SET_SPILL_BYTES = 4 MiB), preventing scripts/real-fs-crash.py from exercising KIND_TXN_CHUNK WAL spilling under real SIGKILL + LazyFS without sending >4 MiB inline SQL payloads per cycle. Adding a test/server knob would close that real-FS crash gap.
- 2026-12-22 (MS-0042): Milestone closeout required two nightly/CI round-trips because (1) rizzdb-txn::diff lsm_campaign::an_intra_l0_merge_crashed_at_every_operation is excluded from --pre-push and missed the ADR-0081 direct-L0 change in ISS-0yxa, and (2) missing PG 19 / psycopg on the cloud devbox prevented local verification of new wire-OID checks (COALESCE/GREATEST/UNION all-NULL -> TEXT and NULLIF(NULL, 1) -> INT4) before pushing.
