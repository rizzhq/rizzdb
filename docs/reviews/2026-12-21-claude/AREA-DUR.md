# DUR — durability, crash recovery, on-disk integrity (review 2026-12-21, tree 77ade1a)

Reproducers and evidence: `/home/user/rizzdb/docs/reviews/2026-12-21-claude/DUR-*`.
Server binary used: `/home/user/rizzdb/target/release/rizzdb-server` (default configuration unless stated).

| # | Sev | Title | Status |
|---|-----|-------|--------|
| DUR-1 | **P0** | A plain autocommit `COPY` (chunked commit that spills the memtable mid-commit) panics the engine, and the database then panics on every open — also reached by crash recovery after a `SIGKILL` | CONFIRMED |
| DUR-2 | **P0** | `BACKUP TO` acknowledges a backup that cannot be opened: WAL segments holding the chunks of a chunked commit are not exported | CONFIRMED |
| DUR-3 | P1 | Orphan `TXN_CHUNK` frames + transaction-id reuse after a quiet reopen make the database unopenable after a later acknowledged chunked commit (non-preallocated WAL only) | CONFIRMED (engine level, SimVfs) |
| DUR-4 | P2 | `rizzdb-server verify` ("offline check") is not read-only: it runs full recovery, rewrites the directory and deletes the WAL it was asked to check | CONFIRMED |
| DUR-5 | P2 | Recovery outcome is never surfaced: a discarded WAL tail (torn / truncated / zeroed, i.e. lost acknowledged commits) produces no log line, no `lost-*` file and `VERIFY OK` | CONFIRMED |
| DUR-6 | P2 | SQL DML above 16 MiB still fails with 54000 — ADR-0081's chunked path is only reachable through autocommit `COPY` | CONFIRMED |
| DUR-7 | P2 | `COPY` fails with 40001 "table N changed shape" when an unrelated table is created concurrently | CONFIRMED (side observation) |
| DUR-8 | P2 | User guide documents bare `COMPACT;`, the parser requires a table name | CONFIRMED |
| DUR-9 | — | SimVfs crash model: "process killed, OS survives" is practically never sampled for multi-sector unsynced tails | observation |

---

## DUR-1 (P0, CONFIRMED) — chunked commit that splits across two L0 runs panics; the database never opens again

**Area:** rizzdb-txn chunked publication / recovery replay, rizzdb-store LSM durable install, rizzdb-lsm version shape.

**Evidence (code).**
- `crates/rizzdb-lsm/src/version.rs:98-111` — `check_shape` for level 0 requires each run to be strictly newer than the next; the only tolerated equality is `same_single_ts`: *both* runs hold exactly one timestamp (`pair[0].min_ts == pair[0].max_ts && pair[1].min_ts == pair[1].max_ts && pair[0].min_ts == pair[1].max_ts`), "Chunked commits (ADR-0081) can flush multiple L0 runs at the same single commit timestamp".
- `crates/rizzdb-txn/src/lib.rs:1256-1262` and `apply_chunked_to_authorities` (`lib.rs:1738-1880`) — a chunked commit is streamed into the table's memtable in batches, "flushing frozen memtables as `spill_only` L0 runs". Nothing flushes the memtable *before* the first batch, so if it already holds an earlier commit, the first run produced mid-commit spans `[older_ts, commit_ts]` and the next one is `[commit_ts, commit_ts]` → `pair[0].min_ts <= pair[1].max_ts` and `same_single_ts == false`.
- `crates/rizzdb-store/src/lsm/durable.rs:399-417` — the in-memory install of such a spill does `Levels::new(tree, id, runs).expect("engine bug: a flush breaks L0 order")` → **panic** (connection thread at run time, `main` during open).
- Recovery takes the same path: `crates/rizzdb-txn/src/recovery.rs:1056-1064` spills after every applied record/chunk (`lsm.spill(...)`), so replaying a WAL tail whose data crosses the memtable spill size inside a chunked commit hits the same `expect`.
- Reachable from SQL: an autocommit `COPY` runs without a statement savepoint (`crates/rizzdb-server/src/copy.rs:1327-1340`), so above the 4 MiB write-set spill threshold it commits as a chunked transaction whenever the direct bulk-load path does not apply (table not empty / has secondary index / FK / a backup hold is active, `crates/rizzdb-txn/src/bulk_load.rs:93-123`).

**Failure scenario (deterministic, one connection, no concurrency, default server).**
```
CREATE TABLE t (id BIGINT PRIMARY KEY, batch INT NOT NULL, v TEXT NOT NULL);
INSERT INTO t VALUES (-1, -1, 'seed');            -- acknowledged
COPY t FROM STDIN;                                 -- 10000 rows x 3000 B (~30 MiB)
```
The COPY fails with `XX000 internal error during statement execution`; server log: `thread 'rizzdb-conn-2' panicked at crates/rizzdb-store/src/lsm/durable.rs:417:49: engine bug: a flush breaks L0 order: StorageCorrupted { file: "…004.run", reason: "level 0: timestamps not newer than the next run's (source order)" }`; every later write returns `database poisoned by an earlier I/O failure; restart required`. Because the `TXN_COMMIT` frame is already in the WAL, **every restart replays it and panics in `main` (exit 101)**, and `rizzdb-server verify --data` panics the same way. All tables of the database (also unrelated ones) are inaccessible; there is no supported way out.
Variant B (more ordinary sizes): seed row, `COPY` of 4500 rows (13.5 MiB) → **acknowledged**; second identical `COPY` → panic; database bricked including the acknowledged first COPY. Control C: the same 30 MiB COPY after `CHECKPOINT` (empty memtable) works — which is why it is easy to miss.

**The crash-recovery variant needs no large statement.** The SIGKILL loop with a COPY worker (4.5–12 MiB COPYs, never a run-time panic) ended in both storage modes at round 45 with *"server did not come up"*: recovery replayed a WAL tail in which a chunked commit crossed the spill size and panicked at the same line. Directory kept at `/tmp/claude-0/s/716011106813/scratchpad/agents/dur/kl_row2` (every open/verify panics; each attempt also adds a new 329 KiB `MANIFEST-*` from the pre-replay lease extension, so a restart loop grows the directory).

**Verification.**
- `python3 docs/reviews/2026-12-21-claude/DUR-copy-midcommit-spill-brick.py --server target/release/rizzdb-server --dir <tmp> --port 55130` → exit 1; output saved in `DUR-copy-midcommit-spill-brick.txt` (A and B `"bricked": true`, `restart_exit_code: 101`, `verify_rc: 101`; C fine). Same result with `--storage column`.
- `python3 docs/reviews/2026-12-21-claude/DUR-killloop.py --server target/release/rizzdb-server --dir <tmp> --port 55113 --iters 50 --seed 21` (and `--seed 22 --storage column`) → `recovery_fail` at round 45, see `DUR-killloop-results.json` (`server_log_panic_lines`). The same loop without the COPY worker passed 60 rounds in both modes.

**Fix direction.** Freeze/flush the memtable before the first batch of a chunked commit (so its runs are single-timestamp), or relax the L0 rule for a boundary timestamp shared by two adjacent runs; and do not `expect` on shape in the open path — a shape error during recovery should be an error, not a panic.

---

## DUR-2 (P0, CONFIRMED) — online backup omits WAL segments that hold chunks of a chunked commit; the acknowledged backup does not open

**Area:** rizzdb-txn `backup.rs`, rizzdb-log `checkpoint.rs` holds.

**Evidence (code).**
- `crates/rizzdb-txn/src/backup.rs:168-180` — step 4 exports "the segments from the one holding `min_replay_from + 1` through the last one starting at or below `T`": `start = hold.min_replay_from().next(); first = segments.iter().rposition(|(ts, _)| *ts <= start)`.
- `crates/rizzdb-log/src/checkpoint.rs:666-687` — `Checkpointer::hold()` records only the held manifest's own `min_replay_from`.
- A chunked transaction writes its `KIND_TXN_CHUNK` frames before its commit frame and outside the commit lock (`crates/rizzdb-txn/src/txn/commit.rs:1102-1290`); the segments holding them are kept on the source by a separate `WalHold` (`checkpoint.rs:237-254`, used only by cleanup at `checkpoint.rs:1276-1292`). Recovery knows chunks may live in segments *older* than the replay start (`scan_covered_segment_for_chunks`, `crates/rizzdb-log/src/wal.rs:1370-1477`). The backup has no such logic (`backup.rs` never mentions chunks), although ADR-0081 line 81 says "WAL readers (recovery, backup, subscriptions) must group chunks by transaction id".
- On open of the backup: `wal.rs:1727-1742` → `WalCorrupted … chunked commit {ts} (txn {id}) expected {n} chunks, found {m}`.

**Failure scenario.** A large autocommit `COPY` (chunks span a WAL segment rollover) runs while other sessions commit and a checkpoint advances `min_replay_from` into the newer segment; the COPY commits; `BACKUP TO 'x'` (hold taken before the next checkpoint covers the COPY) copies only the newer segment(s) and returns success. The backup is missing chunk frames and can never be opened. The operator finds out at restore time. The source database is unaffected.

**Verification.** `python3 docs/reviews/2026-12-21-claude/DUR-backup-chunked-copy.py --server target/release/rizzdb-server --dir <tmp> --port 55120 --seconds 60` → exit 1 after 2 COPYs / 8 backups (output in `DUR-backup-chunked-copy.txt`):
`verify failed to open database at ".../bk/b7": WAL corrupted in wal-00000000000000000607.log at offset 5197964: chunked commit 610 (txn 312) expected 10 chunks, found 2`; the backup contains the single segment `wal-…607.log`. Second run (`--no-small`): `b26 … chunked commit 7 (txn 6) expected 10 chunks, found 9`. `verify` on the source directory afterwards: `VERIFY OK`.
(The script's workload uses an explicit `CHECKPOINT` loop to make the window wide; without it the 30 MiB COPY hits DUR-1 first.)

**Fix direction.** Start the export at the earliest segment holding a chunk of any chunked commit in `(min_replay_from, T]` (the writer already tracks chunk spans for cleanup), and open/verify the finished backup's WAL chain (chunk completeness) before acknowledging.

---

## DUR-3 (P1, CONFIRMED at engine level) — orphan chunk frames + reused transaction id ⇒ unopenable database after an acknowledged commit

**Area:** rizzdb-log WAL reader / recovery, rizzdb-txn recovery.

**Evidence (code).**
- Chunks are indexed by `(txn_id, chunk_no)` only (`wal.rs:1370-1477` for covered segments, in file order; commit check `wal.rs:1727-1742` demands `indexed.len() == chunk_count`).
- Transaction ids are allocated at BEGIN (`crates/rizzdb-txn/src/accessors.rs:361`) but the durable `next_txn_id` is raised only for *committed* transactions (`crates/rizzdb-log/src/recovery.rs:1127`; checkpoint persists that value), so after a restart the id of a transaction that died mid-commit is handed out again.
- The stale segment survives a restart when the reopen is "quiet": `pre_replay_lease` returns `None` when `replay_bytes == 0` (`rizzdb-log/src/recovery.rs:517-526`), `needed = replayed > 0 || torn_tail || truncated` (`crates/rizzdb-txn/src/recovery.rs:1946`), and cleanup of covered segments runs only `if wrote_manifest && !newer_manifest_exists` (`rizzdb-log/src/recovery.rs:1414-1434`).
- With preallocated segments `replay_bytes` (file length − header, `rizzdb-log/src/recovery.rs:701-719`) is never 0, so a manifest is always written and cleanup always removes the stale segment — the default server is protected *by that side effect only*. Preallocation is off under `Maintenance::Manual` (`crates/rizzdb-txn/src/config.rs:174-181`; `DatabaseConfig.workers == 0`, `crates/rizzdb/src/lib.rs:134`), `WalPreallocation::Off`, and on SimVfs.

**Failure scenario (non-preallocated WAL).** Commits, checkpoint covering them; a chunked transaction X writes chunks into the active segment, the chunk stream rolls the segment over, the process dies before the next chunk lands in the fresh segment (header only). Restart: the old segment is "covered", nothing to replay, quiet reopen, segment stays. The next read-write transaction gets id X again; if it is chunked with fewer chunks it commits and is acknowledged. Next open: the reader finds the stale higher-numbered chunks under the same id → `WalCorrupted … expected 1 chunks, found 2` → the database does not open (storage-fault class, not subject to `StopBefore`).

**Verification.** Throwaway test `crates/rizzdb-txn/tests/dur_review_probe.rs` (SimVfs, `preallocate = false`, `segment_size = 8 MiB`, halt = process kill with all writes visible), `cargo test -p rizzdb-txn --test dur_review_probe -- --nocapture`; output and full source in `docs/reviews/2026-12-21-claude/DUR-orphan-chunk-probe.txt`:
`after recovery #1: 2 orphan chunk frames still on disk … B committed (acknowledged, Durability::Sync) at Some(Timestamp(3)) … REPRODUCED: after the acknowledged commit B the database no longer opens: WAL corrupted in wal-00000000000000000003.log at offset 1212463: chunked commit 3 (txn 2) expected 1 chunks, found 2`. The test file was deleted afterwards (`git status` shows only the review directory).
A first variant of the test (crash mid-stream without a rollover) did **not** reproduce: the lease-extension manifest triggers cleanup and the stale segment is deleted.

**Why P1 and not P0.** Narrow window (kill between a rollover and the next chunk append, nothing committed since the last checkpoint) and non-default WAL configuration. The root causes are general though: txn-id reuse, chunk identity without an epoch/segment binding, and dependence on an incidental cleanup. Fix direction: persist `next_txn_id` above every id that wrote a chunk (or raise it when recovery sees orphan chunks), or key chunks by `(txn_id, first-chunk position)` and drop stale entries when chunk 0 of the same id reappears.

---

## DUR-4 (P2, CONFIRMED) — `rizzdb-server verify` mutates the directory it verifies

`crates/rizzdb-server/src/bin/rizzdb-server.rs:135-149`: the subcommand calls `Database::open_with` (full recovery) and then `db.verify`. Observed on a copy of a crashed directory (`DUR-verify-not-readonly.txt`): the WAL segment with 601 acknowledged frames is replaced by an empty `wal-…602.log`, new `.sys`/`.run` files and a new `MANIFEST` are written, the spare segment is deleted. Consequences: (a) the documented "check a database directory offline" cannot be used to inspect a suspicious directory without changing it; (b) when recovery silently drops a damaged tail (DUR-5) verify makes that permanent, deletes the only evidence and prints `VERIFY OK`; (c) with DUR-1 it panics instead of reporting. Suggest a read-only open (no lease extension, no re-persist, no cleanup) for `verify`, reporting what recovery *would* do.

## DUR-5 (P2, CONFIRMED) — lost WAL tails are silent

`DUR-corruption-probes.py` (results in `DUR-corruption-probes.json`), base = 300 acked commits, CHECKPOINT, 300 acked commits, SIGKILL:

| damage | result |
|---|---|
| bit flip in payload / length field of a middle frame, zeroed middle frame, header flip | **loud**: server refuses to start, `WAL corrupted … invalid frame` |
| tail segment deleted | loud: `no WAL segments found` |
| MANIFEST truncated / bit-flipped / deleted | loud (`a CRC-valid edit frame … after the tear`, `no valid manifest, but the WAL holds records`, missing `.sys`) |
| `.run` deleted / truncated, `.sys` flipped / deleted | loud at open (`length 2440, manifest 4881`, `body CRC`) |
| `.run` bit flip | server starts; the query fails with `storage corrupted … block CRC`; verify reports 2 findings |
| bit flip in the **last** frame | server starts with 599 rows, `VERIFY OK`, nothing logged |
| WAL truncated inside frame 300/601, or zero-filled from there | server starts with 300 rows (300 acknowledged commits gone), `VERIFY OK`, nothing logged, no `lost-*` file |

The last two rows are the inherent torn-tail ambiguity (ADR-0023 documents the final-group case), not a logic bug. The finding is that nothing tells the operator: `RecoveryReport` (`torn_tail`, replayed count, `orphans_deleted`) is not printed by the server nor exposed by the `rizzdb` crate (no reference to it in `crates/rizzdb-server/src` or `crates/rizzdb/src`). A start-up line such as "recovered: replayed N records through ts T; torn tail discarded at <segment>:<offset> (K non-zero bytes)" would make these cases diagnosable. Related, already tracked: the server has no SIGTERM handling (exit status −15, WAL not sealed; ISS-g798 planned), so the seal that closes the final-group window never happens on a server stop.

## DUR-6 (P2, CONFIRMED) — SQL DML above 16 MiB still fails; only autocommit COPY is chunked

Every SQL `INSERT/UPDATE/DELETE` runs under a statement savepoint (`crates/rizzdb-query/src/sql/ddl.rs:17-31, 411-415`); with a savepoint open the write set neither spills (`crates/rizzdb-txn/src/txn/mod.rs:815`) nor may exceed `MAX_RECORD` (`crates/rizzdb-txn/src/txn/write.rs:88-91`). `DUR-sql-txn-16mib-limit.py` (output `.txt`): `INSERT INTO dst SELECT * FROM src` (36 MiB), a `BEGIN … COMMIT` of 12 × 3 MiB inserts and `UPDATE src SET v = v || 'x'` all fail with `54000 transaction too large: 16778692 bytes`; only the COPY produced `TXN_CHUNK`/`TXN_COMMIT` frames. ADR-0081 states "Transaction size is bounded by disk and `max_transaction_bytes`, not by memory" and "A savepoint is a sequence number in the write set"; the limit is not mentioned in `docs/user-guide.md` / `docs/postgresql-compatibility.md`. (Probably overlaps with the TXN area.)

## DUR-7 (P2, CONFIRMED, side observation) — COPY vs unrelated concurrent DDL

`crates/rizzdb-server/src/copy.rs:1390, 1470` compare the transaction's whole-catalog version with the one captured for the target; a concurrent `CREATE TABLE` of another table makes the COPY fail with `40001 table 3 changed shape since the snapshot or the plan` after the client has streamed megabytes. 37 occurrences in one kill-loop run (`copy_40001` in `DUR-killloop-results.json`). Retryable, but spurious.

## DUR-8 (P2, CONFIRMED) — docs: bare `COMPACT;`

`docs/user-guide.md:188` shows `COMPACT;  -- Trigger LSM compaction across tables`; the server answers `42601 invalid query: expected identifier, found None` (parser requires a table name, `crates/rizzdb-sql/src/parser.rs:1157`).

## DUR-9 (observation) — SimVfs crash model and the "false comfort" question

`SimVfs::crash()` (`crates/rizzdb-log/src/sim.rs:942, 1191`) drops a random subset of unsynced directory operations and, per file, keeps a random length between durable and current with each differing 512-byte sector taken 50/50 from the durable or the current content. That models power loss well (lost dir entries, torn sectors, fsync-failure semantics are there), but the most common real crash — process killed, kernel survives, *every* completed write visible — is essentially never produced for a multi-megabyte unsynced tail (the probability that all sectors of a 3 MiB chunk frame survive is 2^-6000). Both DUR-1 (recovery variant) and DUR-3 live in exactly that state; they were found with a real `SIGKILL` loop and with `halt_after` (which does keep all writes) respectively. A "kill" crash mode (keep everything written, drop nothing) alongside `crash()` in the crash-at-every-operation tests would close the gap. The existing `chunked_insert_and_update_crash_at_every_operation` test (`crates/rizzdb-txn/tests/fast/chunked_txn.rs:317`) also never runs a second chunked transaction after reopen and never starts from a non-empty memtable.

---

## What looked solid

- **StdVfs fsync discipline** (`crates/rizzdb-log/src/vfs.rs`): `create_new` + file sync + `sync_dir` after create/rename/remove on the paths I traced (WAL segment creation and rollover, manifest roll, blob files `crates/rizzdb-txn/src/blobs.rs:249-263`, backup export + final `sync_dir`), manifest written last in backups.
- **WAL failure handling**: a failed sync sets the permanent `failed` flag (`wal.rs` `sync_inner`), later appends/syncs return `CommitOutcomeUnknown`/`Poisoned`; I found no path that acknowledges or publishes after a failed WAL sync (pipeline/durability leader `crates/rizzdb-txn/src/pipeline.rs` read in full).
- **Frame binding**: frame CRC covers a per-segment random salt + `synced_through`; stale frames in recycled/preallocated segments and mid-log corruption are rejected (confirmed black-box: every mid-log damage was loud); the torn-group rule only accepts a tail no later valid frame attests.
- **Checkpoint ordering**: runs synced → manifest edit appended + synced → cleanup (superseded manifests → retired files → WAL segments), cleanup respects backup holds and in-flight chunk pins; torn-tail recovery insists on a durable manifest before a fresh segment.
- **Manifest edit log**: torn last edit is rolled back, a hole followed by a valid edit is refused, missing files are detected at open.
- **SIGKILL loop without COPY** (transfers, 6 MiB multi-statement transactions, DDL incl. transactional CREATE+INSERT, ALTER, DROP, CHECKPOINT/COMPACT, 30 % kills during recovery): 60 rounds × row and column storage, ~10 000 acknowledged transfer commits per worker, no lost acknowledged commit, no partial transaction, `verify` clean every other round.

## What I covered

Full read: `rizzdb-log` `vfs.rs`, `wal.rs` (reader/writer/segments), `recovery.rs` (plan/replay/finish), `checkpoint.rs` (install/roll/cleanup/holds), parts of `meta.rs`, `sim.rs` crash model; `rizzdb-txn` `pipeline.rs`, `backup.rs`, `txn/commit.rs` (chunked commit), `recovery.rs` open path, parts of `lib.rs` (chunked publish, close/seal), `config.rs`; ADR-0023, ADR-0081. Black-box: kill loops (4 runs), corruption probes (17 probes), backup-under-load, large-transaction shapes, SIGTERM behaviour.

## What I did not cover

- `CheckedVfs` and the LSM durable flush/compaction install code beyond the lines cited; file-id lease arithmetic; index-segment (`.seg`) and FTS/bitmap recovery paths; blob GC vs crash.
- Direct bulk-load install crash atomicity beyond the first-COPY-into-empty-table case inside the kill loop; `advance_to`/commit fence.
- `Durability::Async` semantics (not exercised black-box), sequences across crashes, restore-side validation beyond "open + verify".
- Real power-loss behaviour (no fault-injecting block device available); ENOSPC / short-write injection on a real file system; fsync-error injection outside reading the code.
- The repo's own crash/DST suites were not run.
- DUR-1's exact lower size bound (depends on memtable size and what is unflushed) was characterised only by the three scenarios and the kill loop.
