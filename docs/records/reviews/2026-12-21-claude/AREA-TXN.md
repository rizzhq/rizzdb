# TXN — transaction isolation, MVCC and concurrency: findings

Reviewer area `TXN` (crates `rizzdb-txn`, `rizzdb-sync`, plus the pgwire transaction glue in
`rizzdb-server/src/protocol.rs` and `copy.rs` where it decides transaction behaviour).
Binary under test: `/home/user/rizzdb/target/release/rizzdb-server` (ports 55201–55203, all my
servers are stopped). All reproducers are in `/home/user/rizzdb/docs/reviews/2026-12-21-claude/TXN-*.py`
(need `pip install "psycopg[binary]"`; usage `python3 <script> <port>` against a fresh
`rizzdb-server --data <dir> --listen 127.0.0.1:<port>`). No tracked file was modified; no throwaway
Rust test was needed.

Three of the six confirmed findings (F1, F3, F4/F5) share one root cause: the ADR-0082
"first-statement retry after a lock wait" (`Txn::rollback_to_fresh_snapshot`,
`crates/rizzdb-txn/src/txn/mod.rs:641-675`, driven by `crates/rizzdb-server/src/protocol.rs:2884-2890`).
It silently throws the whole transaction away and restarts it, but (a) the server's notion of
"nothing happened in this transaction yet" (`txn_snapshot_used`) is wrong for several statement
kinds, and (b) the reset of the `Txn` is incomplete. None of this is covered by an issue
(`docs/issues/rphf-*.md` only describes the feature).

---

## F1 — P0 — CONFIRMED — Committed transaction silently loses its `COPY FROM STDIN` rows (atomicity violation)

**Area:** server txn glue / ADR-0082 retry.

**Evidence.** `execute_prepared_sql` retries a statement that hit `WriteConflict` after a lock wait
when `!state.txn_snapshot_used` (`crates/rizzdb-server/src/protocol.rs:2886-2889`) by calling
`tx.rollback_to_fresh_snapshot()`, which does `self.writes.clear(); self.spilled = None; ...`
(`crates/rizzdb-txn/src/txn/mod.rs:641-655`). `txn_snapshot_used` is set only at
`protocol.rs:2748` (streaming SELECT), `:2796` (`COPY ... TO STDOUT`) and `:2882` (successful
ordinary execute). `run_copy_from_stdin` (`protocol.rs:2755-2800`) never sets it for
`COPY ... FROM STDIN`, so after `BEGIN; COPY t FROM STDIN` the transaction still counts as
"first statement not yet run" although it holds acknowledged writes.

**Failure scenario.** Session B: `BEGIN; COPY audit FROM STDIN` (3 rows, server answers `COPY 3`);
`UPDATE acct SET bal = bal - 10 WHERE id = 1` blocks on a row lock held by session A; A commits;
B's UPDATE gets the internal conflict, the server discards B's whole write set (the COPY rows),
re-pins, re-runs only the UPDATE, reports `UPDATE 1`; `COMMIT` succeeds. The transaction is
committed with the UPDATE but without the 3 audit rows. No error, no warning. This is the
standard "load a batch + update a counter/ledger row" pattern.

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-copy-lost-on-lock-retry.py 55201`
(output saved in `TXN-copy-lost-on-lock-retry.txt`):

```
B: COPY status           -> COPY 3
B: UPDATE after lock wait -> ('ok', 1)
B: COMMIT                -> ok
after commit: cl_acct = [(1, 91)]  cl_audit = []
FAIL: transaction committed the UPDATE but lost its 3 COPY rows (atomicity violated)
```

**Note.** The same flag is also not set by the `SAVEPOINT` control command (→ F5). Any future
statement kind that writes without going through `protocol.rs:2882` has the same hole; the flag
should be derived from the `Txn` (non-empty write set / any read done), not maintained by hand
per statement kind.

---

## F2 — P0 — CONFIRMED — Foreign key violated (orphan children) when the child transaction commits through the chunked path

**Area:** commit pipeline / FK enforcement (ADR-0081 chunked commit).

**Evidence.** FK enforcement is optimistic and symmetric: the child records `key_refs` for the
parent keys it asserted, the parent delete checks `ConflictTable::index_referenced_after`
(`crates/rizzdb-txn/src/txn/commit.rs:881-896` → `crates/rizzdb-txn/src/conflict.rs:400-408`).
The normal commit path publishes the child's `key_refs` into the conflict table
(`commit.rs:1048-1057`, `record_with_refs(... self.key_refs ...)`). The chunked path
(`commit_chunked`, `commit.rs:1102-1539`) validates its own `key_refs` against earlier parent
frees (`commit.rs:1342-1366`) but then records only
`section.conflicts.record_chunked(conflict_summary)` (`commit.rs:1469`); `ChunkedCommitConflict`
has `{rows, overflow_tables, key_tables}` and no reference set, and `index_referenced_after`
looks only at the `KeySpace::IndexRef` map. So a parent `DELETE`/key `UPDATE` whose snapshot
predates a chunked child commit never sees the reference. (Also missing in the chunked path, by
reading only: the `key_refs` parent-table liveness/shape check and the ADR-0030 `probed_complete`
check that `validate_and_assign` performs.)

A transaction goes chunked when its write set spilled (> `write_set_spill_bytes` = 4 MiB) — over
pgwire that is an autocommit `COPY` into a table that has FKs (`crates/rizzdb-server/src/copy.rs`
~1466-1485: plain `Txn`, no statement savepoint); via the embedded API any large autocommit
`INSERT`/`UPDATE` (`crates/rizzdb-query/src/sql/ddl.rs:786-792`).

**Failure scenario.** Session B: `BEGIN; DELETE FROM parent WHERE id = 1` (no children yet → allowed).
Session A: autocommit `COPY child FROM STDIN` with 12,000 × 1 KiB rows all referencing parent 1 →
commits. B: `COMMIT` → succeeds. Result: 12,000 committed children whose parent does not exist.
With 10 rows (normal commit path) the same schedule correctly fails B with `40001`.

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-fk-chunked-commit-orphans.py 55201`
(`TXN-fk-chunked-commit-orphans.txt`):

```
copy rows=10: parent-delete COMMIT failed 40001: write conflict in table 38 on key 80000001; parents=[(1,), (2,)] children=10 orphans=0 -> PASS
copy rows=12000: parent-delete COMMIT ok; parents=[(2,)] children=12000 orphans=12000 -> FAIL (FK violated: orphan children committed)
```

Contradicts `docs/postgresql-compatibility.md:50` (FKs "enforced atomically under MVCC",
explicitly including child `COPY`).

---

## F3 — P0 (narrow trigger; permanent index corruption) — CONFIRMED — Stale delete pre-image after a first-statement retry corrupts a bitmap index

**Area:** MVCC write set / derived index maintenance.

**Evidence.** `rollback_to_fresh_snapshot` (`crates/rizzdb-txn/src/txn/mod.rs:641-675`) resets
`writes`, `spilled`, `own_keys`, `indexes`, `key_refs`, `staged_ddl`, `staged_blobs`,
`savepoints`, `undo` — but not `delete_preimages` (`mod.rs:163`), the cache of old row images
captured by `delete_batch`/`delete_rows_where`/`delete_check` under the *old* snapshot
(`crates/rizzdb-txn/src/txn/write.rs` ~1161, 1377, 1481). `prepare_derived_indexes` trusts that
cache when it computes which index entries a `WriteOp::Delete` must remove
(`crates/rizzdb-txn/src/txn/commit.rs:617`). After a retry the cached image can describe a row
version that the transaction (now at a newer snapshot) no longer sees, so the commit removes the
wrong bitmap entry and leaves the real one dangling.

**Failure scenario (deterministic, 3 sessions).** T's first statement `DELETE ... WHERE tag='a'`
captures pre-images for rows 1 and 2, blocks on a lock, and is retried on a fresh snapshot in
which row 1 now has `tag='b'` (so the retried DELETE removes only row 2). T then updates and
deletes row 1 in the same transaction and commits. The delete of row 1 un-indexes it under the
stale value `'a'`; the `'b'` bitmap keeps a bit for a row that is gone. From then on every query
answered through the bitmap index for `tag='b'` fails for every session, permanently:

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-stale-delete-preimage.py 55201`
(`TXN-stale-delete-preimage.txt`):

```
plan: Project [id] | Filter (tag = 'b') | BitmapScan sdp sdp_bm[0] in ('b')
bitmap path  SELECT id WHERE tag='b'      : ('err', 'XX000', 'internal error during statement execution')
bitmap path  SELECT count(*) WHERE tag='b': ('err', 'XX000', 'internal error during statement execution')
full scan    tag || '' = 'b'              : ('ok', [(3,)])
server log: panicked at crates/rizzdb-txn/src/txn/mod.rs:1452:9:
            engine bug: index row RowId(19901) is not visible at 42405
```

Severity note: the schedule is specific (first statement is a multi-row DELETE that waits on a
lock, a concurrent txn moves one of its rows out of the predicate, and the txn later deletes that
row again), but the outcome is a committed, persistent index/table divergence that makes an
access path unusable until the index is rebuilt.

---

## F4 — P1 — CONFIRMED — Spurious `40P01 deadlock detected` for transactions that lock a single row

**Area:** row locks / deadlock detector (ADR-0082).

**Evidence.** `WaitGraph::try_add_wait` (`crates/rizzdb-txn/src/lock_table.rs:209-216`) stores
`waiter -> blockers` where blockers = current holders **plus all waiters queued ahead**
(call sites `lock_table.rs:375, 443, 555`). The edge list is only removed when the waiter itself
is granted/cancelled/ends (`clear_waiter`, `:157,168,186,656,705,720,751`); it is never refreshed
when a blocker gives the lock up. Normally a blocker that releases is a finished transaction, but
`rollback_to_fresh_snapshot` releases the row lock and then re-requests it **under the same
`TxnId`** (`txn/mod.rs:643`; `txn_id` is not renewed). Sequence with one row and three sessions:
C holds, A' queues (`A' -> [C, B]`), C gets the post-acquire conflict and is retried: it releases,
B is granted, C re-queues behind A' and asks for `C -> [B, A']`; `reaches()` follows the stale
edge `A' -> C` and reports a cycle. Nobody is deadlocked — every transaction wants the same single
row. (Plausible second trigger by reading: a waiter that leaves a queue via `lock_timeout` +
`ROLLBACK TO SAVEPOINT` stays in the edge lists of the waiters behind it.)

**Failure scenario.** A hot counter/queue row updated by ≥3 concurrent sessions with
`BEGIN; UPDATE ...; COMMIT` or with the pattern the user guide recommends
(`BEGIN; SELECT ... FOR UPDATE; UPDATE; COMMIT`): most attempts fail with `40P01`. The abort rate
grows with concurrency, so throughput collapses exactly in the case ADR-0082 says it was built
for ("need to wait for it, not retry"). No lost updates were observed (final value == number of
commits), so this is a liveness/usability defect, not a safety one.

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-spurious-deadlock.py 55201`
(`TXN-spurious-deadlock.txt`):

```
BEGIN; UPDATE; COMMIT                      sessions=2 attempts=200 committed=200 final_n=200 errors={}
BEGIN; UPDATE; COMMIT                      sessions=3 attempts=300 committed=272 final_n=272 errors={'40P01': 28}
BEGIN; UPDATE; COMMIT                      sessions=4 attempts=400 committed=246 final_n=246 errors={'40P01': 154}
BEGIN; UPDATE; COMMIT                      sessions=8 attempts=800 committed=187 final_n=187 errors={'40P01': 613}
BEGIN; SELECT FOR UPDATE; UPDATE; COMMIT   sessions=8 attempts=800 committed=171 final_n=171 errors={'40P01': 629}
autocommit UPDATE (simple protocol)        sessions=8 attempts=800 committed=800 final_n=800 errors={}
```

Also visible with extended-protocol autocommit `INSERT ... ON CONFLICT DO UPDATE` (psycopg default
cursor → implicit transaction path): 831 of 1200 attempts got `40P01` in `TXN-anomalies.py`
(`upsert counter`), final counter still correct.

---

## F5 — P1 — CONFIRMED — SQL DML over pgwire is capped at 16 MiB of write set; the ADR-0081 spill/chunked path is unreachable from SQL sessions

**Area:** write-set budget / statement savepoints. (Also hit independently by other reviewers —
see `SQL-dml-16mib-statement-cap.sql`, `DUR-sql-txn-16mib-limit.py`; dedupe as needed.)

**Evidence.** Every `INSERT`/`UPDATE`/`DELETE` on a session transaction runs inside
`with_stmt_savepoint` (`crates/rizzdb-query/src/sql/ddl.rs:17, 411-415`). `maybe_spill_before`
refuses to spill while a savepoint or staged DDL is active (`crates/rizzdb-txn/src/txn/mod.rs`
~815) and `check_write_budget` then rejects at `MAX_RECORD`
(`crates/rizzdb-txn/src/txn/write.rs:88-92`). Over pgwire every statement runs on a session
transaction (implicit or explicit), so the in-memory write set can never spill.
ADR-0081 says the opposite on both counts: "A savepoint is a sequence number in the write set;
rolling back to it masks later entries" and "Transaction size is bounded by disk and
`max_transaction_bytes`, not by memory" (`docs/adr/0081-*.md:30-31, 80`). MS-0039 exit criterion 2
("A 10M-row `UPDATE` and a 10M-row `INSERT ... SELECT` commit within the memory budget") is marked
MET, but was measured through `rizzdb-bench` (embedded `exec_stmt_on_engine`, which has no
statement savepoint, `ddl.rs:786-792`), not through the server. The limit is not mentioned in
`docs/user-guide.md` or `docs/postgresql-compatibility.md`.

**Failure scenario.** `UPDATE t SET v = v + 1` on a 1,000,000-row table of small rows fails; so do
a 30 MiB `INSERT ... SELECT` and an explicit transaction of thirty 1 MiB inserts.

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-sql-dml-16mib-cap.py 55201`
(`TXN-sql-dml-16mib-cap.txt`):

```
autocommit INSERT..SELECT 10000 x 1KiB (~10 MiB): ok rows=10000
autocommit INSERT..SELECT 30000 x 1KiB (~30 MiB): ERR 54000 transaction too large: 16778130 bytes
BEGIN; 30 x INSERT..SELECT 1000 x 1KiB; COMMIT: ERR 54000 transaction too large: 16778130 bytes
1M-row table: UPDATE upd16 SET v = v + 1 WHERE id <= 100000: ok rows=100000
1M-row table: UPDATE upd16 SET v = v + 1: ERR 54000 transaction too large: 16777247 bytes
```

(`DELETE` of the same 1M rows succeeds — delete ops are small.) Side effect worth knowing: because
SQL DML cannot go chunked, the only pgwire route into the chunked commit path (and F2) is
autocommit `COPY` into a table with FKs.

---

## F6 — P2 — CONFIRMED — `ROLLBACK TO SAVEPOINT` after a first-statement retry hits an engine assert (`XX000`)

**Area:** savepoints / ADR-0082 retry.

**Evidence.** The `SAVEPOINT` control command (`crates/rizzdb-server/src/protocol.rs` ~2298) does
not set `txn_snapshot_used`; the retry clears `Txn::savepoints` (`txn/mod.rs:652`) while the
session keeps its own savepoint name → handle mapping. The next `ROLLBACK TO SAVEPOINT s` passes a
dead handle into `Txn::rollback_to`, which asserts (`txn/mod.rs:978`).

**Failure scenario.** `BEGIN; SAVEPOINT s; UPDATE hot_row ...` (waits for a lock, holder commits,
statement is retried); `ROLLBACK TO SAVEPOINT s` → `XX000 internal error`, transaction aborted.
The connection thread panic is caught (`catch_unwind`), the server and other sessions survive, and
the transaction's work is rolled back, so no data damage — but ORMs that wrap statements in
savepoints (Django `atomic`, SQLAlchemy nested) will see internal errors under contention.

**Reproduce.** `python3 docs/reviews/2026-12-21-claude/TXN-savepoint-retry-panic.py 55201`
(`TXN-savepoint-retry-panic.txt`):

```
B: UPDATE after lock wait      -> ('ok', 1)
B: ROLLBACK TO SAVEPOINT s     -> ('err', 'XX000', 'internal error during statement execution')
server log: panicked at crates/rizzdb-txn/src/txn/mod.rs:978:9: engine bug: rollback_to called
            with an invalid, foreign, or already-released savepoint
```

---

## Plausible (code reading only, not reproduced) — all P2

- **P2 / PLAUSIBLE — Table-lock escalation is not atomic against row acquisition.**
  `RowLockTable::acquire_row` (`crates/rizzdb-txn/src/lock_table.rs:330` ff.) checks table locks
  under the `table_locks` mutex only when `active_table_locks > 0`, then inserts into the shard;
  `acquire_table` (`:483` ff.) scans the shards for foreign row holders. The two steps are not
  under a common lock, so a row holder and an exclusive table holder can coexist. FCW at commit
  still protects the data; worst case is an unexpected `40001` where a lock wait was promised.
- **P2 / PLAUSIBLE — Upgrade waiter cancellation drops the lock it already held.**
  `cancel_row_waiter` (`lock_table.rs:717` ff.), when the waiter was granted concurrently with a
  timeout/cancel, removes the holder entry entirely even if the waiter was a Shared→Exclusive
  upgrade (the code comment acknowledges it). A txn that keeps running after `lock_timeout`
  inside a savepoint would believe it still holds the Shared lock.
- **P2 / PLAUSIBLE — `remove_write` on a spilled own-insert has no undo entry**
  (`crates/rizzdb-txn/src/txn/write.rs`, early path inserting `WriteOp::Cancelled`), so a later
  `rollback_to` would not restore the row. Only reachable through the embedded Rust API
  (spilling needs "no savepoint active" at spill time, then a savepoint, then delete of the
  spilled insert, then rollback-to); not reachable from SQL because of F5.
- **P2 / doc — 15-minute read-write transaction age limit is undocumented.**
  `read_write_limit` = 15 min (`crates/rizzdb-txn/src/config.rs:18-29`); every pgwire `BEGIN` is
  read-write (`BEGIN READ ONLY` is rejected), so any session transaction older than 15 minutes
  can lose its pin. Not in `docs/user-guide.md`.
- **Info — locks taken after a savepoint survive `ROLLBACK TO SAVEPOINT`** (PostgreSQL releases
  them). Documented as "savepoint lock retention" in `docs/issues/rphf-*.md`; fine, just a
  behavioural difference.

---

## What looked solid

Black-box (all against the release server, many threads, both simple and extended protocol):

- **Classic anomaly set — `TXN-anomalies.py`: 21 checks, 0 FAIL.** Lost update (2 and N writers),
  update-vs-delete, duplicate PK and duplicate UNIQUE via concurrent INSERT and via UPDATE, dirty
  read, non-repeatable read, phantom within a snapshot, snapshot taken at `BEGIN`, FK parent
  delete vs child insert in both commit orders (normal commit path), child UPDATE to a
  concurrently deleted parent, parent UNIQUE-key update, `ON DELETE CASCADE` vs concurrent child
  insert, child referencing an uncommitted parent, `ON CONFLICT DO UPDATE` counter (360 == 360),
  `ON CONFLICT DO NOTHING`, plain counter (494 == 494), bank-transfer sum invariant over 3,299
  commits. FCW itself held everywhere I pushed on it.
- **Access-path equivalence inside open transactions — `TXN-path-equivalence.py`:** random
  INSERT/UPDATE/DELETE + nested SAVEPOINT/ROLLBACK TO/RELEASE against a Python model, checked
  through PK lookup, ordered index range, IndexCount, Top-N, min/max, unique index, bitmap index,
  `fts_match`, and forced scan (plans confirmed with `EXPLAIN`). Seeds 1–4 (100–150 steps,
  3,000–6,000 rows): 0 divergences. Old and new keys of updated rows, deleted rows, and rows
  restored by savepoint rollback were all answered consistently.
- **Chunked commits:** atomic visibility across paths (`TXN-chunked-atomic-visibility.py`: readers
  only ever saw 0 / 12,000 / 24,000 rows); PK and UNIQUE conflicts between a chunked COPY and a
  concurrent transaction in both commit orders → loser gets `40001`, no duplicates. (Only the FK
  reference recording is missing — F2.)
- **Bulk load gate — `TXN-bulk-load-isolation.py`:** 6 scenarios PASS (open snapshots do not see
  the load; PK/UNIQUE collisions with concurrent txns → `40001`).
- **Transactional DDL — `TXN-ddl-vs-dml.py`: 22 checks, 0 FAIL.** Staged and autocommit
  `CREATE INDEX` (ordered / unique / bitmap / FTS) vs concurrent DML, online builds under 4
  writers (index path == scan afterwards, no missed rows), `DROP COLUMN` / `ADD COLUMN` /
  `DROP TABLE` / `TRUNCATE` vs an open writer (writer gets `40001` / `42P01`), concurrent
  `CREATE TABLE` in two txns (second `40001`), savepoint rollback of DDL, mixed DDL+DML
  transactions with FK and UNIQUE in both orders.
- **Row locks — `TXN-locks.py`:** real 2-txn, 3-txn and upgrade deadlocks detected immediately;
  locks released on disconnect of the holder; a dead waiter does not block the queue;
  `lock_timeout`, `NOWAIT`, `SKIP LOCKED`, `FOR SHARE` compatibility; escalation at 65,000 rows
  acquires and releases. No lock leak found on error/disconnect paths.
- **Ordered publish / read-after-ack:** 0 stale reads after a commit acknowledgement across
  sessions; sequences/SERIAL unique under 8 threads.
- **Long snapshots vs GC — `TXN-long-snapshot-vs-gc.py`:** two long transactions stayed stable
  through 37k writes and 46 `CHECKPOINT`s (server with `--allow-maintenance`).

Code reading:

- `SnapshotRegistry` (`crates/rizzdb-txn/src/registry.rs`): `visible_ts` is loaded and the pin is
  inserted under the same registry lock that `horizons()` takes, so there is no window between
  "read ts" and "pin" for GC to slip through. `gc_inner` (`retention.rs:212-300`) computes both
  horizons under that lock and only ever raises `conflict_horizon` (`fetch_max`).
- `ConflictTable::prune` vs late/upgraded/retried transactions: every RW transaction is pinned
  `ReadWrite` from `begin`; `prune_then_check_liveness` re-checks the pin after pruning, so a
  revoked/too-old RW txn aborts instead of validating against a pruned table.
- Sequencing: validation (`validate_and_assign`) and conflict recording (`sequence`) happen in the
  same COMMIT critical section, so the "prepare outside locks" work is re-validated under the lock
  — no TOCTOU found for rows, PK or UNIQUE keys on the normal path.
- DDL commit FCW (`txn/ddl.rs:2425-2475`): catalog version, `index_version`/`shape_version` and
  `staged_unique_building` checks looked right and matched the black-box results.
- Mutex poisoning is deliberately ignored via `engine_lock`, publish is wrapped in
  `poison_on_unwind`, and the server converts panics to `XX000` per connection; the two panics I
  provoked (F3, F6) did not take the engine down.

## What I covered

`crates/rizzdb-txn`: `lock_table.rs`, `txn/mod.rs` (lock_row, retry, spill, savepoints),
`txn/commit.rs` (whole file), `conflict.rs`, `registry.rs`, `retention.rs` (gc), `lib.rs`
(drain/publish/await_visible/shutdown), `txn/write.rs` (budget, insert/remove/update/delete),
`txn/read.rs` (FK key refs), `txn/ddl.rs` (commit validation only), `accessors.rs`, `config.rs`;
`crates/rizzdb-sync/src/sync.rs`; server `protocol.rs` (transaction state machine, retry loop,
COPY) and `copy.rs` (which COPY shape uses which transaction kind); ADR-0081, ADR-0082 (parts),
MS-0039, the row-lock and chunked-commit issues, the FK/transaction rows of
`docs/postgresql-compatibility.md`.

## What I did not cover

- WAL / fsync / recovery / file formats (out of scope by brief).
- `Durability::Async` vs `Sync` mixing and a failed commit in the middle of the pending queue: not
  exposed over pgwire; read `publish_one`/`drain_or_chunked` only superficially.
- Engine close/shutdown races with background jobs and the Executor/maintenance scheduling.
- `rizzdb-sync` `locks.rs` (rank checker) and `stream.rs` (commit stream); adequacy of the
  loom/shuttle tests.
- Embedded `Connection`/`Engine` API concurrency (only pgwire was driven).
- JSON bitmap index paths and `pg_catalog` in the equivalence tests; `read_at` historical reads.
- The bulk of `txn/ddl.rs` (~3.5k LOC) beyond commit validation; `ALTER TABLE ADD CONSTRAINT`
  races (statement not supported, `42601`).
- The three PLAUSIBLE lock-table items were not turned into reproducers.
