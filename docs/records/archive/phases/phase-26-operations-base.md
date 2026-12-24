# Phase 26 — Operations base

- **Status:** Implemented. Phase 26 is closed (2026-11-24), with each miss recorded (decision log
  row 43; [results](../experiments/phase-26-results.md), [Outcome](#outcome)). P2 criterion 6 is
  met: under equal work `wa-eq-100` writes 4.16 × against 40.7 × before, and the two rates are
  within 0.05 %. Two gates are missed and accepted for P2: exit 4's `wa-eq-100` point read
  (1.261 ×, confirmed by a second pre run) and exit 9's column-primary point by key warm in
  `lsm-reads` (1.114 ×, after a bench settle fix).
- **Approval:** Approved (2026-11-22) by the coordinator after three agent review rounds (decision
  log row 39). Revised after agent review round 1 (1 high, 9 medium, 12 low;
  verdict "approvable after fixes, no redesign"), and after round 2 (0 high, 4 medium, 9 low;
  verdict "approvable after fixes"), and after the focused round 3 (1 high, 4 medium, 5 low;
  verdict "approvable after fixes"). Every finding is resolved in the [Review log](#review-log);
  see [Review rounds](#review-rounds). The open question was decided by the user (protocol (b),
  decision log row 38).
- **Plan section:** [`docs/p2-plan.md#phase-26--operations-base`](../p2-plan.md)
- **ADRs (new, Accepted 2026-11-22):**
  - [0036](../../adr/0036-manifest-edit-log.md): the manifest as an edit log (format generation C,
    manifest v8). On acceptance it amends ADR-0012 ("Manifest") and ADR-0018 ("Manifest v2",
    install order).
  - [0037](../../adr/0037-change-driven-storage-policy.md): flushes and level-0 merges driven by
    change volume, not by time or run counts. On acceptance it amends ADR-0014 decisions 4 and 9
    and ADR-0017's flushing bullet.
  - [0038](../../adr/0038-vfs-directory-lock-and-export.md): a directory lock and a link-or-copy
    export primitive in the `Vfs`. On acceptance it amends ADR-0011 and ADR-0012
    (bootstrap leftovers).
  - [0039](../../adr/0039-owned-sessions-and-engine-close.md): owned sessions and the engine's
    close.
  - [0040](../../adr/0040-online-backup.md): online backup from a held manifest, linked or copied
    immutable files and a sealed WAL tail.
  - Relies on 0002, 0003, 0012, 0014, 0016, 0017, 0018, 0019 (lock hold and work bound), 0023
    (group commit, WAL sealing) and 0024.
- **Problems:** architecture review P9 (manifest and checkpoint costs) and P11 (server and backup
  blockers); P2 exit criterion 6, which closes P1 exit criterion 5's rate dependence (see
  decision 1 on the plan's wording).
- **Depends on:** Phase 20 (the plan's dependency); in practice Phase 25b closed (item B6), so
  that `p25b-post-1..3` are this phase's no-regression baseline (decision 12).
- **Size:** about 4 350 non-mechanical and 200 mechanical lines, ≈ 9 300–13 700 inserted at the
  ratios of Phases 23–25a: **above the plan's M**. The phase is split into **26a** (edit log,
  lock, change-driven policy: P9 and criterion 6) and **26b** (sessions, export, backup: P11),
  with a cut rule (decision 11, [Work items](#work-items)).

## Goal and exit criteria

The plan's four items, refined into checkable statements. "Locally" means the definition of done
plus the named targeted test; "GCP" means the run plan of [Measurement](#measurement).

### Phase 26a: manifest, lock, change-driven policy

1. **The manifest is an edit log** (ADR-0036).
   - An install appends one CRC-framed edit record to the current manifest file and syncs it
     (`sync_data`). It writes no other manifest bytes, creates no file and syncs no directory,
     except when it **rolls** (exit 1c).
   - **No directory listing on an install or cleanup path.** A new `CheckedVfs` counter
     `lists` counts `Vfs::list` calls. After `Engine::open`/`create` returns, it stays 0 through
     flushes, compactions, trivial moves, GC rewrites, backfill installs, lease extensions,
     checkpoints, runtime orphan scans and cleanups, in every success path
     (`installs_and_cleanups_list_nothing`, on row and column-primary tables, tiny settings).
     This includes error paths: the tolerant remove (`checkpoint.rs:280-292`), which lists on any
     remove error today, asks a new `Vfs::exists` instead (finding L3).
   - **Bytes per install follow the edit, not the database** (deterministic):
     - a flush install of one table writes the same manifest bytes whether other tables hold
       10 or 2 000 runs (`flush_edit_bytes_ignore_other_runs`, exact equality);
     - in any sequence, the manifest bytes written are at most `2 × Σ edit-record bytes + S₀ +
       f × S`, where `S₀` is the first snapshot after open, `f` the rolls forced by failures and
       `S` the largest snapshot (`manifest_bytes_are_amortized`, a property test over random
       install sequences).
   - **1c. Rolls by volume:** a new `MANIFEST-<n>` with a snapshot is written when the current
     file's edit bytes reach `max(manifest_roll_min, snapshot bytes)` (1 MiB; tiny 4 KiB), when
     the next frame would take the file above `MAX_MANIFEST_LEN` (64 MiB; finding L11), on the
     first install after open, and after a failed append or sync. A roll is the only manifest
     write that syncs the directory. Above a 32 MiB snapshot the size cap rolls before the
     volume rule, so the amortization bound of the previous bullet weakens; that is a known limit
     (about 300 000 runs).
   - Locally, with a release build, an install's median time with 2 000 runs in other tables is
     at most 2 × its median with 10 runs (`rizzdb-experiment manifest-install`, reported in a note;
     today it is linear in the runs).
2. **Format generation C** (decision 8; Phase 25b exit 11's pattern).
   - Manifest **v8** (`NXMAN\0\0\x08`): a snapshot frame in format 2's layout plus a salt,
     followed by edit frames ([Data formats](#data-formats)). WAL segment format 6, record
     payload 6, run files and index file v2 are unchanged.
   - A v7 manifest is refused with `Unsupported` ("a database written before Phase 26"), and
     nothing is deleted. Newer manifests are refused with `Unsupported`. Fixtures move one
     generation; `MANIFEST_V7` joins the old-format lists.
   - The recovery rules of the edit log hold, each with a test (ADR-0036 decision 4):
     - a torn snapshot (short or CRC-invalid) falls back to the previous manifest;
     - a CRC-valid snapshot that fails `decode_checked` is `CheckpointCorrupted`, not a fallback
       (finding M9: today's rule falls back);
     - a torn last edit is dropped;
     - a failed roll closes the current log, and the next install rolls above every attempted
       number (round 2 M4; `failed_roll_then_install`, described in the install algorithm);
     - a CRC-valid edit after a torn one (a hole) is `CheckpointCorrupted`;
     - a CRC-valid edit that does not decode or apply is `CheckpointCorrupted`, never a fallback.
   - **Cleanup order** (finding M9): superseded manifests are removed and the directory synced
     **before** any retired file or WAL segment is removed. A file an older manifest references is
     therefore never gone while that manifest can still be chosen
     (`cleanup_removes_manifests_first`, a crash between the two steps).
   - **Apply semantics are part of the format** (finding M8): each op's apply rules
     (`ComponentEdit::apply`, `manifest.rs:1229-1295`, including `AddL0Runs`' skip and
     below-`replay_from` branch and `RaiseReplayFrom`'s maxima) are specified in ADR-0036 as the
     meaning of payload version 1. Goldens check the **result** of applying each op to fixed base
     entries, not only the encoding (`edit_apply_goldens`). A change of any apply rule bumps the
     payload version.
3. **The storage policy reads no clock, and its write cost follows bytes** (ADR-0037).
   - `LsmConfig::max_memtable_age` and the age rule (`storage.rs:417-428`) are deleted. An active
     memtable is frozen when it is full, by the budget rule, or when the WAL appended since its
     first entry reaches `checkpoint_wal_bytes` (the WAL-retention rule).
   - **Level 0** ([Freeze and level-0 rules](#freeze-and-level-0-rules-adr-0037-item-26a4)):
     merged into level 1 only when its bytes reach the overlapping level-1 bytes times
     `1 / l0_overlap_ratio` (the default ratio is chosen by the simulation below, decision 7). Otherwise a **tiered intra-L0 merge** takes the
     newest maximal contiguous group of at least `l0_trigger` runs of similar size (largest ≤ 4 ×
     smallest) into **one** run (round 1 H1). At the **cap**, `l0_stop − 2` runs (10) with no such
     group, the adjacent pair with the smallest sum is merged instead (round 2 M1; the round-1 cap
     forced an L0 → L1 merge at any `B0`). An **idle tree** (no entry in its memtables, and no
     write or flush of it for `checkpoint_wal_bytes` of WAL) may push tombstone-heavy level-0 runs
     down, at most once per `max(checkpoint_wal_bytes, 4 × (B0 + O))` of WAL (round 2 M2, round 3
     M3). `l0_stop` and the stall are unchanged.
   - **Deterministic gate, clock** (`storage_bytes_ignore_the_clock`): the same 20 000-commit
     sequence, driven without an executor by `maintain()` and `maintain_storage()`, with the
     `SimClock` advanced 1 ms per commit and then 1 s per commit, writes byte-identical totals per
     file kind (`.run`, `.sys`, `.idx`, manifest) and the same number of flushes, merges and
     installs. Row and column-primary tables. It **holds no pin across commits** (every
     transaction ends before the next begins, and no read-only snapshot is kept), because
     `horizons()` reads the clock for the read-write age limit (`accessors.rs:206-213`; finding
     L12). Fails before: the age rule freezes about 330 times at 1 s per commit and never at 1 ms.
   - **Deterministic gate, cost** (`l0_cost_per_flushed_byte`; round 1 H1, round 2 M1, L1, L2):
     a picker simulation in `rizzdb-lsm`. It uses run sizes only, no I/O, no tombstones, random
     keys, `l0_trigger` 4, `l0_stop` 12, and runs one step to completion before the next flush.
     - **Inputs** (round 3 M4): each case runs until it has flushed **50 × `O`** bytes, so every
       case sees at least about 50 L0 → L1 merges whatever `f` is. Flush sizes `f ∈ {64 KiB,
       128 KiB, 256 KiB, 512 KiB, 1, 2, 4, 8, 16}` MB, each as a uniform stream and as a varying
       stream (sizes uniform in `[f/3, 3f]`, **10 seeds**). The level-1 overlap `O` is **fixed**
       per case at 32, 40 and 48 MiB (level 1 between its target and target plus one L0 merge;
       L1 → L2 is not modelled).
     - **The real picker** (round 3 M4): the simulation drives `rizzdb-lsm`'s picker and level-0
       rules on synthetic run metadata, not a model of them. The selection is re-run on that
       picker in item 26a/4, and the draft figures below do not decide it.
     - **Ratios:** `l0_overlap_ratio ∈ {1, 2, 4}`.
     - **Measure:** "bytes rewritten per flushed byte" is the output bytes of intra-L0 merges plus
       those of L0 → L1 merges (inputs `B0 + O`), over the flushed bytes. It is not the bench's
       `compaction_bytes_by_level`, which counts by input level and includes L1 → L2. The figure
       is reported per case as a distribution over seeds (median and maximum), not as a bound.
     - **Pre-registered selection** (round 3 M4; the coordinator's rule):
       - The default is the ratio with the lowest **maximum** over every gated case and seed.
       - Ratios within 5 % of that maximum tie, and the smaller ratio wins the tie.
       - The spec, ADR-0037 and the `LsmConfig` doc name no default; the implemented selection
         sets it.
       - **Gate:** the chosen ratio's maximum is at most **8**. If no ratio meets 8, item 26a/4
         stops and the coordinator decides (for example a larger cap, or recording the miss).
     - **Adversarial cases, reported, not gated** (round 3 M4): size streams chosen against the
       factor-4 group rule, such as 64 KiB alternating with 4.01 × 64 KiB, the cycle [65, 64, 257]
       KiB, and one hill-climbed stream fixed in the test. They cost about `log2(O / f)` rewrites
       per byte (≈ 9–10 at 64 KiB in round 3's runs), a known limit.
     - The simulation also reports the largest L0 run count, which must stay at most the cap
       (10), and the steps per flush. With steps serialized this checks the rule's bound, not the
       stall: flushes landing during a long compaction can still reach it (round 3 L1).
     - **Draft figures**, a distribution and not a bound (round 3 M4): with 3 000 flushes and 3
       seeds, ratio 1 gave at most 7.3 and ratio 2 at most 7.1 (round 2). Round 3's longer runs
       moved this: at 64 KiB varying with `O` = 48 MiB, ratio 1 has a median of 7.17 and a maximum
       of 8.39 over 30 seeds (7.54 and 7.85 at 30 000 flushes). Ratio 2 is more than 5 % lower
       there (6.94 against 7.85), so under the pre-registered rule the default may well be 2.
     - Below 64 KiB the cost grows with `log(O / f)`, about one rewrite per factor 4. Such flushes
       come from a table with a small share of a busy WAL (the WAL-retention rule), and cost
       little in absolute bytes; this is a known limit.
   - **Work bound, termination and reclamation** (round 1 M3, round 2 M2):
     - `delete_heavy_l0_terminates` (random keys, half deletes, tiny settings) runs storage steps
       without new writes until none has work, within the bound of the lexicographic measure in
       the algorithm section, and checks ADR-0019's work bound per step.
     - `deleted_table_reclaims_when_idle` deletes every row of a table and flushes, then writes
       `checkpoint_wal_bytes` of WAL to another table. The deleted table's tombstones must reach
       their base level and be dropped, leaving its run bytes at most one empty run per tree. It
       fails if push-downs wait only for the byte rule, which never fires on a quiet tree.
     - `push_downs_are_not_per_flush` runs a delete-heavy stream with a flush every 1/8 of
       `checkpoint_wal_bytes`, and checks that idle push-downs from level 0 are 0 while the tree
       keeps flushing (round 2 L4).
     - `trickle_table_is_not_idle` (round 3 M3) writes one row to a table every 1.05 ×
       `checkpoint_wal_bytes` of other traffic, so its WAL-retention flushes come about every
       1.05 C. It checks that the table makes no idle push-down. A second case writes every
       2.1 C, where idle intervals occur; it checks that the bytes of idle push-downs are at
       most a quarter of the WAL appended (the cost limit).
4. **P2 criterion 6 on GCP** (closes P1 criterion 5's rate dependence).
   - **The protocol is equal work, the user's choice** (2026-11-22, decision log row 38; was
     open question 1): `wa-eq-100` commits the same 600 000 transactions at 100 commits/s that
     `wa-eq` commits at the default rate (≈ 1 000 commits/s), each with P1's debt.
   - **Statistic** (finding M2): per run, `r = write_amplification_with_debt ÷
     write_amplification[0]` (debt included, over WAL-only). **Gates:** the median of `r` for
     `wa-eq-100` over `p26-post-1..3` is at most **10** (Phase 18's target, unchanged), and the
     ratio of the two medians, `wa-eq-100` over `wa-eq`, lies within **[1/1.2, 1.2]**.
   - **Harness work by commit count, not by time** (finding M1): both `wa-eq` runs use
     `--checkpoint-commits 6000` (100 checkpoints each, instead of `--checkpoint-seconds 10`,
     `experiments.rs:1550-1555`, `main.rs:296`) and `--gc-commits 100` (instead of `gc()` every
     100 ms). The report states the checkpoints and `gc()` rounds of each run; equal counts are
     part of the protocol.
   - **What the gate does not exercise** (finding M1): about 59 MB of WAL stays below
     `checkpoint_wal_bytes` (64 MiB), so neither the engine's own checkpoint nor the
     WAL-retention rule fires in either run. Both are covered by local tests
     (`wal_retention_freezes_quiet_memtable`, exit 3).
   - **Read cost of a larger level 0** (finding M4): `wa-eq-100`'s read operations (point read,
     column aggregate scan, facet count) p50 ≤ 1.2 × `p26-pre-1`'s `wa-eq-100`, with p99
     reported; and `lsm-reads --unsettled` (10 % of the rows updated at random, read with no
     settle or flushing checkpoint, unlike `experiments.rs:1931-1938`) kinds ≤ 1.15 × its
     `p26-pre-1` figures.
   - **Reported:** the 600-s `wa-lsm-100` (P1's protocol, comparable with 58.4 × and with
     `p25b-post-1`'s 65 ×), the window ratio without debt at 30, 100 and ≈ 1 000 commits/s, the
     bytes per source (WAL, flush, merge by kind, `.sys`, `.idx`, manifest), L0's run count and
     bytes over time, and write-stall counts and stall time (round 3 L1).
5. **Directory lock** (ADR-0038).
   - `Engine::create` and `Engine::open` take the directory's lock before any other file
     operation. A second engine on the same directory gets `Error::DatabaseLocked`, whether in
     the same process or another one, on `StdVfs` and `SimVfs` (`second_open_is_locked`,
     `child_process_open_is_locked`).
   - The lock is released when the last `Session` or `Txn` of the engine drops, not when the
     `Engine` handle drops (exit 6). `SimVfs::crash` releases it.
   - The lock file `LOCK` is never deleted. The bootstrap's leftover removal
     (`checkpoint.rs:882-884`) and every cleanup skip it, and `holds_data` ignores it (tests).
   - Targeted stress: 200 iterations of 4 threads racing `Engine::open` on one `StdVfs`
     directory: exactly one wins each time (`open_race_has_one_winner`).

### Phase 26b: sessions, export, backup

6. **Owned sessions** (ADR-0039).
   - `Engine::session()` returns a `Session` that is `Clone + Send + Sync + 'static`. Its
     `begin`, `begin_read_only` and `read_at` return `Txn<'static>` (alias `OwnedTxn`), which is
     `Send + 'static` (compile-time assertions).
   - A test moves owned transactions into `std::thread::spawn` threads (not scoped), reads and
     commits there, and checks the results against the model (`owned_txns_cross_threads`).
     `std::thread::spawn` is disallowed (`clippy.toml:27`), so the test carries
     `#[allow(clippy::disallowed_methods)]` with the reason "the test is about leaving the
     engine's borrow" (finding L7).
   - **Close:** after the `Engine` handle drops, `Session::begin*` and every commit return
     `Error::Closed`. No WAL frame is appended and **no storage work is done** after the close:
     the commit checks `closed` at entry, in the stall loop and inside the commit section, and a
     closed engine refuses help flushes and help checkpoints (`storage.rs:700-774`; finding M5).
     Waits for a task return `Closed` instead of running to their deadline: the coverage wait
     (`root.rs:312-325`) and `wait_index_ready` (`build.rs:635-640`). Reads of a live transaction
     keep working until it drops (`commits_after_close_are_refused`,
     `stalled_commit_after_close_is_refused`, `waits_end_at_close`).
   - **In-flight storage work ends before the seal** (round 2 M3). Every storage, help,
     checkpoint and `maintain()` entry point holds the shared side of a **storage gate**.
     `Engine::drop` sets `closed`, then takes the gate's exclusive side **and releases it at
     once** (a barrier, round 3 H1), then stops the tasks and seals. So a step that started
     before the close finishes before the seal, and none starts after it: a step that acquires
     the gate after the barrier re-reads `closed` and leaves (`help_in_flight_finishes_before_seal`:
     a committer is held inside a help flush by a test hook while the engine drops; its run and
     edit precede the seal, and nothing follows). The wait is bounded by one step's work (ADR
     0019), or one checkpoint. Holding the gate across `stop_tasks` would deadlock: a task blocked
     on the shared side behind the waiting writer is joined by `stop_tasks` (`executor.rs:43-47`,
     `:129-132`).
   - **The gate is taken once per thread** (round 3 M1), only at outermost entry points, with a
     thread-local "gate held" flag that nested calls see and skip. Details in the
     [Close](#close-adr-0039-item-26b1) algorithm. `nested_entry_points_take_the_gate_once`
     covers help → checkpoint, `maintain()` → storage and checkpoint steps, and the test
     checkpoint hook's commit with a help step under `checkpoint_run`.
   - **`Session::sync` after the close** (round 2 L9, round 3 M2) returns `Ok(durable_ts)`
     without syncing only once the `sealed` flag is set, after the seal succeeded. Before that,
     it syncs as usual. It returns `Poisoned` if the seal failed. `EngineInner::sync` and the
     flush's durable hook (`lib.rs:280-289`, `:734-755`) are unchanged, so an in-flight flush
     between the close and the seal still makes its `freeze_ts` durable before it installs
     (`flush_during_close_syncs_first`).
   - **Loom:** a model of one commit racing the close, and of a task between its check of
     `closed` and its acquisition of the gate (round 3 H1). Either the commit returns `Ok` and its
     frame precedes the seal, or it returns `Closed` and appends nothing, and the close always
     completes (`close_races_commit`, `close_races_task_entry`,
     in `crates/rizzdb-txn/src/close_loom.rs`, so the definition of done's `loom` filter runs it;
     finding L7).
   - The borrowed API (`Engine::begin` → `Txn<'_>`) is unchanged: no existing call site changes
     outside `rizzdb-txn`'s own `txn.rs` and `accessors.rs`.
   - Targeted stress: 1 000 iterations of 8 writers and a close, one writer held in a write
     stall (`close_stress`): no commit acknowledged before the close is lost on reopen, nothing is
     appended after the seal, and no run or manifest edit is written after it (the storage gate
     makes this a guarantee, not a race; round 2 M3).
7. **Export primitive** (ADR-0038).
   - `Vfs::export(name, len, dest, to, mode)` places the first `len` bytes of an immutable file
     in another directory: a hard link where `StdVfs` can make one (same file system, `len` the
     whole file), otherwise a synced copy. A link that fails with `EXDEV`, `EPERM` or `ENOTSUP`
     falls back to a copy.
   - The `Vfs` contract test (`crates/rizzdb-log/tests/vfs_contract.rs`) gains export cases on
     both implementations: content, the durability of the copied bytes, a pending directory
     entry until `dest.sync_dir()` (`SimVfs` crash), the link and the copy fallback (`StdVfs`).
   - `lock`, `exists`, `export` and `local_dir` are **required** methods (finding L6), so every
     implementation (`CheckedVfs`, `SimVfs`, `StdVfs` and the 8 test wrappers) forwards or
     implements them explicitly (≈ 80 mechanical lines). A test opens two engines through
     `CheckedVfs`-wrapped `StdVfs`, and a backup through it links.
8. **Online backup** (ADR-0040).
   - `Engine::backup(dest, options)` writes a database into an empty `dest` that `Engine::open`
     recovers to exactly the committed state at the backup's timestamp `T`, while commits,
     flushes, compactions, checkpoints and DDL continue.
   - **Equivalence** (`backup_equals_snapshot`): under 4 writer threads, with flushes and
     compactions forced between file exports (a test hook), the restored database equals the
     source's `read_at(T)`. The test takes a read-only pin before calling `backup`, so the version
     horizon stays at or below `T` (`read_at` fails with `SnapshotTooOld` below the horizon,
     `accessors.rs:193-203`), and asserts `T ≥ horizon` (finding M7). It is checked table by table (row and column-primary), each index
     against a fresh build, and on the catalog. 50 local iterations with different seeds.
   - **No file a hold needs is deleted** (README invariant 6): files a compaction retires while
     the backup holds them stay until it ends, and are deleted by the next cleanup after
     (`backup_hold_defers_deletion`).
   - **Crash safety** (in the crash loop, item 26b/5): a halt at any operation of the backup
     leaves `dest` either refused at open (`ManifestMissing` or `NotADatabase`) or a complete
     backup that recovers to `T`. The source recovers normally. Part of a 300-run campaign.
   - **An interrupted backup** (finding L9) is named: `open` on it returns `ManifestMissing`, and
     `Engine::backup` into it returns `DatabaseExists`. The operator deletes the directory; ADR
     0040 and the doc comment of `backup` say so. A backup that fails without a crash removes its
     own files.
   - **GCP** (`backup-nvme`, `p26-post-1..3`): **20 backups** in a row of a 1 M-row LSM database
     under 100 commits/s on the same NVMe file system, against a window of equal length without
     backups (finding L8). Gates: linked bytes ≥ 95 % of the run bytes, and no `commit()` above
     100 ms during the backups (criterion 2's bound). Reported: commit p50/p99 with and without
     backups, the seal's hold of the commit section per backup, backup time, copied bytes,
     restore time, held bytes. The
     `backup-pd` copy to `pd-balanced` (another file system, so copies) is reported only.

### Both parts

9. **No regression** (`p26-post-1..3` against `p25b-post-1..3`, decision 12): e-shop paced p50s
   ≤ 1.1 × and closed-loop ops/s ≥ 0.95 ×; `lsm-reads` kinds ≤ 1.1 ×; `latency-lsm` commit p50
   ≤ 1.1 ×; `recovery-lsm` time ≤ 1.1 ×; no write stall in any run. A miss on an untouched path
   is checked against a control run before it is read as a regression (Phase 25's rule).
10. **Correctness.**
    - The full definition of done passes at every item, with loom, `RIZZDB_LSM_TINY=1` and
      `RIZZDB_STORAGE=column`.
    - Crash campaigns, local `release-checked`: **600 runs** after item 26a/3 (the edit log),
      **300** after 26a/4 (the policy) and **300** after 26b/5 (backup in the loop).
    - The targeted stress loops of exits 5, 6 and 8. **No "N consecutive full workspace runs"
      gate:** a flaky test is re-run alone under synthetic load (row 37's process note).
11. **Open items** (decision 2): decision log rows 33(d) (the LSM's open-fd bound) and 37(d) (the
    index-attach catch-up bound) stay P3 items; the P2 review brief lists them. Phase 26 reports
    the open run handles per million rows in `wa-eq` and `recovery-lsm`.

## Scope

**In:** exits 1–11; ADR-0036–ADR-0040; format generation C; the bench's suites `ops-pre` and `ops`,
the latency harness's `--commits` stop and per-source byte lines, the `manifest-install` and
`backup` commands.

**Out:**
- **Incremental and point-in-time backups, restore tooling, backups to object storage.** A
  backup is a full copy (with links where possible); restore is `Engine::open` on it.
- **Server mode and its protocol** (P3). An owned stream or cursor that outlives one call (a
  `BatchStream` owning its transaction) is server work; `BatchStream<'t>` keeps borrowing.
- **DDL and maintenance through a `Session`.** They stay on `Engine`.
- **The open-fd bound** (row 33(d)) and the **catch-up bound** (row 37(d)): P3 (decision 2).
- **Locks on network file systems.** `flock` semantics on NFS are a known limit.
- **Converting row ↔ column-primary tables**, regrouping on trivial moves: as in Phase 25.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| P1 criterion 5 "rate dependence open" (58.4 × at 100 commits/s) | P1 findings, P2 criterion 6 | Exits 3–4, ADR-0037 |
| Manifest install cost (listing, full rewrite, O(total runs)) | Architecture review P9; row 4 (install timing left to Phase 26) | Exit 1, ADR-0036 |
| No owned sessions, no lock file, no link or copy primitive | Architecture review P11 | Exits 5–8 |
| The 600-s WA run on Phase 25b's engine | Phase 25 exit 13 ("Phase 26 closes it") | Pre = `p26-pre-1` and `p25b-post-1..3` |
| LSM open-fd bound | Row 33(d) | Stays P3 (decision 2); reported |
| Index-attach catch-up bound | Row 37(d) | Stays P3 (decision 2) |
| A cheaper gate than 50 consecutive workspace runs | Row 37, process note | Exit 10 |

## Design

### Where the current code changes

| Area | Today | Phase 26 |
| --- | --- | --- |
| Install | `Checkpointer::install` lists the directory (`checkpoint.rs:504`), checks each new file against the listing (`:552`), encodes the whole manifest (`:639`), creates `MANIFEST-<n+1>`, syncs it and the directory (`:641-645`) | `install_edit` validates the edit, appends one frame and `sync_data`s; rolls by volume (exit 1) |
| Callers | `install_edit` in `lsm.rs:2206-2219` clones the whole manifest (`:2208`); the checkpoint builds a full `next` (`checkpoint_capture.rs:478-535`) | Callers pass a `ManifestEdit`; nothing clones the manifest |
| Lease | `extend_lease` lists and writes a full manifest (`checkpoint.rs:467-480`) | One `NextFileId` edit |
| Cleanup | lists the directory (`:693`) and the segments (`:748`); retired ids are matched to names through the listing (`:711-714`); retired files go before older manifests (`:695-761`) | Older manifests first, then retired `(id, kind)` pairs and segments from the WAL's in-memory list; no listing |
| Retire after install | `retire_replaced` compares two whole manifests (`:826-835`) | The edit's removed files |
| Freezes | age rule (`storage.rs:417-428`, `LsmConfig::max_memtable_age`, `lsm.rs:140-141`) | WAL-retention rule |
| L0 | score = runs / `l0_trigger` (`compact.rs:112-127`); L0 merges take every L0 run plus overlapping L1 | Byte rule, tiered intra-L0 merges, a pair-merge cap, idle push-downs |
| Directory | flat, no lock (`vfs.rs:17-62`) | `Vfs::lock`, `Vfs::exists`, `Vfs::export`, `Vfs::local_dir` |
| Transactions | `Txn<'e>` holds `&'e EngineInner` (`txn.rs:88-89`); `Engine::begin` (`accessors.rs:168-203`) | `EngineRef<'e>`; `Session` and `Txn<'static>` |
| Close | `Engine::drop` stops tasks and seals (`lib.rs:256-262`, `maintenance.rs:196-213`, `lib.rs:761-768`) | Plus a `closed` flag checked at commit entry, in the stall loop and in the commit section; no help work and no task waits after it; the lock lives in `EngineInner` |
| Backup | none | `Engine::backup` |

### Types and interfaces

#### Manifest edits (`crates/rizzdb-log/src/manifest.rs`; item 26a/2)

```rust
/// One atomic change of the manifest: every op applies, or the record is not installed.
/// Invariant: applying a durable edit to the manifest it was validated against yields a
/// manifest that satisfies every rule of `ManifestV2::decode_checked`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEdit {
    pub ops: Vec<EditOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOp {
    /// A checkpoint: `checkpoint_ts` (not below the current) and the new system file.
    Checkpoint { checkpoint_ts: Timestamp, system: FileRef },
    /// One table's entry changed by today's `ComponentEdit` (`manifest.rs:1229`), or created
    /// by `ComponentEdit::Replace`.
    Table { table: TableId, edit: ComponentEdit },
    /// A dropped table's entry removed.
    RemoveTable { table: TableId },
    /// A derived entry set (`Some`) or removed (`None`).
    Derived { key: RepKey, state: Option<DerivedState> },
    /// The id lease raised (`ADR-0018 amendment 1`).
    NextFileId { next: FileId },
}
```

- `ComponentEdit` keeps its variants and `apply` rules. It gains an encoding (item 26a/2), and
  its apply rules become part of the format (finding M8; ADR-0036 decision 1): payload version 1
  means exactly today's rules, and changing any of them bumps the version.
- The checkpoint's install (`checkpoint_capture.rs:476-535`) already computes one
  `ComponentEdit` per table and one `DerivedState` per representation. It now passes them as
  ops instead of building `next`. A table missing from the capture but present in the manifest
  gets `RemoveTable`, as the full replacement implies today.

#### Checkpointer (`crates/rizzdb-log/src/checkpoint.rs`; items 26a/2–3)

```rust
impl Checkpointer {
    /// Validates `edit` against the current manifest, makes it durable (an appended frame, or a
    /// roll) and applies it. Returns the files the edit stopped referencing (the caller retires
    /// them once memory no longer uses them). Under the manifest mutex (rank 6), as today.
    pub fn install_edit(&mut self, edit: ManifestEdit) -> Result<InstallOutcome>;
    /// Holds the current manifest's files and WAL for a backup (ADR-0040). O(files).
    pub fn hold(&mut self) -> FileHold;
}

pub struct InstallOutcome {
    pub unreferenced: Vec<(FileId, FileKind)>,
    pub rolled: bool,
}

/// While alive, no file the held manifest references is deleted and no WAL segment that its
/// `min_replay_from` needs is deleted. Dropped by the backup; release takes the manifest mutex.
pub struct FileHold { /* id, the held ManifestV2, its min_replay_from */ }
```

- `install(next: ManifestV2)` is kept for recovery's re-persist and the test support. It is
  implemented as a roll (a snapshot of `next`), so it stays correct for whole manifests.
- `RetireQueue` holds `(FileId, FileKind)` (mechanical; every caller knows the kind).
- A referenced-file index `HashMap<FileId, (FileKind, FileRef)>`, maintained per edit, makes the
  "referenced once" and "same kind and reference" checks O(edit).
- The listing check of new files (`checkpoint.rs:551-554`) becomes `open_read(name)?.len() ==
  f.len` per new file: O(edit) I/O, and it also catches a wrong length.
- The manifest number comes from a counter, not a listing: the highest `MANIFEST-*` number
  recovery saw (or bootstrap's 1), plus one per roll attempt, including failed ones.
- `cleanup` deletes, **in this order** (finding M9; today retired files go first,
  `checkpoint.rs:695-761`):
  1. manifests below the current number that this process knows of (recovery's listing and its
     own rolls), except `kept_manifests`, then `sync_dir`. Nothing below runs unless this
     succeeded;
  2. retired `(id, kind)` names not referenced by the current manifest or any hold;
  3. WAL segments whose successor starts at or below `min(current, holds) min_replay_from + 1`,
     from the WAL writer's in-memory segment list (`WalWriter` keeps it, seeded by recovery's
     listing, appended at rollover under the WAL's own state; a leaf lock).

  Because of this order, a file or segment is removed only once no older manifest that
  references it remains. P0 checkpoints and `.tmp` files are removed only by recovery.
- The tolerant remove (`checkpoint.rs:280-292`) asks `Vfs::exists(name)` after a failed remove,
  instead of listing the directory (finding L3).

#### Change-driven policy (`crates/rizzdb-txn/src/storage.rs`, `crates/rizzdb-lsm/src/compact.rs`; item 26a/4)

```rust
pub struct LsmConfig {
    // removed: pub max_memtable_age: Duration,
    /// Level 0 is merged into level 1 once `bytes(L0) × l0_overlap_ratio` reaches the
    /// overlapping level-1 bytes (the default is set by exit 3's pre-registered selection, not
    /// here); below that, tiered intra-L0 merges, and a pair merge at `l0_stop − 2` runs.
    pub l0_overlap_ratio: u64,
    // unchanged: l0_trigger (4; tiny 2), l0_stop (12), checkpoint_wal_bytes (64 MiB), ...
}
```

`StorageView` gains `active_wal_from: Option<u64>`, the WAL append counter
(`Durable::appended_counter`, `crates/rizzdb-log/src/lib.rs:226`) at the active memtable's first
entry.

#### Vfs (`crates/rizzdb-log/src/vfs.rs`; items 26a/1, 26b/2)

```rust
pub trait Vfs: Send + Sync {
    // ... existing methods ...
    // All four are required (no default), so no wrapper can lose one silently (finding L6).
    /// Takes the directory's exclusive lock; held until the guard drops.
    fn lock(&self) -> Result<Box<dyn VfsLock>>;
    /// Whether `name` exists (a stat, not a listing).
    fn exists(&self, name: &str) -> Result<bool>;
    /// Places the first `len` bytes of `name`, which the caller guarantees are durable and
    /// will never change, in `dest` as `to` (a new name). On `Ok` the content is durable in
    /// `dest`; its directory entry is durable after `dest.sync_dir()`. `copy_export` is the
    /// shared copy (`open_read`, `dest.create`, `append`, `sync`) that wrappers may call.
    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str, mode: ExportMode)
        -> Result<Exported>;
    /// The real directory behind this `Vfs`, if any (`StdVfs` links only into such a `dest`).
    fn local_dir(&self) -> Option<&std::path::Path>;
}

pub trait VfsLock: Send + Sync {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportMode { #[default] LinkOrCopy, Copy }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exported { Linked, Copied { bytes: u64 } }
```

- **`StdVfs::lock`** opens `LOCK` (create if missing, never truncated) and calls
  `File::try_lock()`. On Unix this is `flock`, which locks an open file description, so a second
  open in the **same** process conflicts too. LevelDB and RocksDB use `fcntl` locks, which are
  per process, and keep a process-wide set of locked names for that reason (LevelDB's
  `PosixLockTable`, `refs/leveldb/util/env_posix.cc:499`, used by `LockFile`, `:656`; RocksDB
  `env/fs_posix.cc:190-210`). `WouldBlock` maps to `DatabaseLocked`, every other error to `Io`.
  - **A process-wide set as a backstop** (finding L5): `StdVfs` also keeps a static set of the
    canonical lock paths it holds and refuses a second lock in the process before calling
    `try_lock`. On Linux NFS, `flock` is emulated with POSIX locks, which do not exclude within
    one process; the set restores that.
  - **Fork and exec:** Rust opens files with `O_CLOEXEC`, so the lock is not passed through
    `exec`. A `fork` without `exec` shares the open file description and the lock; RizzDB never
    forks, and the ADR names it as a limit.
- **`SimVfs::lock`**: a `locked` flag in the shared `Inner` (`sim.rs:262-283`), behind the
  `SimVfs` handle (`sim.rs:354-358`). Clones of one
  `SimVfs` behave as processes on one directory; `crash()` returns an unlocked instance (the
  process died). No file is created: the lock is not part of the crash model.
- **`StdVfs::export`**: with `LinkOrCopy`, `dest.local_dir()` set and `len` equal to the file's
  length, `fs::hard_link`; on `EXDEV`, `EPERM` or `ENOTSUP`, a copy. A copy reads through
  `read_into` in 1 MiB chunks, appends and `sync`s. **`SimVfs::export`** copies the source's
  **durable** content (an error if fewer than `len` bytes are durable: exporting unsynced bytes
  is a caller bug), creates the destination with that content already durable, and leaves its
  directory entry pending until `dest.sync_dir()`. It always reports `Copied` (decision 10).

#### Sessions (`crates/rizzdb-txn/src/txn.rs`, `accessors.rs`, `lib.rs`; item 26b/1)

```rust
/// How a transaction reaches the engine: borrowed (`Engine::begin`) or shared (`Session`).
/// Covariant in `'e`; `Deref<Target = EngineInner>`.
pub(crate) enum EngineRef<'e> { Borrowed(&'e EngineInner), Shared(Arc<EngineInner>) }

pub struct Txn<'e> { pub(crate) engine: EngineRef<'e>, /* unchanged */ }
pub type OwnedTxn = Txn<'static>;

/// A handle for transactions that does not borrow the engine.
#[derive(Clone)]
pub struct Session { inner: Arc<EngineInner> }

impl Engine { pub fn session(&self) -> Session; }

impl Session {
    pub fn begin(&self) -> Result<OwnedTxn>;            // Err(Closed) after the close
    pub fn begin_read_only(&self) -> Result<OwnedTxn>;
    pub fn read_at(&self, ts: Timestamp) -> Result<OwnedTxn>;
    pub fn sync(&self) -> Result<Timestamp>;
    pub fn is_closed(&self) -> bool;
}
```

- New errors in `rizzdb-core`: `Error::DatabaseLocked { message }` and `Error::Closed`.
- `EngineInner` gains `closed: AtomicBool` and `dir_lock: Box<dyn VfsLock>`, dropped last.
- `closed` is read at commit entry, in the write-stall loop (`storage.rs:700-774`) before each
  help step, inside the commit section, at the start of every storage and checkpoint step, and
  in the coverage and index-ready waits (`root.rs:312-325`, `build.rs:635-640`), which return
  `Closed` (finding M5).
- Background tasks already hold a `Weak<EngineInner>` (`lib.rs:286-296`, `:795`), so a session
  keeps no task alive. `Engine::drop` stops them as today.
- ADR-0017's pin age limits apply to owned transactions unchanged: a client that keeps one open
  gets `SnapshotTooOld` like any old pin.

#### Backup (`crates/rizzdb-txn/src/backup.rs`, new; item 26b/3)

```rust
#[derive(Clone, Copy, Debug, Default)]
pub struct BackupOptions { pub mode: ExportMode }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupReport {
    /// Every commit at or below it is in the backup, and none above it.
    pub backup_ts: Timestamp,
    pub files: u64,
    pub wal_segments: u64,
    pub linked_bytes: u64,
    pub copied_bytes: u64,
    /// Bytes of files retired during the backup that its hold kept.
    pub held_retired_bytes: u64,
}

impl Engine {
    /// Writes a backup into `dest`, which must hold no database (ADR-0040). An interrupted
    /// backup leaves a directory that `open` refuses with `ManifestMissing`; delete it.
    pub fn backup(&self, dest: Arc<dyn Vfs>, options: BackupOptions) -> Result<BackupReport>;
}
```

### Data formats

#### Manifest v8 (generation C; ADR-0036)

```text
MANIFEST-<n:020>
  snapshot frame:
    magic       8   "NXMAN\0\0\x08"
    salt        8   random (Vfs::random_u64), new per file
    body           format 2's layout (today's ManifestV2 encoding after its magic)
    crc32c      4   over magic ‖ salt ‖ body (as today's seal)
  edit frame (0 or more):
    salt        8   the file's salt
    seq         8   1, 2, 3, ... within the file
    len         4   payload bytes (≤ MAX_MANIFEST_LEN)
    crc32c      4   over salt ‖ seq ‖ len ‖ payload
    payload        version u8 (1), op count u32, ops (tag u8 + fields)
```

- **Op tags:** 1 `Checkpoint`, 2 `Table` (a sub-tag per `ComponentEdit` variant: 1 `Replace`, 2
  `RaiseReplayFrom`, 3 `AddL0Runs`, 4 `InstallBackfill`, 5 `ApplyLevelEdit`), 3 `RemoveTable`,
  4 `Derived`, 5 `NextFileId`. Entries and run references reuse the snapshot's encoders. An
  unknown op tag or payload version is `Unsupported` ("written by a newer binary").
- **Apply semantics** (finding M8): payload version 1 means today's `ComponentEdit::apply`
  rules (`manifest.rs:1229-1295`), written out in ADR-0036 decision 1. Goldens pin the result of
  each op on fixed base entries. Any change of a rule is a new payload version, and the old one is
  refused like any old format (D2).
- **Size** (finding L11): the volume rule alone would allow `2 × snapshot + 1 MiB + one edit`,
  which exceeds `MAX_MANIFEST_LEN` (64 MiB) above a ≈ 31 MiB snapshot. So a roll also happens
  whenever the next frame would cross 64 MiB, and a snapshot above 64 MiB is refused at encode,
  as today.
- **Validity of a file:** its snapshot frame is long enough and CRC-valid. Recovery uses the
  highest-numbered valid file (ADR-0012's rule, unchanged), then its edits. A CRC-valid snapshot
  that fails `decode_checked` is `CheckpointCorrupted` (finding M9).

#### Format generations and old files

| Generation | Phase | Manifest | WAL segment | Record payload | Run file | Index file |
| --- | --- | --- | --- | --- | --- | --- |
| B (today) | 25b | v7 | 6 | 6 | as 25a | v2 |
| **C** | 26a | **v8** (snapshot + edit log) | 6 | 6 | as 25a | v2 |

- No migration (D2). A v7 manifest is refused at open with `Unsupported`, naming Phase 26, and
  nothing is deleted. `create` on a directory with one refuses with `DatabaseExists`
  (`checkpoint.rs:857-881`'s pattern).
- `LOCK` is not an id-named, segment or manifest name: no reader parses it, and no cleanup
  touches it.

### Algorithms

#### Install (ADR-0036; item 26a/3)

Under the manifest mutex, as today:

1. **Validate** `edit` against `current` without changing it. Compute the touched entries' new
   values (`ComponentEdit::apply`, O(entry)) and check, in release builds too:
   - `checkpoint_ts` does not go back;
   - a file the current manifest references keeps its kind and reference;
   - each new file was allocated by this checkpointer (`[first_id, allocated)`) and exists with
     the recorded length (`open_read`);
   - each touched entry satisfies the structural rules;
   - no file is referenced twice (the referenced-file index).

   A violation is `CheckpointCorrupted` naming the manifest, and nothing is written.
2. **Roll or append.** A roll happens if the log is closed (after open or after a failure), if
   its edit bytes reach `max(manifest_roll_min, snapshot bytes)` (RocksDB's proportional rule,
   `db/version_set.cc:6069-6073`, `TuneMaxManifestFileSize`), or if the frame would take the file
   above `MAX_MANIFEST_LEN` (finding L11).
   - **Roll:** create `MANIFEST-<next>`; write the snapshot of `current` with the edit applied;
     `sync`; `sync_dir`. The file is current once the directory sync returns.
   - **Append:** append one edit frame and `sync_data`. No directory sync: the file exists.
3. **Apply** the edit to `current` and the referenced-file index, and update the stats
   (`installs`, `manifest_bytes`, new: `edit_bytes`, `rolls`). Run the runtime orphan scan
   (`checkpoint.rs:579-619`) after a roll or an append, as after today's install.
4. **On failure:**
   - after a roll's create: remove the file and sync the directory, as today
     (`checkpoint.rs:647-661`). **Any failed roll closes the current log** as well (round 2 M4):
     if the remove or its directory sync also failed, `MANIFEST-<n+1>` may survive CRC-valid. A
     later append to `MANIFEST-<n>` would then be invisible to a recovery that chooses `n+1`, and
     cleanup could delete inputs that `n+1` references. The next install therefore rolls again,
     to a number above every attempted one (the counter counts attempts). The failed attempts'
     names join the manifests this process knows of, so once a later roll succeeds, cleanup
     removes a surviving stale `MANIFEST-<n+1>` like any older manifest (round 3 L4).
     - If the failed roll's remove and directory sync succeeded, nothing of it can survive: its
       files are retired normally, and deletions are **not** suspended.
     - If they failed, its new files stay stranded and deletions stay suspended until a later
       roll succeeds. With a full disk every roll may fail, and deletions then stay suspended.
       That is a known limit; it needs space to recover.
     (`failed_roll_then_install`: a roll fails with its remove failing too, the next install
     succeeds, and a crash at every later point recovers the highest valid file with all its
     files present; the reviewer of round 3 traced every crash point and found no
     inconsistency);
   - after an append whose write or sync failed: the frame may or may not be durable. The log is
     **closed** (no further append to that file). The edit's new files are **stranded** (never
     deleted by this process), deletions are suspended, and the next install rolls. A restart
     may recover the edit or not; both states are consistent, since nothing the edit removed was
     deleted and nothing it added was deleted.

LevelDB's `VersionSet::LogAndApply` (`refs/leveldb/db/version_set.cc:777-859`) is the model:
one descriptor log per manifest, a snapshot when a new one is opened, one record per edit
synced before the version is installed. LevelDB names the current file through `CURRENT`
(`db/filename.cc:123-139`); RizzDB keeps ADR-0012's "highest valid number" instead, which needs
no extra file.

#### Recovery of a manifest (item 26a/2)

1. Choose the highest-numbered file whose snapshot frame is complete and CRC-valid; a torn one
   falls back to the next lower file. A CRC-valid snapshot that fails `decode_checked` is
   `CheckpointCorrupted` (finding M9). Today such a file falls back, but cleanup may already have
   removed what the older file references; with the new cleanup order that cannot happen, and a
   CRC-valid broken snapshot is a writer bug to report, not to skip.
2. Read edit frames in order. The first frame that is short or fails its CRC ends the log.
3. **Hole check:** the remaining bytes are searched for the file's 8-byte salt. Any match
   followed by a frame header with `seq` above the last applied one and a valid CRC is
   `CheckpointCorrupted` (an acknowledged edit after a tear cannot be dropped silently). This is
   the WAL's salted-tear rule applied to the manifest. A single writer appends a frame only after
   the previous one synced, and after a failure it never appends to the file again, so a genuine
   tear is always the last frame.
4. A CRC-valid frame that does not decode or whose ops fail to apply is `CheckpointCorrupted`. It
   is not a fallback to the previous file, because cleanup may already have deleted the files
   that file needs.
5. The final manifest must pass `decode_checked`, else `CheckpointCorrupted`.
6. The chosen file is never appended to by the recovering process: its first install rolls.
   Recovery's re-persist (`install(next)`) is a roll.

#### Freeze and level-0 rules (ADR-0037; item 26a/4)

The age rule's place in the storage step (`storage.rs:415-428`) takes the **WAL-retention
rule**: freeze the active memtable if `wal_appended − active_wal_from ≥ checkpoint_wal_bytes`.
The full-memtable and budget rules are unchanged. The checkpoint task stays volume-driven
(`storage.rs:520-530`), and representation files keep Phase 14's volume rule (`persist.rs:158-175`).
After this change, no storage, checkpoint or persistence decision reads the clock; the clock is
read only for pin ages, stall timeouts and backoffs.

**Level 0**, newest run first (`r1, r2, …, rn`). Let `B0` be its bytes and `O` the bytes of the
level-1 runs overlapping its key hull.
1. **L0 → L1** (today's L0 merge, or a trivial move) when `n ≥ 1` and `O = 0`, or `n ≥
   l0_trigger` and `B0 × l0_overlap_ratio ≥ O`. The run-count cap of round 1, which forced an
   L0 → L1 merge at `l0_stop − l0_trigger` runs whatever `B0`, is gone: with small flushes it
   fired every time and cost `1 + O / B0` (round 2 M1).
2. Otherwise, when `n ≥ l0_trigger`, a **tiered intra-L0 merge** (round 1 H1): take the newest
   start `i` from which a contiguous group `r_i..r_j` of at least `l0_trigger` runs has its
   largest at most 4 × its smallest, and extend `j` as far as the rule allows (the **maximal**
   group from the newest qualifying start).
   - The factor 4 replaces round 1's 2, which varying flush sizes defeated (5.4 rewrites at a
     0.5 MB mean; round 2 M1).
   - The group's runs are merged into **one** level-0 run at the group's position
     (`ComponentEdit::ApplyLevelEdit` at level 0, `manifest.rs:1277-1288`). An intra-L0 output is
     **never split** at `run_target_bytes` (8 MiB; round 1 M3): a split would hand level 0 as many
     runs as it merged.
   - The drop rule at the horizon is unchanged: shadowed entries go, and tombstones stay unless no
     older run (older L0 runs outside the group, and levels ≥ 1) overlaps their range
     (`compact.rs:37-44`).
   - Contiguity keeps level 0's source order (newer runs hold only newer entries).
3. **The cap** (round 2 M1): when `n ≥ l0_stop − 2` (10, and also 10 under tiny settings, whose
   `l0_stop` is 12; round 3 L3) and rules 1 and 2 do not apply, merge the adjacent pair with the
   smallest sum within level 0. As in rule 2 (round 3 L5), the output is **one run, never
   split**, at the pair's position. The drop rule counts the older level-0 runs outside the pair
   and all levels ≥ 1 as older runs, which matches `at_base`. The count drops by one per step, so
   after its steps level 0 holds at most 10 runs.
   - Flushes that land while the tree's one compaction slot is busy with a long merge add runs
     beyond that, up to the stall at 12 (round 3 L1). The margin is the stall, not `max_frozen`.
   - Round 3's timed model puts stalls at 1.6–5 % of the time for 1 MB flushes against 0 %
     today, and far fewer at small flushes. Exit 4's runs report stall counts and stall time.
4. **GC push-downs from level 0** (`compact.rs:20-24`; round 1 M3, round 2 M2). A tombstone-heavy
   level-0 run with `max_ts ≤ H` is pushed down only:
   - as part of an L0 → L1 merge that rule 1 allows, or
   - when the tree is **idle by volume** (round 2 M2, round 3 M3, L2), and the push-down is
     within its **cost limit**.

   **Idle by volume.** A tree is idle when all of these hold:
   - **The traffic flag is clear:** this tree's part of the active and frozen memtables holds no
     entry. This is today's work item 9 flag (`lsm.rs:2488-2549`), kept. Work item 9's exception
     is kept too: a push-down that is a trivial move is allowed even under traffic
     (`compact.rs:448-451`).
   - **No write or flush of this tree** for `checkpoint_wal_bytes` (C) of **global** WAL. The
     tree's mark is the WAL append counter at its last write into a memtable and at its last
     flush install that wrote a run **into this tree**: a table flush that writes no run into the
     key tree does not reset the key tree's mark. The mark is held in memory and set to the
     current counter at open.

   **Cost limit.** An idle push-down also needs the WAL appended since this tree's previous idle
   push-down to be at least `max(C, 4 × (B0 + O))`, so idle push-downs rewrite at most a quarter
   of the WAL per tree.

   When both hold, today's push-down (every L0 run plus the overlapping L1 runs into level 1)
   runs once.

   A trickle-written tree (one write shortly after each flush) has its traffic flag set almost
   always, so it is not idle. Without the flag and the limit, it would push down about `O` per C
   of other tables' WAL (round 3 M3).

   A database reopened more often than every C of WAL never becomes idle, since the mark resets
   at open (known limit).

   A tree that keeps flushing never pushes down from level 0 outside rule 1, so there is no
   per-flush push-down (round 2 L4). It is never re-merged within level 0 for its tombstones,
   which would keep them and loop. A fully idle database (no WAL at all) reclaims at its next
   writes, or at an explicit `checkpoint_flushing` or `lsm_compact_all`; that is a known limit.
   An explicit `checkpoint_flushing` marks every tree without traffic idle, without the volume
   interval and the cost limit, until its next flush, write or idle push-down (note 70).
   Push-downs below level 1 and GC rewrites in place (`droppable ≥ entries / 4`) are unchanged.
5. **Priority in the picker** (round 2 L8). Level 0's score is:
   - `B0 × l0_overlap_ratio / O`, when rule 1 applies (≥ 1; `O = 0` counts as ∞);
   - `n / l0_trigger`, when rule 2 or 3 has a group;
   - **0** otherwise: `n ≥ l0_trigger` with no group and below the cap is no level-0 work, so it
     blocks neither the scores of levels ≥ 1 nor GC, which runs only when no score is ≥ 1
     (`compact.rs:362-385`).

   The highest score ≥ 1 is compacted, ties to the lower level, as today. An idle push-down
   (rule 4) is a GC step.

**Termination without new writes** (amends `compact.rs:27-33`): the measure
`(Σ over entries of (LEVELS − level), number of level-0 runs)` decreases lexicographically at
every step.
- Merges, push-downs (idle ones included) and trivial moves move entries down, so the first
  component decreases.
- GC rewrites drop `droppable > 0` entries, so the first component decreases.
- Intra-L0 and cap merges leave the first component unchanged or lower (drops), and they lower
  the second by at least 1.

An idle push-down needs a WAL interval with no write or flush of the tree and its cost limit's
WAL, so without new writes it fires at most once per tree.

**Cost per flushed byte** (round 1 H1, round 2 M1, L3). Each byte is rewritten once per tier, and
then once more in the L0 → L1 merge, which costs `(B0 + O) / B0 ≤ 1 + l0_overlap_ratio` per L0
byte. That bound holds now, because only rule 1 merges into level 1. Expected values (draft
simulation, uniform flushes, `O` = 32 MiB, `l0_trigger` 4, cap 10):

| Flush size `f` | Ratio 1 | Ratio 2 | Ratio 4 |
| --- | --- | --- | --- |
| 64 KiB | 6.0 | 6.5 | 7.6 |
| 256 KiB | 4.7 | 5.5 | 7.1 |
| 512 KiB | 4.5 | 5.1 | 6.2 |
| 2 MB | 3.3 | 3.8 | 4.0 |
| 8 MB | 2.2 | 2.1 | 2.1 |
| 16 MB | 1.5 | 1.5 | 1.5 |
| Maximum over all cases (`O` 32–48 MiB, varying sizes) | 7.3 | 7.1 | 8.6 |

At 8 and 16 MB, four runs already give `B0 ≥ O`, so every ratio merges into level 1 at the
first trigger, about 2.1 and 1.5 (round 2 L3; round 1's "5" and "3–5" for ratio 4 were wrong).
These are draft figures from one uniform seed with 3 000 flushes, not bounds. Round 3's longer
runs (30 seeds, 30 000 flushes) put ratio 1's maximum at 7.85–8.39 and favour ratio 2 by more than
5 % at small varying flushes (round 3 M4). Exit 3's simulation, on the real picker, replaces them
and sets the default by the pre-registered rule (decision 7).
- Under ADR-0037, flushes are memtable-sized in the e-shop and `wa-eq` runs.
- Small flushes come from the budget rule (`storage.rs:430-462`), from the WAL-retention rule
  on a table with a small share of the WAL, and from `checkpoint_flushing`.
- The 0.7 MB flushes of `p25-post-1` came from the age rule, which is gone.
- The simulation has no tombstones. Push-downs from level 0, about half of today's merge bytes
  (cost model), obey rule 1 or rule 4.

#### Close (ADR-0039; item 26b/1)

`Engine::drop`:
1. `closed.store(true, Release)`;
2. take the **storage gate** exclusively and **release it at once** (a barrier; round 2 M3,
   round 3 H1). This waits for in-flight storage, help, checkpoint and `maintain()` entry points,
   each bounded by one step's work (ADR-0019) or one checkpoint;
3. stop the tasks (unchanged). A task blocked on the gate's shared side behind the barrier gets
   it once the barrier is released, re-reads `closed`, and leaves, so the join in `stop_tasks`
   (`executor.rs:43-47`, `:129-132`) cannot deadlock. Holding the exclusive side across this
   step would;
4. take the commit section and seal the WAL (`lib.rs:761-768`), then set `sealed`.

**The storage gate** is a reader-writer lock, rank 0, acquired only at **outermost entry
points** (round 3 M1):
- the storage, checkpoint, maintenance, build and WAL-spare task steps;
- a committer's `help()` in the stall loop;
- the public `maintain()`, `maintain_storage()`, `checkpoint()`, `checkpoint_flushing()` and
  `lsm_*` maintenance calls;
- the build task's `checkpoint_flushing`.

A thread-local "gate held" depth counter marks the thread. A nested entry point sees it and does
not acquire again, for example `help()` → `try_checkpoint` (`storage.rs:815-826`), `maintain()` →
`storage_step` and `checkpoint_step` (`maintenance.rs:13-31`), and `maintain_storage()` →
`checkpoint()`. Re-acquiring would deadlock: `std` read locks block new readers while a writer
waits, and the debug rank checker refuses an equal rank (`locks.rs:93-96`).
- A thread acquires the shared side only while it holds no engine lock (the rank checker
  enforces rank 0), or not at all when the flag says it already holds it.
- **The test checkpoint hook** commits under `checkpoint_run` (rank 1; `checkpoint_capture.rs:105`,
  `:343-345`). Its thread already holds the gate through `checkpoint()`, so a help step in that
  commit skips the gate and never takes rank 0 under rank 1.
- An entry point acquires the shared side only after reading `closed` as false, and reads it
  again once acquired. One that finds it set releases the gate and returns `Closed`. New shared
  acquisitions therefore stop as soon as `closed` is set, so the close cannot be starved.
- A committer's help step (`storage.rs:747-752`) holds the shared side across the step and
  releases it before waiting again.

A committer reads `closed` (Acquire) at three points:
1. at `commit()` entry;
2. in the write-stall loop before each wait and each help step (`storage.rs:700-774`), so a
   stalled committer neither flushes, nor compacts, nor checkpoints after the close;
3. inside the commit section, before it is assigned a timestamp.

At any of them a set flag returns `Closed` and appends nothing. The section serializes point 3
with the seal, so no frame follows the seal. Points 1 and 2 keep storage work from running after
the tasks stopped (finding M5). Storage and checkpoint steps check the flag first, and so do
`maintain()` and its helpers. The coverage wait (`root.rs:312-325`) and `wait_index_ready`
(`build.rs:635-640`) return `Closed`, since no task will finish their work. `Session::begin*`
checks `closed` first.

`Session::sync` returns `Ok(durable_ts)` without syncing only once `sealed` is set (round 3 M2):
the seal synced every commit. Between the close and the seal it syncs normally, and it returns
`Poisoned` if the seal failed. `EngineInner::sync`, which the flush's durable hook calls
(`lib.rs:280-289`), does not short-circuit. An in-flight flush in that window therefore makes its
`freeze_ts` durable before it installs, as today. A short-circuited sync there could install a run
ahead of the WAL and break the recovered prefix (README invariant 2).

`EngineInner::drop` (the last `Arc`) releases the directory lock.

#### Backup (ADR-0040; item 26b/3)

1. `dest.lock()`. `dest` must hold no database (no valid manifest, `holds_data` false, no names
   but `LOCK`), otherwise `DatabaseExists`. Refuse with `Poisoned` on a poisoned engine.
2. **Hold** (manifest mutex): `M = current` and a `FileHold` on M's files and on WAL from
   `M.min_replay_from + 1`.
3. **Seal** (finding M6). First, outside every lock, make sure a spare segment is ready
   (`wal_spare_step`, `lib.rs:773-777`), so the rollover renames a spare instead of creating and
   zero-filling a segment inside the section. This is best effort (round 2 L7): a concurrent
   rollover can take the spare before the section, and `SimVfs` makes no spares
   (`prefers_preallocation` is false, `vfs.rs:53-58`). The seal then creates its segment inside
   the section, as any rollover without a spare does; exit 8's hold measurement includes that
   case. Then, in the commit section, `Durable::seal_wal`
   (`crates/rizzdb-log/src/lib.rs:177`, calling `WalWriter::seal`, `wal.rs:1170-1188`) syncs the
   current segment and starts the next one (`next_segment`, `wal.rs:1251-1290`).
   - **Real cost:** the data sync, the spare's rename, its header sync and a directory sync: three
     syncs and a rename inside the section. Without a spare (preallocation off, or the spare
     failed), there is also a create and, with preallocation, a zero-fill.
   - Each backup adds one segment.
   - **`T`:** the sealed segment's `appended_through`. If the current segment holds no frames,
     `seal` returns without a rollover, and `T` is the writer's `appended_through`. Every frame at
     or below it then lies in earlier, already-sealed segments.

   The hold comes first, so
   every component of M has `replay_from ≤ T`. A hold taken after the seal could include a flush
   above `T` without its WAL records, which would break atomic publication (README invariant 2)
   in the restore.
4. **List** the source once and pick the segments from the one that holds `M.min_replay_from + 1`
   through the last one starting at or below `T`. All are sealed, so they are immutable.
5. **Export** every file M references (runs, `.sys`, `.idx`, `.tbl`) at its recorded length, and
   each chosen segment at its length, with `options.mode`. Then `dest.sync_dir()`.
6. **Manifest last:** write `dest`'s `MANIFEST-<M.n>` as a v8 snapshot of M with a fresh salt,
   `sync`, `dest.sync_dir()`. A crash before this point leaves `dest` without a valid manifest
   (refused at open).
7. Drop the hold and release `dest`'s lock. On an error, drop the hold, remove the files this
   backup created in `dest` (best effort), and return the error.

Restore is `Engine::open(dest)`: recovery replays `(M.min_replay_from, T]` from the copied
segments, which end cleanly at `T`. RocksDB's checkpoint (`utilities/checkpoint/checkpoint_impl.cc`)
is the model: file deletions disabled (`:480`), immutable files linked, others copied
(`:733-742`), the result renamed into place (`:552`). RizzDB disables deletions only for the held
files, and writes the manifest last instead of renaming a staging directory, because the `Vfs`
has no directories.

### Concurrency

- **Installs** stay serialized by the manifest mutex (rank 6, ADR-0019). The hold under it is
  shorter: one `sync_data` instead of `sync` plus `sync_dir`, and no listing or full encode.
- **`FileHold`** creation and release take the manifest mutex: O(files) to create, O(1) to
  release. A hold is dropped only by the backup's own code, never while a store or authority
  lock is held.
- **The WAL's segment list** is a leaf lock written at rollover (inside the commit section, which
  ADR-0003 allows for rollover) and read by cleanup and backup.
- **The backup's seal** holds the commit section for three syncs and a rename (a spare is
  prepared first), like `seal_on_close`. It is the backup's only hold of the section. Exit 8
  measures it per backup over 20 backups against the 100 ms bound.
- **Close vs commit:** the `closed` flag is set before the seal, and committers read it inside
  the section (loom model `close_races_commit`).
- **The directory lock** is taken before any other file operation of `open`/`create`, and
  released at `EngineInner`'s drop, after every task has stopped.

## Measurement

### Cost model of criterion 6

**Today, 600 s at 100 commits/s** (`docs/experiments/raw/p25b-post-1/wa-lsm-100.txt`, Phase 25b's
engine; `p25-post-1` in parentheses where it differs). 1 M-row LSM table, logical bytes ≈ 2.5 MB,
WAL ≈ 6.0 MB (2.44 ×; finding M2 corrected the draft's 5.4 MB).

| Source | `p25b-post-1` | Mechanism |
| --- | --- | --- |
| Flushes | 10 (all age freezes), 6.6 MB of runs | `max_memtable_age` 60 s |
| Compactions | 14, 318 MB (12, 249 MB); by kind 6 merges, 2 trivial moves, 0 GC, 6 push-downs (4, 4, 0, 4) | with 10 flushes the run-count trigger fires at most about twice; the rest are **tombstone push-downs from level 0** (`compact.rs:20-24`), each taking every L0 run plus the overlapping L1 (random keys overlap all of it). Push-downs carry about half of the merge bytes (round 2 L4) |
| Window total | 135.2 × logical (110.2 ×) | |
| Debt (forced flush, L0 drain, settle) | +23.5 × logical (55.7 MB of runs) | the drain rewrites L1, and the settle cascades into L2 |
| **With debt** | **158.7 × logical = 65 × WAL-only** (136.6 × = 56 ×) | target ≤ 10 × |

**Equal work** (protocol (b)). The reference is today's default rate over 600 s (≈ 600 000
commits, ≈ 24.6 MB logical): Phase 18 measured **7.3–7.8 × WAL-only with debt**
(`p18-baseline-1..3/wa-lsm.txt`, e.g. 17.51 ÷ 2.34), and 6.1–6.5 × without debt (finding M2: the
draft quoted the figure without debt).
- **The debt does not shrink with run length.** In `p25-post-1` it is ≈ 65 MB, about 2.6 × the
  logical change of an equal-work run, or ≈ 1.1 × WAL-only. Under ADR-0037, level 0 can hold up to
  `O` at the end of a run, so the forced drain can rewrite up to `O` more: up to ≈ 2.2 × WAL-only.
- **The window part.** ≈ 59 MB of WAL produces memtable-sized flushes (≈ 4–5 of about 10–12 MB of
  runs, the same flush bytes as today's ≈ 47 MB). Level 0 merges into level 1 about once every 4
  flushes at ratio 1, and level 1 cascades into level 2 as in today's default-rate run, which wrote
  ≈ 230 MB of merges. So the window costs about what today's default rate costs:
  ≈ 5.5–6.5 × WAL-only.
- **Estimate for `wa-eq-100` and `wa-eq`:** ≈ 6.6–8.7 × WAL-only with debt, and both rates within
  a few percent of each other, since the policy and the harness's checkpoints and `gc()` rounds
  are counted in commits (exit 4). The margin to 10 × is a factor of ≈ 1.15–1.5 (round 2 L6;
  round 1 gave the difference as a factor); a miss would come from the
  drain or the cascade, which the per-source bytes locate.

### Run plan

At decision log row 25's rates (`c3-standard-4-lssd` Spot, $0.08–0.09 an hour).

| Run | Commit | Suite and content | Duration | Estimate |
| --- | --- | --- | --- | --- |
| `p26-pre-1` | item 26a/0's last commit (bench only, engine unchanged) | `ops-pre`: `wa-eq-100` (≈ 100 min), `wa-eq` (≈ 10), `wa-lsm-100` (10.5), `wa-lsm-30` (10.5), `lsm-reads-unsettled` (≈ 5), build | ≈ 145 min | ≈ $0.21 |
| `p26-post-1..3` | item 26b/6's commit | `ops`: `ops-pre` plus `eshop-nvme`, `eshop-paced-nvme`, `latency-lsm`, `lsm-reads`, `recovery-lsm`, `backup-nvme` (20 backups and a window without, ≈ 8), `backup-pd` | ≈ 170 min | 3 × ≈ $0.24 |
| Control (only if the kernel differs from `p25b-post`'s) | Phase 25b's close | `columns` | ≈ 45 min | ≈ $0.07 |
| Contingency: one repeat | | `ops` | ≈ 170 min | ≈ $0.24 |
| **Total** | | | | **≈ $1.25; cap $2.0** |

- **Batches:** `p26-pre-1` alone, then `p26-post-1..3` as one batch (≈ $0.72). Each batch is far
  under the delegation's $5. P2's total budget is ≈ $20; spend is reported from billing at the
  close (row 25), not from these estimates.
- **Pre for the no-regression gates** is `p25b-post-1..3` (decision 12). If Phase 25b's close
  moves its results, the coordinator re-points exit 9 before `p26-post-1`.
- The criterion-6 runs stay on `SimVfs` (row 4: a byte ratio); `backup-*` and `recovery-lsm` run
  on the real disks.
- The user chose protocol (b), so `wa-eq-100` and `wa-eq` run in both suites (≈ $0.4). Both
  run `latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100`, at
  `--commit-rate 100` and at the default rate (finding M1).

### References

Read for this draft:
- **LevelDB** (`refs/leveldb`, at `2946558`):
  - `db/version_set.cc:777-859`, `LogAndApply`: one descriptor log per manifest, a snapshot
    (`WriteSnapshot`, `:1069`) when a new log is opened, one record per edit synced before the
    version is installed; `ReuseManifest` (`:994-1023`) appends to the old log only below a size
    limit.
  - `db/filename.cc:123-139`, `SetCurrentFile`: `CURRENT` written through a temporary file and
    a rename. RizzDB keeps "highest valid number" instead.
  - `db/db_impl.cc:225-245`, `RemoveObsoleteFiles`: the live set is `pending_outputs_` plus every
    live version's files, but it lists the directory each time (`GetChildren`), which RizzDB's
    cleanup stops doing.
  - `util/env_posix.cc:469-475` (`fcntl(F_SETLK)`), `:499` (`PosixLockTable`, the process-wide
    set) and `:656` (`LockFile`): `fcntl` locks do not conflict within one process.
- **RocksDB** (sparse clone at `883ce9c`, outside `refs/`; to be added to `docs/references.md`):
  - `db/version_set.cc:6069-6073`, `TuneMaxManifestFileSize`: a new manifest once the old one
    grows by a set percentage over its last compacted size. This is the roll rule.
  - `utilities/checkpoint/checkpoint_impl.cc`: `DisableFileDeletions` (`:480`); linking
    immutable files and copying the rest, with a link failure falling back to copies
    (`:733-742`); renaming the staging directory into place (`:552`).
  - `env/fs_posix.cc:190-210` and `:862-920`: `fcntl` locks plus a process-wide map, for the same
    reason as LevelDB.

Cited from general knowledge, not in the local `refs/`; the reviewer should check them:
- **RocksDB** `PickIntraL0Compaction` (`db/compaction/compaction_picker_level.cc`): merges level-0
  files among themselves when the L0→L1 merge is blocked or too costly. **Size-tiered compaction**
  (Cassandra's STCS: buckets of similar-sized tables, merged when a bucket reaches a minimum
  count) is the source of the tiered group rule.
- **`flock(2)` on Linux NFS** is emulated with POSIX byte-range locks (since Linux 2.6.12), which
  is why `StdVfs` adds the process-wide set.
- **SQLite** `os_unix.c` (the comment on POSIX advisory locks being released by any `close` of
  the file in the process) and the online backup API (`sqlite3_backup_step`, which copies pages
  and restarts when the source changes). RizzDB's backup needs no restart, because its files are
  immutable and the hold keeps them.
- `flock(2)`: locks belong to the open file description; Rust's `File::try_lock` uses it on
  Unix.

## Test plan

Each exit's tests, with the item that adds them. "Fails before" tests are checked on the item's
parent commit (Phase 24's retro).

- **Exit 1 (26a/2–3):** `installs_and_cleanups_list_nothing` (fails before);
  `failed_roll_then_install` (round 2 M4);
  `flush_edit_bytes_ignore_other_runs` (fails before); `manifest_bytes_are_amortized` (property,
  seeds via `RIZZDB_SEED`); `rolls_at_volume` (the rule's boundary, and a roll after open and
  after a failure); `failed_append_closes_the_log` (`SimVfs::fail_syncs_matching("MANIFEST-")`:
  the edit's files are stranded, deletions are suspended, the next install rolls, a crash then
  recovers either state); `retire_by_edit` (a compaction's inputs are retired from the
  outcome); the `manifest-install` note.
- **Exit 2 (26a/2):** `v7_manifest_is_refused` (nothing deleted; `create` says
  `DatabaseExists`); `newer_manifest_is_refused`; `torn_snapshot_falls_back`;
  `torn_last_edit_is_dropped`; `edit_after_tear_is_corruption` (the hole check);
  `invalid_edit_is_corruption` (CRC-valid, fails to apply); `invalid_snapshot_is_corruption`
  (CRC-valid, fails `decode_checked`); `cleanup_removes_manifests_first` (halts between the two
  steps); `unknown_op_is_unsupported`; the golden encoding of each op; `edit_apply_goldens` (each
  op's result on fixed base entries, `AddL0Runs`' skip and below-`replay_from` cases and
  `RaiseReplayFrom`'s maxima included).
- **Exit 3 (26a/4):** `storage_bytes_ignore_the_clock` (fails before; no pin across commits);
  `l0_cost_per_flushed_byte` (the picker simulation and its note); `l0_cap_merges_cheapest_pair`;
  `deleted_table_reclaims_when_idle`; `push_downs_are_not_per_flush`; `trickle_table_is_not_idle`;
  `idle_mark_ignores_other_trees_flushes` (a table flush with no key-tree run leaves the key
  tree's mark); `l0_score_zero_without_group`
  (GC runs while level 0 holds `l0_trigger` dissimilar runs);
  `wal_retention_freezes_quiet_memtable` (the WAL rule bounds replay without the age rule);
  `intra_l0_merge_keeps_versions` (property against `merge_all` at random horizons, with
  tombstones over older L1 runs); `intra_l0_output_is_one_run` (inputs above `run_target_bytes`);
  `tiered_group_selection` (factor 4, the newest start, the maximal extent, contiguity);
  `tombstone_push_down_waits_for_the_byte_rule`; `delete_heavy_l0_terminates`; the model
  differential and the work-bound tests under tiny settings; the deleted age tests listed in a
  note.
- **Exit 4 (26b/6):** the GCP runs; a local dry run of `wa-eq-100` at 10 000 commits checks the
  report lines, the checkpoint and `gc()` counts, and `lsm-reads --unsettled`.
- **Exit 5 (26a/1):** `second_open_is_locked` (`SimVfs`, `StdVfs`, through `CheckedVfs`);
  `child_process_open_is_locked` (a test binary re-executed as a child on the same directory);
  `crash_releases_the_lock`; `lock_file_survives_bootstrap_and_cleanup`;
  `holds_data_ignores_lock`; `open_race_has_one_winner` (200 iterations). Tests that kept two
  engines open on one directory are rewired, and listed in a note.
- **Exit 6 (26b/1):** compile-time `Send + 'static` assertions; `owned_txns_cross_threads`;
  `commits_after_close_are_refused`; `stalled_commit_after_close_is_refused` (no help flush runs);
  `waits_end_at_close`; `help_in_flight_finishes_before_seal`; `session_sync_after_close`;
  `nested_entry_points_take_the_gate_once`; `flush_during_close_syncs_first`; loom
  `close_races_task_entry`;
  `lock_held_until_last_session`; loom `close_races_commit` (in
  `close_loom.rs`); `close_stress` (1 000 iterations, one stalled writer).
- **Exit 7 (26b/2):** the `Vfs` contract's export cases on both implementations;
  `export_falls_back_to_copy` (`StdVfs` to a directory on another file system where the test host
  has one, otherwise an injected `EXDEV` through a test seam); `sim_export_requires_durable_bytes`.
- **Exit 8 (26b/3–5):** `backup_equals_snapshot` (50 seeds, a pin taken before the backup);
  `backup_seal_without_frames` (`T` when the current segment is empty);
  `backup_prepares_a_spare` (`StdVfs` with `WalPreallocation::On` and no concurrent rollover:
  no segment create inside the section, `CheckedVfs`; round 2 L7);
  `interrupted_backup_is_named` (`ManifestMissing` at open, `DatabaseExists` at a second
  backup); `backup_hold_defers_deletion`;
  `backup_refuses_nonempty_dest`; `backup_during_index_build` (the restore resumes the build);
  `backup_after_ddl` (a table created and one dropped between the hold and the seal);
  `backup_crash_points` (halts at every operation of one backup, as `build_crash_points` does);
  the crash loop's backup stream (item 26b/5).
- **Exit 10:** the campaigns and stress loops above; the definition of done at every item.

## Decisions

Resolved by agent judgment under the P2 delegation; the open question is listed separately.

1. **Which criterion.** The plan says "criterion 5's rate dependence". That is **P1's**
   criterion 5 ("write amplification follows change, not size"; P1 findings: "rate dependence
   open", 58.4 × at 100 commits/s). **P2's criterion 6** closes it (Phase 25's spec says the same,
   exit 13). The plan's wording is kept, and this spec gates P2 criterion 6.
2. **Rows 33(d) and 37(d) stay in P3.** The fd bound needs its own decision (an fd cache, or
   coalescing small runs on trivial moves, which is a compaction-shape change beyond the volume
   rule). At P2's scales, with the raised `ulimit -n`, it is not reached. ADR-0037's intra-L0
   merge reduces small L0 runs but not the trivially moved runs of insert-only loads, which are
   the 24 runs per million lines. The catch-up bound is a liveness defect of index attach, not
   operations. Phase 26 reports open run handles (exit 11).
3. **Edits, not diffs.** The record carries the caller's `ComponentEdit`, so a flush logs its runs
   and not its table's whole entry. A generic diff of `current` and `next` would log
   O(table's runs) per flush.
4. **No fallback past a valid broken edit** (ADR-0036 decision 4). A torn tail is dropped; a
   CRC-valid edit that does not apply is corruption, because the older manifests it would fall
   back to may already be deleted.
5. **The first install after open rolls**, so no process appends after another's tear.
6. **The age rule goes, with no time-based replacement.** ADR-0017's flushing bullet ("memtables
   retained only by pins older than 60 s are flushed") becomes "memory retained by pins is bounded
   by the write buffer and its budget rule". The WAL-retention rule bounds replay. This amends
   ADR-0014 and ADR-0017 through ADR-0037.
7. **`l0_overlap_ratio` is chosen by a pre-registered rule, with tiered intra-L0 merges, a
   pair-merge cap and idle push-downs** (round 1 H1, round 2 M1, M2, L1, L3, round 3 M4; the rule
   is the coordinator's).
   - **The rule:** exit 3's simulation, run on the real picker in item 26a/4, picks the ratio
     from {1, 2, 4} with the lowest maximum over every gated case and seed; within 5 % the smaller
     ratio wins. If the chosen ratio's maximum is above 8, the item stops for the coordinator.
     No default is written into this spec, ADR-0037 or the `LsmConfig` doc before that run.
   - **The draft figures** (round 2, one seed) favoured ratio 1 at every size up to 2 MB.
     Round 3's longer runs favour ratio 2 at small varying flushes (6.94 against 7.85), so the
     outcome is open.
   - The draft's merge-all rule had it backwards for small flushes (≈ 9.8 at ratio 1 against 6.8
     at 4), and round 1's L0 → L1 cap cost up to 13.9 at 64 KiB.
   - Level 0 holds up to `max(O / l0_overlap_ratio, l0_trigger × f)` bytes plus the last flush:
     up to about 2 × `O` with 16 MB flushes (four runs of 16 MB before the trigger; round 2 L9).
     That is at most 10 runs after its steps, more during a long compaction up to the stall
     (round 3 L1). Reads check them behind Bloom filters, and exit 4's read gates measure the
     cost.
8. **Format generation C** bumps only the manifest magic: the WAL, payload, run and index formats
   do not change (Phase 25's decision 13: bump only what changes).
9. **`flock`, a lock file that is never deleted, and no holder information.** Deleting a lock file
   lets a second process lock a new inode while the first still holds the old one. A holder's pid
   in the file is on the cut list, since the lock does not depend on it.
10. **`SimVfs` exports by copy only.** A link model across two simulated directories adds nothing
    the crash model can check, since both have the same durability. Links are tested on `StdVfs`.
11. **Split into 26a and 26b, and the cut rule.** 26a carries the P2 exit criterion and P9; 26b
    carries P11. Item 26b/6 measures both parts together, so the GCP batch is paid once. Cut
    rule: at the checkpoint after item 26a/3, if `A = git diff --shortstat <26a/0's last
    commit>..<26a/3's last commit> -- crates/` insertions project the phase above 15 000 lines
    (the [Size](#work-items) paragraph's `A ÷ 5 060 × 13 050`: 26a/1–3's estimate and the whole
    phase's, both at the middle ratio 2.6, so the rule no longer fires early; finding L1), the cut
    list applies in order. If it
    is not enough, the coordinator decides; moving a plan item (for example backup) to P3 goes to
    the user.
12. **No-regression pre = `p25b-post-1..3`** (Phase 25's decision 15 pattern). Only the
    criterion-6 runs, which `p25b-post` lacks, need `p26-pre-1`.
13. **Backup holds, not a global deletion switch.** RocksDB's `DisableFileDeletions` stops all
    deletion. A hold keeps only the held manifest's files and WAL, so a long backup does not keep
    every compaction's inputs.
14. **The hold comes before the seal** (algorithm step 3; atomicity of the restore).
15. **`Txn<'e>` keeps its lifetime, through `EngineRef`.** A second transaction type would
    duplicate most of `txn.rs` (2 100 lines) and every `Reader` implementation; a generic handle
    parameter would touch the 85 `Txn<'…>` sites in other files. The enum's `Deref` is one
    predictable branch per engine access (exit 9's commit p50 gate).
16. **The plan's wording is exceeded on two points** (finding L10). The plan asks for checkpoints
    and representation rewrites "driven by change volume". Checkpoints and representation files
    already are (`storage.rs:520-530`, `persist.rs:158-175`); what is not is the memtable's age rule
    and the level-0 run-count trigger. This phase removes the first and replaces the second, which
    the plan does not name. Both are the measured mechanism of the rate dependence (cost model),
    and both are recorded in ADR-0037 for acceptance with the spec.

## Open questions

1. **Decided by the user on 2026-11-22: (b), equal work** (decision log row 38). **Protocol of criterion 6 at 100 commits/s** (the user's: decision log row 6 forbids an agent
   from changing how a target is measured after seeing data; this spec was written after
   `p25-post`'s 600-s figure). The target, ≤ 10 × WAL-only at 100 commits/s with debt, is the
   same in every option.
   - **(a) Keep P1's protocol** (600 s, forced L0 drain): expected ≈ 14–15 ×, a recorded miss.
     The drain charges one rewrite of level 1 and its cascade to 2.2 MB of change, whatever the
     policy.
   - **(b) Equal work (recommended):** 600 000 commits at 100 commits/s and at the default rate,
     each with P1's debt. The gate is ≤ 10 × at 100 commits/s and within 1.2 × of the default
     rate. It measures "follows change at every rate" directly, and follows the equal-work rule
     of row 23. It costs ≈ $0.4 more and takes ≈ 100 min per run.
   - **(c) Amortized debt** in the 600-s window: cheap, but the deferred merges are modeled, not
     done.

   Whatever the answer, the 600-s figure of (a) is reported next to the gate.

## Work items

**Process.**
- Status goes `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-26a/<#>` or
  `phase-26b/<#>`.
- Each item is meant to stay within about 500 changed lines, mechanical lines counted separately.
- Review rounds follow items 26a/0–1, 26a/2–3, 26a/4, 26b/1–2, 26b/3–5.
- Items marked **deep** are reviewed at `ultra`, the others at `high`.
- Each round checks that every acceptance test exists, and that the "fails before" tests fail on
  the item's parent commit.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 26a/0 | Bench pre: the latency harness's `--commits N` stop, `--checkpoint-commits N` and `--gc-commits N` with their counts reported (M1), per-source byte lines (WAL, flush, merge by kind, `.sys`, `.idx`, manifest), L0 runs and bytes over time; `lsm-reads --unsettled` (M4); `CheckedVfs` `lists` counter (counted, not yet asserted); `manifest-install` command; suites `ops-pre` and `ops` (without `backup-*`); open run handles reported; `p26-pre-1` | Lines present on today's engine; a dry run of the suites (`RIZZDB_SUITE_DRY=1`); `p26-pre-1` in a note | Phase 25b closed | Reviewed (notes 1–5, 9) | `fedd290` |
| 26a/1 | Directory lock: `Vfs::lock` and `Vfs::exists` (required), `StdVfs` `flock` plus the process-wide set, `SimVfs` flag, `CheckedVfs` and test wrappers forward; taken first in `create`/`open`; `DatabaseLocked`; `LOCK` skipped by bootstrap and cleanup | Exit 5's tests; the rewired tests in a note; DoD | 26a/0 | Reviewed (notes 6–8) | |
| 26a/2 | **deep** Manifest v8: snapshot frame with salt, `ManifestEdit`/`EditOp` and their codec, apply semantics pinned (M8), recovery's read (tail, hole check, invalid edit, invalid snapshot), the size cap, generation C and fixtures (≈ 200 mechanical) | Exit 2's tests but `cleanup_removes_manifests_first`; encoding and apply goldens; DoD | 26a/1 | Reviewed (notes 10–15) | `2bd687a` |
| 26a/3 | **deep** `install_edit`: validation by the referenced-file index and `open_read` lengths, append or roll, failure rules, manifest counter, cleanup without listing and in the new order (manifests first, M9; retired `(id, kind)`; the WAL's segment list; `exists` in the tolerant remove), holds' data structure (no user yet); callers converted (checkpoint capture, LSM installs, lease, retire by outcome); crash loop's install hook on edits; **the cut checkpoint**; **600-run crash campaign** | Exit 1's tests (the `lists` counter now asserted); campaign passes; projected total in a note | 26a/2 | Reviewed (notes 16–25) | `18aa2d3`, the review fix of 26a/2–3 |
| 26a/4 | **deep** Change-driven policy: WAL-retention freeze replacing the age rule; the picker simulation first, then the byte rule, tiered intra-L0 merges (one output run), the pair-merge cap, push-downs under the byte rule or when idle by volume (the traffic flag kept, the per-tree mark, the cost limit), level 0's score; the ratio set by the pre-registered selection; ADR-0037's amendments; **300-run crash campaign** | Exit 3's tests; differential and work-bound tests under tiny settings; campaign passes | 26a/3 | Reviewed (notes 27–37) | `8a3d703`, the review fix of 26a/4 |
| 26b/1 | **deep** Owned sessions: `EngineRef`, `Session`, `OwnedTxn`; `closed` flag checked at commit entry, in the stall loop, in the section and in storage steps; the storage gate as a barrier at outermost entry points with a thread-local flag (round 2 M3, round 3 H1, M1); `sealed` for `Session::sync` (round 3 M2); waits return `Closed` (M5); `Session::sync` after close; the lock moved into `EngineInner`; loom model in `close_loom.rs` | Exit 6's tests; loom passes; DoD | 26a/4 | Reviewed (notes 38–44, 50) | `4b3cc9b`, the review fix of 26b/1–2 |
| 26b/2 | `Vfs::export`, `local_dir` (required); `copy_export`; `StdVfs` link and copy fallback; `SimVfs` durable copy; forwarding in every wrapper (≈ 80 mechanical) | Exit 7's tests | 26b/1 | Reviewed (notes 45–50) | `775033f`, the review fix of 26b/1–2 |
| 26b/3 | **deep** Online backup: `FileHold` in cleanup, spare prepared, hold-then-seal (`T` without frames), export, manifest last, error cleanup, `BackupReport` | Exit 8's local tests but the crash loop's | 26b/2 | Reviewed (notes 51–55) | `ba64e41`, `5aa44c4` |
| 26b/4 | Bench: `backup` command (`--dir`, `--dest`, `--rows`, `--commit-rate`, `--copy`, `--backups 20` with an equal window without, L8), suite `ops` gains `backup-nvme` and `backup-pd` | A local run on `StdVfs` with a restore check; dry suite | 26b/3 | Reviewed (notes 56–59; `backup-pd` cut, note 26) | `b3158c0` |
| 26b/5 | Crash loop: a backup stream (backups into a second `SimVfs` at random points, halted on either side; the restore checked against the model at `T`); `backup_crash_points`; **300-run crash campaign** | Campaign passes | 26b/4 | Reviewed (notes 60–64) | `7ab6d5a` |
| 26b/6 | Measurement: `p26-post-1..3` (plus the control if needed); `docs/archive/experiments/phase-26-results.md` | Exits 4, 8 (GCP part) and 9 met, or each miss recorded | 26b/5 | Implemented (notes 73–75) | `1422cae`, `960f5cb` (bench) |

**Size.** Non-mechanical estimates per item (code and the main tests), mechanical lines separate:

| Item | 26a/0 | 26a/1 | 26a/2 | 26a/3 | 26a/4 | 26b/1 | 26b/2 | 26b/3 | 26b/4 | 26b/5 | 26b/6 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Lines | 350 | 280 | 700 (+200) | 890 | 680 | 450 | 300 (+80) | 680 | 180 | 300 | 100 |

26a/3 is above the 500-line guide: the install, the cleanup and its callers must land together,
since a half-converted checkpointer would list and write full manifests on some paths. It is
reviewed at `ultra`.

- Round 1 added about 410 lines: 26a/0 +50 (M1, M4), 26a/1 +30 (L3, L5), 26a/2 +50 (M8, M9,
  L11), 26a/3 +20 (M9), 26a/4 +150 (H1, M3), 26b/1 +50 (M5), 26b/2 +80 mechanical (L6), 26b/3 +30
  (M6), 26b/4 +30 (L8).
- Round 3 added about 60 lines: 26a/4 +30 (the idle mark, the cost limit, the selection),
  26b/1 +30 (the entry-point flag, `sealed`, the loom case). The cut rule's figures move by less
  than 1 % and are left as they are.
- Round 2 added about 150 lines: 26a/3 +20 (M4), 26a/4 +80 (M1 cap, M2 idle push-downs, L8
  score), 26b/1 +50 (M3 gate, L9).
- **Phase 26a:** ≈ 2 900 non-mechanical plus 200 mechanical, ≈ 6 290–9 190 inserted at 2.1–3.1 ×.
- **Phase 26b:** ≈ 2 010 plus 80 mechanical, ≈ 4 300–6 310 inserted.
- **Together** ≈ 10 600–15 500 inserted, above L (Phase 24b inserted 8 368). The cut rule's
  figures follow: 26a/1–3 ≈ 1 870 non-mechanical, so the projection is `A ÷ (1 870 × 2.6 + 200)
  × (4 910 × 2.6 + 280)` = `A ÷ 5 060 × 13 050`, with the threshold at 15 000.

**Cut list** (decision 11), applied in order until the projection is at most 15 000:
1. Hard links: `StdVfs::export` copies only (`Exported::Linked` stays in the type). Exit 8's
   linked-bytes gate is recorded as cut; backups cost a copy (≈ −120 × 3.1).
2. `backup-pd` and the copy-fallback test through a second file system; the injected-`EXDEV`
   test stays (≈ −60).
3. `Session::read_at` and `Session::sync` (`begin` and `begin_read_only` stay; ≈ −40).
4. The `manifest-install` timing command; the byte gates of exit 1 stay (≈ −80).

**Not on the list:** the edit log's recovery rules, the hole check, the lock, the close's loom
model, the backup's hold, and the crash campaigns.

## Risks

- **The edit log's failure rules are new recovery code.** An append that fails after its bytes
  reached the disk leaves an edit that recovery may or may not see. The mitigations:
  - the log closes and the next install rolls;
  - the edit's files are stranded, and deletions are suspended;
  - `failed_append_closes_the_log` crashes both ways;
  - 26a/2–3 are deep, and the 600-run campaign runs with manifest sync faults.
- **The hole check costs a scan of a torn file's tail.** The scan is bounded by the file
  (≤ 64 MiB) and runs only after a tear.
- **The level-0 rule changes read paths and space.** Level 0 holds up to about 2 × L1's overlap
  (16 MB flushes; round 2 L9) in at most 10 runs. Point reads check them behind Bloom filters,
  and range and column scans merge them. Exit 4 gates both (`wa-eq-100`'s read operations,
  `lsm-reads --unsettled`; finding M4). Space holds up to about two extra L1s of bytes.
- **Tombstones stay longer in level 0** (round 2 M2). A tree that keeps flushing pushes
  tombstones down only with an allowed L0 → L1 merge, and a quiet one only after an idle WAL
  interval. Deleted space comes back later than today, but it does come back.
- **The picker simulation may move the default ratio** (finding H1). If a ratio other than 1
  wins, it becomes the default before item 26a/4 closes, and the cost model is recomputed in a
  note before `p26-post-1`.
- **Removing the age rule moves ADR-0017's guarantee** from time to memory. A quiet table under a
  long read-only pin keeps its memtable until the WAL rule fires. The write buffer's budget rule
  bounds the memory.
- **Criterion 6 may still be missed under equal work.** The estimate (≈ 6.6–8.7 ×) leaves a
  margin of a factor of 1.15–1.5, and the forced drain may be larger than today's (cost model). A miss is
  recorded, and the per-source bytes say whether the drain, the cascade or the window caused it.
  The 600-s figure is reported next to the gate either way.
- **Hard links share inodes.** A link is safe only for files that are never written again. Every
  exported kind is write-once (runs, `.sys`, `.idx`, `.tbl`, sealed segments; segments are never
  reused, row 36(b)). The active segment and manifests are never exported.
- **A backup's seal holds the commit section for three syncs and a rename** (more without a
  spare; finding M6), and a failed seal poisons the WAL (`wal.rs:1182-1187`), as every failed WAL
  sync does. Exit 8 measures the hold over 20 backups.
- **Lock semantics on unusual file systems** (NFS, some FUSE): `flock` may be local-only. This is
  a known limit, documented in ADR-0038.
- **Test churn from the lock:** tests that kept two engines on one `SimVfs` must be rewired.
  Item 26a/1 lists them.
- **No-regression noise** on untouched paths: control run first (Phase 25's rule).

## Known limits

- Backups are full: every byte is linked or copied. There is no incremental or point-in-time
  restore.
- A backup's destination is a separate `Vfs` directory. A backup into the source directory is
  refused.
- `flock` on network file systems is not a guarantee.
- `BatchStream` borrows its transaction; an owned stream for a server is P3.
- The open-fd bound (row 33(d)) is unchanged.
- Above a 32 MiB manifest snapshot (about 300 000 runs), the 64 MiB file cap rolls more often
  than the volume rule, and manifest bytes per install rise toward a snapshot per roll.
- A `fork` without `exec` would share the directory lock with the child; RizzDB never forks.
- Below 64 KiB, flush cost grows with `log(O / f)`, and adversarial flush-size streams cost about
  `log2(O / f)` rewrites per byte (≈ 9–10 at 64 KiB).
- A database reopened more often than every `checkpoint_wal_bytes` of WAL never idles a tree, so
  it never makes idle push-downs.
- With a full disk every manifest roll may fail, and deletions stay suspended. A fully idle database (no WAL at all) does not
  push tombstones out of level 0 until its next writes or an explicit `checkpoint_flushing` or
  `lsm_compact_all` (the flushing checkpoint's idle mark, note 70).
- An interrupted backup leaves a directory that the operator deletes (`ManifestMissing` at open).

## Review rounds

- **Round 1** (2026-11-22, an independent agent; verdict "approvable after fixes, no redesign"):
  1 high, 9 medium and 12 low findings. Every finding is accepted and resolved in the spec and
  ADRs; none was rejected. Two findings offered alternatives:
  - **H1:** the reviewer offered tiered intra-L0 merges **or** keeping merge-all with recomputed
    figures. The spec takes tiered merges, because merge-all is quadratic for small flushes,
    plus a run-count cap and a deterministic simulation that sets the ratio.
  - **M9:** the reviewer offered the cleanup order **and** treating a CRC-valid invalid snapshot
    as corruption. Both are taken. Either one alone closes the case; together, the order makes a
    fallback safe, and the corruption rule makes a writer bug loud.
- The user's decision on open question 1 (protocol (b), decision log row 38) came before the
  round. The round's M1, M2 and M4 refine that protocol (harness counts, the statistic, read
  gates); they do not change it.
- The fixes add about 410 estimated lines (Size), and the cut rule is recomputed (L1).
- Most fixes are local rules and recomputed figures. H1's tiered rule is a new rule in a deep
  item, so the author recommended a focused second round; the coordinator ran a full one.
- **Round 2** (2026-11-22, at `b2e5f80`; verdict "approvable after fixes"): 0 high, 4 medium and
  9 low findings. The reviewer's picker simulations (random keys, `O` = 32 MiB, trigger 4, stop
  12, cap 8, 400 flushes) drove M1, L1, L2 and L3. All findings are accepted; none was rejected.
  - **M1** offered two fixes: an intra-L0 merge at the cap, or documenting `1 + O / (cap × f)`.
    The spec takes the merge, as a pair merge, after a draft simulation of five cap actions,
    two size factors and two caps.
    - Round 1's L0 → L1 cap, at 8 or at 10: up to 32 at 64 KiB with varying sizes.
    - Merging the cheapest four runs: up to 23.7.
    - Merging all runs: up to 19.6.
    - Merging the cheapest adjacent pair, factor 4, cap 10: at most 7.3 at ratio 1 over every
      case.
  - **M3** offered a gate or a weaker claim; the spec takes the gate.
  - **L5** (raw data) is the coordinator's: `docs/experiments/raw/p25b-post-*` is committed with
    the Phase 25b results and only referenced here.
  - The round-2 fixes change rules in deep items 26a/3, 26a/4 and 26b/1: the cap action, idle
    push-downs, the storage gate and the failed-roll rule. A focused third round on those four
    rules was recommended.
- **Round 3** (2026-11-22, focused on those four rules, at `a1e1c57`; verdict "approvable after
  fixes"): 1 high, 4 medium and 5 low findings. Its scripts were the reviewer's (`r3/`: the
  level-0 model, the gate, seeds, long runs, adversarial streams, a hill climb, a timed model, and
  read amplification). All findings are accepted; none was rejected. The fixes are local:
  - **H1:** one step of the close order (the barrier).
  - **M1:** where the gate is taken.
  - **M2:** which sync short-circuits.
  - **M3:** two conditions on idle push-downs (the traffic flag kept, a cost limit).
  - **M4:** the simulation's protocol and a pre-registered selection. It replaces a hard-coded
    default, at the coordinator's instruction.
  - **Lows:** wording and limits.

  No rule outside the four that round 3 examined changes.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

1. **Item 26a/0, the latency harness** (`crates/rizzdb-bench/src/experiments.rs`).
   - `--commits N` ends the window after exactly `N` committed write transactions: a writer
     reserves a slot before it begins one and refunds it when the transaction commits nothing
     (its key was deleted), so neither writer overshoots. `--seconds` is ignored then.
   - `--checkpoint-commits N` and `--gc-commits N` replace the 10-s checkpoints and the 100-ms
     `gc()` rounds. The controller polls every 10 ms, and the rounds still due when the window
     closes are caught up before it closes, so a run of `C` commits runs exactly `⌊C / N⌋` of
     each: `wa-eq` and `wa-eq-100` report `harness_checkpoints_gc: [100, 6000]`. The shadow
     validator still drains every 100 ms (a check, not engine work).
   - Per-source bytes are `window_bytes` and `debt_bytes` (`ByteSources`): WAL, flushes, merges
     by kind (merge, trivial move, GC rewrite, push-down; a new counter
     `LsmStats::compaction_bytes_by_kind`), every `.run` byte, `.sys`, `.idx`, `.tbl` and the
     manifest. Exit 4's statistic `r` is printed as `with_debt_over_wal`.
   - Level 0 is sampled every 10 s and once at the window's end (`level0`, `level0_max`), from a
     new `LsmStatus::level0_bytes`. The stall time is `LsmLine::stall_time`.
   - The open run handles (exit 11) are the `SimVfs` handles of `.run` files at the window's end
     (`SimVfs::open_handles_ending`), beside the runs the published root names, and the handles
     per million **loaded** rows (`--rows`, not the live row count). `recovery-lsm` reports
     them per open, after the index covers (`RecoveryOpen::open_run_handles`).
   - **The read operations of exit 4** (for the coordinator): since Phase 25b the latency run's
     readers do point reads and index facet counts only; the projection's column aggregate
     scan is gone (decision 15(a) of Phase 25b; the reader's share became a point read). The
     read gate of `wa-eq-100` can therefore cover only `point read` and `index facet count
     (Zipf category)`; nothing was added to the workload.
   - A local run at 100 000 rows and 10 000 commits (release, 2 000 commits/s) printed every
     line: 10 000 commits, `[100, 100]` rounds with `--checkpoint-commits 100 --gc-commits 100`,
     `r` = 14.3.
2. **Item 26a/0, `lsm-reads --unsettled`.** After the settled load (and its deletes of every tenth
   key), `rows / 10` updates of random present keys commit, 1 000 per transaction, with no
   settle and no flushing checkpoint after them; the kinds then reopen the engine as usual, so
   the updates are read from whatever runs the storage tasks wrote and from the replayed WAL.
   It runs the LSM and the column-primary tables only (the reference table has no level 0); the
   reports' run names end in ` unsettled`. Locally at 1 M rows (release) it took 2 min 9 s.
3. **Item 26a/0, `manifest-install`** (`crates/rizzdb-bench/src/manifest_install.rs`). Each case
   is a fresh engine on `SimVfs` with no executor. The other runs come from one-row flushes of
   `max(1, runs / 20)` other LSM tables, at most ten per tree (below `l0_stop`); then a target
   table's one-row `lsm_flush` (its run's write and install) is timed `--installs` times (200),
   its level 0 drained untimed every eighth flush. The run write is constant, so the time's
   growth is the install's. On today's engine (release build, this machine): median 0.42 ms with
   10 other runs and 2.72 ms with 2 000, **ratio 6.5**; 16 KB and 173 KB of manifest per
   install, one listing per install. Exit 1's figure (≤ 2) is measured again after item 26a/3.
4. **Item 26a/0, `CheckedVfs`** counts every `Vfs::list` into `LsmStats::vfs_lists`
   (bootstrap's and recovery's included); item 26a/3 asserts it.
5. **Item 26a/0, suites** (`scripts/bench/gce-startup.sh`). `ops-pre` runs `wa-eq-100`, `wa-eq`,
   `wa-lsm-100`, `wa-lsm-30` and `lsm-reads-unsettled`; `ops` adds `eshop-nvme`,
   `eshop-paced-nvme`, `latency-lsm` and `lsm-reads` with `columns`' arguments, and
   `recovery-lsm`; item 26b/4 adds `backup-*`. The gateway checks suite names by pattern only
   (`SUITE_RE`), so it needs no change. `p26-pre-1` is suite `ops-pre` (its commit: note 9, which supersedes this note's first choice of item 26a/0's commit).
   **For the coordinator:** `p25b-post-1..3` ran `columns`, which has no `recovery-lsm`, so
   exit 9's `recovery-lsm` gate has no pre in them.
6. **Item 26a/1, the lock's place and lifetime.** The guard is a field of `Engine` (the handle),
   declared after `inner`, so it is released after `Engine::drop` stopped the tasks and sealed
   the WAL and after the shared state dropped; item 26b/1 moves it into `EngineInner`. Both
   `create` and `open` lock the `Vfs` they are given as their first file operation, before the
   `CheckedVfs` wrap (which forwards `lock` and `exists`, tested in
   `checked_vfs::tests::lock_and_exists_are_forwarded`). A refused `create` returns
   `DatabaseLocked` before `DatabaseExists` is decided.
7. **Item 26a/1, `StdVfs::lock`.** `LOCK` is opened with create and no truncate; the process-wide
   set holds the lock file's canonical path (`fs::canonicalize`, so two spellings of one
   directory conflict) and is checked before `File::try_lock`. The guard closes the file, then
   removes the entry. `SimVfs::lock` is not an operation of the crash model (not counted, never
   halted, no file); `SimVfs::exists` is one (counted, halted). The private `SimVfs::lock` helper
   (its state mutex) is renamed `state` so that `lock` means the trait method. `Vfs::exists` has
   no caller yet (item 26a/3's tolerant remove).
8. **Item 26a/1, rewired tests: none.** The whole workspace passed with the lock in place
   (1 235 tests): no test kept two engines open on one directory; the crash loops and the
   recovery tests open `crash()`'d instances, which are unlocked. The exit-5 tests are in
   `crates/rizzdb-txn/tests/dir_lock.rs` (`second_open_is_locked`, `child_process_open_is_locked`,
   `crash_releases_the_lock`, `lock_file_survives_bootstrap_and_cleanup`,
   `open_race_has_one_winner`), `rizzdb-log`'s `holds_data_ignores_lock` (bootstrap leftovers and a
   cleanup beside `LOCK`), and the unit tests of both `Vfs` locks.

9. **Coordinator's decisions after item 26a/0–1** (2026-11-22).
   - Exit 4's read gate covers the latency run's point read and facet count. The latency workload
     has had no column aggregate reader since Phase 25b, and none is added; scan read cost under
     the new level-0 shape is gated by `lsm-reads --unsettled` (exit 4, ≤ 1.15 ×).
   - Exit 9's recovery gate is re-pointed to `p26-pre-1`: `ops-pre` gains `recovery-lsm-pre`
     (the `p25b-post` runs, suite `columns`, have no recovery run). `ops` therefore runs recovery
     twice; the post figure is `recovery-lsm`.
   - Open run handles per million rows divide by the loaded rows; that is the stated unit.
   - `p26-pre-1` runs at the commit of this note (26a/0's harness plus 26a/1's lock, which writes
     no bytes on the measured paths).
10. **Item 26a/2, the snapshot frame's end.** Format 2's body has no length field, so recovery
    finds the snapshot's end from its framing (`entry_count`, then each entry's `body_len`) and
    checks the CRC there (`snapshot_frame_len`, `crates/rizzdb-log/src/manifest.rs`). A framing
    that runs past the file is a torn snapshot, and so is a framing that ends at the wrong place
    (an `entry_count` one too small puts the CRC check on an entry's bytes). Format 7's rule "bytes
    after the last entry" is gone: edit frames follow the snapshot. The fixed part grows by the
    salt (44 bytes, `entry_count` at offset 40).
11. **Item 26a/2, format bytes and the size cap.**
    - Bytes 0 to 7 keep the older formats' rule, a CRC over the whole file. When it is valid, the
      file is refused as that format (7: `MANIFEST_V7_UNSUPPORTED`, "a database written before
      Phase 26", now in `is_old_manifest_reason` with formats 1 to 6); otherwise it is torn.
    - A byte of 9 or more is refused on the magic alone ("manifest format N", a newer binary's).
      Its layout is unknown, so no CRC can be checked, and skipping it could hide a newer file.
    - A manifest file above `MAX_MANIFEST_LEN` (64 MiB) is `CheckpointCorrupted`, reported
      unread. Before Phase 26 it was skipped as invalid; a writer never makes one (exit 1c), and
      falling back past it could drop acknowledged edits.
    - `create` on a directory whose newest manifest is corrupted says `DatabaseExists`.
    - **Confirmed by the coordinator** (2026-11-22): a file above 64 MiB is
      `CheckpointCorrupted`, because the writer never produces one (L11 rolls first); `create`
      over a corrupted manifest says `DatabaseExists`, because it never deletes data.
12. **Item 26a/2, the edit payload's encoding** (`crates/rizzdb-log/src/manifest/edit.rs`, module
    documentation; goldens in `edit_op_goldens` and `edit_frame_golden`).
    - Tree kinds are `1` rows, `2` keys, `3` index plus its id. Levels are one byte (a level
      above 255 is written as 255, which the apply rules refuse anyway).
    - `Replace` carries the table's entry and `Derived` a derived entry exactly as the snapshot
      frames them (kind, `kind_version`, `body_len`, body). `Derived` has a sub-tag, `0` removed
      (then `rep`, `id`) or `1` set (then the entry).
    - **Unsupported** (a newer binary's, Data formats' rule extended): a payload version other
      than 1, an unknown op tag, `ComponentEdit` sub-tag or `Derived` sub-tag, and in a carried
      entry an unknown kind, `kind_version`, `rep` or kind 4 state (the snapshot's rules).
    - **Invalid** (corrupted): an unknown tree tag or index state, rep 1 (a retired projection),
      an entry of the wrong kind for its op, a payload not consumed exactly.
13. **Item 26a/2, the apply rules the spec did not state** (part of payload version 1;
    `ManifestEdit::apply_to`, goldens `edit_apply_goldens_*`).
    - The ops of one edit apply in order, and later ops see the earlier ones' results.
    - `Checkpoint`: an equal `checkpoint_ts` is allowed. It sets the system entry's
      `replay_from` to it, as `decode_checked` requires.
    - `RemoveTable` of a table without an entry is an error. So is `Derived { state: None }` of
      a representation without one. `Derived { state: Some }` creates or replaces the entry.
    - `NextFileId` below the current `next_file_id` is an error; an equal one is allowed.
    - The manifest-wide rules (`ManifestV2::check`: ids below `next_file_id` and referenced
      once, derived points at most `checkpoint_ts`, the system's `replay_from`) are checked once
      after the last edit (recovery step 5), not per edit. An op that fails leaves the manifest
      partly changed; recovery fails, and item 26a/3's install validates first.
    - **Confirmed by the coordinator** (2026-11-22): removing a missing table or derived entry
      is an error (strict apply), since edits are derived from the in-memory manifest that
      holds them.
14. **Item 26a/2, recovery's read** (`decode_v8`).
    - A CRC-valid frame whose `seq` is not the last applied plus one (repeated, skipped, or not
      starting at 1) is `CheckpointCorrupted`, like a frame that does not decode.
    - The hole check searches the bytes from the tear on for the file's salt. A CRC-valid frame
      there with a higher `seq` is a hole. One with a `seq` at or below the last applied edit is
      not a lost edit and is ignored, and a frame under another salt is not this file's.
    - An unsupported edit fails recovery with `Unsupported` ("`MANIFEST-n` was written by a newer
      binary: edit N: ..."), never a tear.
    - `ManifestDecode` gains `Corrupted`, which `newest_valid_manifest` returns as
      `CheckpointCorrupted` naming the file. `Invalid` now means torn only.
15. **Item 26a/2, writers and fixtures.**
    - Until item 26a/3 every manifest write (install, lease extension, bootstrap, the
      fixture builder) writes a format 8 file that holds only its snapshot, under a new salt
      (`Vfs::random_u64`). On `SimVfs` this draws one more value per manifest from the seeded
      random stream, so a seeded run's WAL salts differ from before.
    - `ManifestV2::encode` takes the salt.
    - New fixture helpers in `rizzdb_log::testing`: `rewrite_manifest_format` (a snapshot-only
      file to an older layout without the salt, or a newer format byte) and
      `append_manifest_edit`.
    - Tests changed:
      - `oversized_manifest_is_skipped_unread` is now `oversized_manifest_is_corruption_unread`.
      - `newest_valid_manifest_spans_both_formats` expects corruption for its broken snapshot.
      - `manifest_v8_is_refused` became `newer_manifest_is_refused` (formats 9 and 255).
    - Exit 2's tests:
      - in `rizzdb-log`'s `manifest/edit_tests.rs`: `torn_snapshot_falls_back`,
        `torn_last_edit_is_dropped`, `edit_after_tear_is_corruption`,
        `invalid_edit_is_corruption`, `invalid_snapshot_is_corruption`,
        `final_manifest_breaks_a_rule_is_corruption`, `unknown_op_is_unsupported`,
        `edit_decode_classifies_failures`, `edits_after_the_snapshot_are_applied`, the golden
        encodings and `edit_apply_goldens_*`, one per op;
      - in `rizzdb-txn`'s `tests/recovery_v2.rs`: `v7_manifest_is_refused`,
        `newer_manifest_is_refused`, `appended_edits_are_recovered` and
        `invalid_edit_refuses_open_and_deletes_nothing`, the last on every storage.
16. **Item 26a/3, the install** (`Checkpointer::install_edit`, `crates/rizzdb-log/src/checkpoint.rs`).
    - The edit is applied to the current manifest in place (`ManifestEdit::apply_undoable`,
      O(touched entries)) and undone if a check fails. The checks compare the touched parts'
      files before and after with the referenced-file index. A new file is checked with
      `Vfs::exists` and then `open_read(..).len()`; I/O errors pass through unchanged, and a
      broken rule is `CheckpointCorrupted`. Debug builds also run `ManifestV2::check` on the
      result (O(manifest)).
    - The checkpoint capture's derived-file and full-state-file checks now compare against the
      representation's or the table's own current entry (O(1)), not every file of the manifest.
    - `install(next)` (whole manifests: recovery's tests and the full-state writer path) is a
      roll. It returns an `InstallOutcome` too.
17. **Item 26a/3, rolls and the counter.**
    - The bootstrap's `MANIFEST-1` stays open for appends (this process wrote and synced it). A
      recovered checkpointer starts closed, so its first install rolls.
    - The counter starts above every `MANIFEST-*` of recovery's listing. Every attempt takes a
      number and joins the known manifests, failed ones included; a failed one whose file was
      removed and the directory synced leaves them again (review of 26a/2–3).
    - The volume rule is checked before the append: the file rolls once its edit bytes already
      reach `max(roll_min, snapshot bytes)`. A roll writes the current manifest with the edit
      applied.
    - `LsmConfig::manifest_roll_min` (1 MiB; tiny 4 KiB) is set on the checkpointer when the
      engine starts.
    - New stats: `rolls` (the bootstrap's file counts as one) and `edit_bytes`. `installs`
      counts every installed change.
18. **Item 26a/3, failures.**
    - A failed append closes the log, strands the edit's new files and suspends deletions.
    - A failed roll closes the log. It strands and suspends only if removing its file, or the
      directory sync after that, failed.
    - Any successful install lifts the suspension; after a failure that install is always a
      roll.
    - Lease extensions still skip the runtime orphan scan (Phase 25's R2-M4).
19. **Item 26a/3, cleanup.**
    - The order is ADR-0036 decision 6's: superseded known manifests and a `sync_dir` first,
      then the retired `(id, kind)` files, then covered segments.
    - Segments come from the WAL writer's `SegmentList`. It is seeded by its listing at create
      and recovery, gets an entry at each rollover, and is handed over by `Durable::create` and
      `recovery::finish`. A checkpointer without the list deletes no segment (some unit tests).
    - P0 checkpoints and `.tmp` files are removed by `Checkpointer::remove_leftovers` from
      recovery's listing, in `recovery::finish`.
    - The orphan scans that list (`orphans`, `remove_orphans`) run in recovery only.
20. **Item 26a/3, holds** (no user yet).
    - `Checkpointer::hold()` registers the current files and `min_replay_from` in a registry
      shared with the `FileHold`, guarded by a leaf mutex (O(1) per release).
    - A hold is registered under the manifest mutex, and cleanup reads the registry under it.
    - **Deviation:** the release takes the registry's leaf lock, not the manifest mutex (the
      Checkpointer section says the manifest mutex). A release during a cleanup only keeps a
      file one cleanup longer. Item 26b/3 can still take the mutex if the backup needs to.
21. **Item 26a/3, retirement and the callers.**
    - `RetireQueue` holds `(FileId, FileKind)`, and `ComponentFiles::allocate` takes the kind.
    - The checkpoint is one edit:
      - `Checkpoint`;
      - `Derived` for every captured representation whose state changes, and `Derived(None)`
        for an entry no captured representation names;
      - `Table` for every captured table whose entry changes;
      - `RemoveTable` for a manifest table missing from the capture.
    - The checkpoint retires the outcome's files at once. The LSM installs (flush, compaction,
      trivial move, GC rewrite, backfill) send one `Table` edit and ignore the outcome: their
      runs are retired when their handles drop, because an older `Version` may still read them.
    - The lease extension is one `NextFileId` edit.
    - The crash loop's install hook counts `CheckpointStats::installs`, since an appended edit
      keeps the manifest's number. Its durability check used to require the whole manifest file to be
      durable. Now the file's durable bytes must decode on their own and be a prefix of what the
      crash kept. After a halted append the current file ends in an unsynced frame, which a
      crash may drop (a torn tail) or keep (CRC-valid). Both states are consistent (ADR-0036
      decision 5). Random seeds of the async crash loops found these cases, on LSM storage with
      and without preallocation.
22. **Item 26a/3, tests.**
    - Exit 1's tests:
      - in `rizzdb-log`'s `checkpoint/edit_log_tests.rs`: `failed_roll_then_install`,
        `failed_append_closes_the_log`, `rolls_at_volume`, `manifest_bytes_are_amortized` (24
        seeds), `retire_by_edit`, `cleanup_removes_manifests_first` (exit 2), and
        `a_hold_defers_deletion_until_dropped`, `an_install_appends_one_synced_frame`,
        `install_edit_checks_its_files`, `a_frame_past_the_size_cap_rolls`. The failed-roll and
        failed-append tests also assert that the error paths list nothing (`Vfs::exists`
        answers);
      - in `rizzdb-txn`'s `tests/manifest_log.rs`: `installs_and_cleanups_list_nothing` (row and
        column-primary tables, tiny settings, after create and after open) and
        `flush_edit_bytes_ignore_other_runs` (219 bytes with 10 or 2 000 other runs).
    - The "fails before" check is by note 3's figures: on the parent commit an install listed
      once and wrote 16 KB or 173 KB. The new tests use item 26a/3's API, so they do not compile
      there.
    - Rewired tests:
      - a test hook `Engine::close_manifest_log` makes the next install roll. It is used by the
        roll-failure tests of `carry_forward.rs` (3) and by the interleaved checkpoint of
        `checkpoint.rs` (the torn-newer case);
      - tests that counted installs by manifest number count `checkpoint_stats().installs`
        (`persisted_decisions.rs`, `lsm_campaign.rs`), or use `checkpoint_ts`
        (`lsm_storage.rs`);
      - `lsm_campaign`'s minimum operation count is 2 (an append and its sync);
      - several `v2_tests` expectations follow the new numbering and order.
    - The crash loop's pinned seeds were searched again (`release-checked`, from 0):
      `PIN_REFERENCE` 4, `PIN_REFERENCE_PREALLOCATED` 21, `PIN_LSM` 24, `PIN_LSM_PREALLOCATED` 76, and `SEED_LSM` 950
      (searched from 897).
23. **Item 26a/3, `manifest-install` and `SimVfs`.**
    - The first local run after the conversion gave a ratio of 3.64. Bytes were equal (219 per
      install) and there were no listings.
    - A profile showed 76 % of a timed flush in `SimVfs`'s rule 7 (freeing file objects): it
      scanned every file at each `remove`, `sync_dir` and file close, and `sync_dir` cloned the
      directory map. That is the simulated file system's own cost, not the engine's.
    - `SimVfs` now frees by per-object reference counts, and `sync_dir` replays the pending
      operations on the durable entries (debug builds assert that this equals the current
      entries). The crash model and the random streams are unchanged.
    - Release build, this machine: median 164 µs with 10 other runs and 175 µs with 2 000,
      **ratio 1.07** (a second run 1.04). Before the phase it was 6.5 (note 3).
24. **Item 26a/3, the cut checkpoint** (decision 11). `A` is the inserted lines of items
    26a/1–3: `f436c3e` and `07df571` (26a/1, 742), `2bd687a` (26a/2, 2 708) and item 26a/3's
    commit (2306), so `A` = 5756. The projection is `A ÷ 5 060 × 13 050` ≈ 14845, below the
    threshold of 15 000, so the cut rule does not fire and nothing is cut. The margin is small
    (about 1.0 %). Item 26a/3 is over its estimate: about 1 000 of its inserted lines are tests,
    1 300 of item 26a/2's are, and rustfmt spreads the goldens.
25. **Item 26a/3, the 600-run crash campaign** (`release-checked`, seeds 1000–1099 × reference,
    LSM and column-primary storage × 0 % and 50 % `Async`, `--rows 300 --iterations 2`): 600
    passed, 0 failed.

26. **Cut checkpoint after the review of 26a/2–3** (coordinator, 2026-11-23; decision log row 41).
    A = `git diff --shortstat fedd290..3ae9dd0 -- crates/` insertions (6 062) minus `bbedad4`
    (35, an unrelated test fix) = 6 027; projection ≈ 15 544 > 15 000. Cut-list items 1–3
    apply: `StdVfs::export` copies only (`Exported::Linked` stays in the type; exit 8's
    linked-bytes gate is cut, not missed), no `backup-pd` and no second-file-system fallback
    test (the injected-`EXDEV` test stays), no `Session::read_at` / `Session::sync`. Item 4 is
    not cut (the `manifest-install` command already exists). Projected ≈ 15 070; no further
    cuts.

27. **Item 26a/4, the pre-registered selection** (`crates/rizzdb-lsm/tests/l0_policy.rs`,
    `l0_cost_per_flushed_byte`; exit 3's protocol as written: 9 flush sizes × uniform and varying
    streams × 10 seeds × `O` of 32, 40 and 48 MiB, each case to `50 × O` flushed bytes, ratios 1, 2
    and 4). "MB" in the flush sizes is read as MiB. The uniform streams are deterministic, so their
    10 seeds give one value.
    - **Maxima over every gated case and seed:** ratio 1 **7.754** (64 KiB varying, `O` 48 MiB),
      ratio 2 **7.369** (64 KiB uniform, `O` 40 MiB), ratio 4 **8.698** (64 KiB uniform, `O`
      48 MiB). The lowest is ratio 2's; ratio 1 is 5.2 % above it, outside the 5 % tie, so the
      default is **2** (`rizzdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO`, `LsmConfig::l0_overlap_ratio`).
      Its maximum is at most 8: the gate passes.
    - Medians and maxima per case, ratio 2: 64 KiB 6.2–7.4, 256 KiB 4.6–5.9, 1 MiB 3.5–4.4,
      4 MiB 2.2–3.3, 16 MiB 1.3–1.7. The test prints the whole table.
    - Steps per flush 0.41 / 0.37 / 0.34 (ratios 1 / 2 / 4); at most 3 steps after one flush; at
      most **9** level-0 runs after a flush's steps (the cap is 10). The fewest L0 → L1 merges in a
      case is 14 (16 MiB varying flushes, where level 0 overshoots `O`), not "about 50"; the test
      asserts at least 10.
    - **Adversarial streams** (reported, not gated), ratio 1 / 2 / 4 at `O` = 32, 40, 48 MiB:
      64 KiB alternating with 4.01 × 64 KiB 6.4–9.3 / 6.2–6.5 / 7.1–7.9; the cycle [65, 64, 257]
      KiB 6.6–10.2 / 6.4–7.0 / 7.4–8.2; the hill-climbed stream (8 sizes [33, 64, 64, 45, 16,
      300, 75, 64] KiB, found by the ignored `hill_climb_adversarial_stream` against ratio 2 at 32
      MiB) 7.3–8.7 / 7.8–9.4 / 8.0–10.5.
    - **Cost model** (the risks' "recomputed in a note"): ratio 2 changes only small flushes. At
      memtable-sized flushes (16 MiB with the 256 MiB budget) every ratio costs 1.50–1.73
      (uniform), so the equal-work estimate of [Measurement](#measurement) (≈ 6.6–8.7 × WAL-only
      with debt) stands.
28. **Item 26a/4, "the real picker".** The level-0 rules are pure functions of the run sizes
    (newest first) and `O`: `level0_rule` (rules 1–3) and `level0_score` (rule 5), with
    `level0_shape` reading both from a tree and `level0_cap` (`max(2, l0_stop − 2)`).
    `Picker::pick_rules` calls exactly these, and the simulation calls them on synthetic sizes
    (asserting a score of at least 1 for every step it takes). Levels ≥ 1 and GC are not
    modelled, as the protocol says (`O` fixed, no tombstones).
29. **Item 26a/4, the level-0 rules' details.**
    - The group search checks only the first `l0_trigger` runs from each start: a window that
      breaks the factor stays broken when it grows, so the first qualifying start is the newest
      one, and the group then extends while the factor holds.
    - The cap's tie (equal pair sums) goes to the newest pair.
    - Rule 1 with `O = 0` takes any `n ≥ 1`. A level-0 run with garbage over an empty level-1
      hull is then **merged** into level 1 (today's L0 merge rule: a trivial move needs runs
      without shadowed entries or tombstones), not moved. A level-0 push-down without level-1
      overlap is therefore always preceded by rule 1: work item 9's trivial-move exception is kept
      in the GC loop but no longer reachable from level 0.
    - An intra-L0 output takes the place of the merged runs (the edit's existing level-0 rule:
      the first removed run's index), and flushes that land during the merge stay in front.
30. **Item 26a/4, the idle mark and the cost limit** (`LsmAuthority::tree_activity`).
    - The mark is per tree, in a leaf mutex (`flush_marks`): the WAL counter at the tree's last
      flush install that wrote a run into it, set in `install_flush` before its durable or
      in-memory install. A write into a memtable needs no mark of its own: while its entry is in
      a memtable the traffic flag is set, and the flush that takes it out sets a later mark.
    - The cost limit's mark (`idle_push_at`) is in the tree's compaction state, set when an idle
      push-down installs. Both marks are 0 at open, the counter's start, so the first idle
      push-down after open needs `max(C, 4 × (B0 + O))` of WAL since the open.
    - The picker gets `TreeActivity { traffic, idle_wal }`: `idle_wal` is the WAL since
      `idle_push_at` when the tree is idle. Any installed push-down from level 0 that is not a
      trivial move is an idle one, since the picker allows no other.
    - New counters: `LsmStats::idle_push_downs` and `idle_push_down_bytes`.
31. **Item 26a/4, the WAL-retention rule.** `MemWriter`/`MemRoot::first_wal` (replacing
    `first_at`) is `LsmEnv::wal_position()` at the memtable's first apply, so it includes that
    commit's record. `StorageView::active_wal_from` replaces `active_since`. The storage step
    compares it with `EngineInner::wal_appended`, the same counter. `LsmStats::age_freezes` is
    renamed `wal_retention_freezes`. `LsmStatus::active_since` (a timestamp, not a clock reading)
    stays.
32. **Item 26a/4, interfaces.**
    - `CompactionConfig` gains `l0_stop`, `l0_overlap_ratio` and `idle_wal_bytes`
      (`checkpoint_wal_bytes`).
    - `CompactionKind::IntraL0` is a fifth kind, so `LsmStats::compactions_by_kind` and
      `compaction_bytes_by_kind` have five entries, and so do the bench's `merge_by_kind` and
      `compactions_by_kind` lines. `CompactionKind::ALL` and `index` give the order.
    - `Picker::pick_with` takes a `TreeActivity` instead of the traffic flag. `Picker::pick` is
      idle without a cost limit (`TreeActivity::IDLE`: tests and tools without WAL).
      `Picker::intra_l0` builds an intra-L0 plan for a given range (the picker's, and tests').
33. **Item 26a/4, tests.**
    - In `rizzdb-lsm`'s `tests/l0_policy.rs`: `l0_cost_per_flushed_byte`, `tiered_group_selection`,
      `l0_cap_merges_cheapest_pair`.
    - In `tests/tree.rs`: `l0_score_zero_without_group`, `intra_l0_output_is_one_run`,
      `intra_l0_merge_keeps_versions` (a property: a random contiguous group of random level-0
      runs over older level-0 runs and level-1 runs holding the same keys, at a random horizon;
      the output equals the drop rule over the merged inputs, and reads at every `T ≥ H` equal the
      model), `tombstone_push_down_waits_for_the_byte_rule` and
      `level_zero_without_overlap_goes_down_under_traffic`. The model differential's
      compaction check now treats a level-0 output's older runs as the level-0 runs after its last
      input, and checks an intra-L0 output's place. `every_kind_occurs_in_random_histories` also
      requires `IntraL0` (every fourth history has many keys under a large level 1 at ratio 1).
      `deep_trees_read_equal_the_model_and_settle` runs 250–460 operations instead of 150–360:
      under the new rules level 0 holds more back, and the old length reached depth 3 in only
      12–24 of 32 cases (its gate is 16); the longer histories give 19–29 (24 runs).
    - In `rizzdb-txn`'s `tests/storage_policy.rs` (row and column-primary tables where the spec
      names both): `storage_bytes_ignore_the_clock`, `deleted_table_reclaims_when_idle`,
      `push_downs_are_not_per_flush`, `trickle_table_is_not_idle` (1.05 C and 2.1 C),
      `idle_mark_ignores_other_trees_flushes`, `delete_heavy_l0_terminates`; in
      `tests/lsm_storage.rs`, `wal_retention_freezes_quiet_memtable`.
    - **Fails before:** `storage_bytes_ignore_the_clock` (alone, on the parent commit `dd8f72f`):
      on LSM storage, 26 flushes and 6.05 MB of runs at 1 ms per commit, but 333 flushes and
      35.4 MB at 1 s per commit. The other new tests use the new interfaces, so they do not
      compile there.
    - `deleted_table_reclaims_when_idle` leaves no run at all (the spec allows one empty run
      per tree). The row tree's push-down there also waits for its cost limit,
      `4 × (B0 + O)` ≈ 119 KB of WAL since the open, above `C` = 64 KiB.
    - **Deleted or rewired:** `the_age_rule_freezes_and_flushes_an_old_memtable` is now
      `wal_retention_freezes_quiet_memtable`; `under_traffic_level_zero_tombstones_wait_for_the_score`
      is now `tombstone_push_down_waits_for_the_byte_rule`;
      `under_traffic_a_trivial_level_zero_push_down_still_runs` is now
      `level_zero_without_overlap_goes_down_under_traffic` (note 29);
      `a_level_zero_gc_rewrite_keeps_tombstones_over_older_level_zero_runs` and
      `a_level_zero_tombstone_over_an_older_level_zero_run_is_pushed_down_not_collected` gain a
      level-1 run under level 0's hull; `rizzdb-txn`'s
      `no_level_zero_push_down_while_the_tree_has_traffic` drives the WAL counter and expects
      the byte rule's merge, then an idle push-down; `a_gc_compaction_crashed_at_every_operation`
      first moves the table's rows into level 1, so its level-0 run is rewritten in place.
    - The crash loop's pinned seeds were searched again (`release-checked`): `PIN_LSM` **195**
      (no seed of 0–194 tears a group), `PIN_LSM_PREALLOCATED` **63** and `SEED_LSM` **981**
      (searched from 950); the reference pins are unchanged.

34. **Item 26a/4, a local equal-work check** (release, `SimVfs`, this machine; **not a gate** and
    not exit 4's protocol): `latency --storage lsm --commits 60000 --checkpoint-commits 600
    --gc-commits 100`, at `--commit-rate 100` and at the default rate. `with_debt_over_wal` is
    **13.67** at 100 commits/s and **14.00** at the default rate, a ratio of **0.98**. Both runs
    did 100 checkpoints and 600 `gc()` rounds. About 6.0 MB of WAL stays below a 16 MiB
    memtable, so neither window flushes or compacts, level 0 stays empty, and no write stalls.
    Every run byte is the debt: the forced flush (5.4 and 6.6 MB) and the level-0 drain's merge
    into level 1 (66 and 67 MB). The ratio is near 1 because no flush follows the clock any
    more; the level, ≈ 14 ×, is the drain's cost on a short run, which exit 4's 600 000-commit
    runs amortize.
35. **Item 26a/4, the 300-run crash campaign** (`release-checked`, seeds 1100–1149 × reference,
    LSM and column-primary storage × 0 % and 50 % `Async`, `--rows 300 --iterations 2`; fresh
    seeds after note 25's 1000–1099): 300 passed, 0 failed.
36. **Item 26a/4, size.** Item 26a/4 inserts 1 767 lines under `crates/` (207 deleted), against
    the estimate of 680 non-mechanical lines, ≈ 1 770 inserted at the middle ratio 2.6. About 1 300
    of them are tests, and about 450 are engine code. The cut checkpoint (note 26) is not
    recomputed.

37. **Item 26a/4, the review's fixes** (deep review of `8a3d703`; Review log).
    - **An intra-L0 group has at least two runs**, whatever `l0_trigger` (`max(l0_trigger, 2)`
      runs per group). With `l0_trigger` 1 a one-run window was always "similar", so a run below
      the byte rule was rewritten into an equal copy forever. Requiring two runs keeps the tests
      that use `l0_trigger` 1 meaningful (the byte rule still takes one run); rejecting
      `l0_trigger < 2` in the configuration was the other option. Every intra-L0 merge now lowers
      the level-0 run count, as the termination measure needs.
    - **The cap's score is `n / min(l0_trigger, n)`**, at least 1, so the pair merge fires at
      `l0_stop − 2` runs even when `l0_trigger` is larger (tests use 100). A group still scores
      `n / l0_trigger`, which is at least 1 since a group needs `l0_trigger` runs.
    - Regression tests: `l0_trigger_one_terminates` (`tree.rs`), `l0_trigger_one_compaction_ends`
      (`storage_policy.rs`; it fails without the fix) and
      `intra_l0_merges_need_two_runs_and_the_cap_ignores_the_trigger` (`l0_policy.rs`).
    - Crashes in intra-L0 installs: `an_intra_l0_merge_crashed_at_every_operation`
      (`lsm_campaign.rs`; three level-0 runs of updates and deletes over a large level 1, 20 crash
      points, each recovered). `CrashStats::intra_l0_merges` counts them in the crash loop:
      `SEED_LSM` runs 533 and the column-primary loop 344, and both tests now assert at least one.
    - The 300-run crash campaign after the fix (seeds 1150–1199, the same matrix as note 35):
      300 passed, 0 failed.

38. **Item 26b/1, the close's state** (`crates/rizzdb-txn/src/close.rs`). `EngineInner::close` is
    a `CloseState`: the `closed` flag and the storage gate (a `crate::sync::RwLock<()>`, so the
    loom models drive the real code) together, instead of a bare `closed: AtomicBool` beside a
    separate lock. `CloseState::enter` is the entry point's acquisition: it reads `closed`, at
    the outermost entry point of the thread takes the shared side ranked
    `locks::rank::GATE` (0, so the debug rank checker refuses it under any engine lock) and
    reads `closed` again; `CloseState::close` sets the flag and takes and drops the exclusive
    side (the barrier). The thread-local depth counter is `loom::thread_local!` under loom.
    - **Nested entry points read `closed` too** (the spec has them only skip the acquisition).
      A step in flight at the close finishes its own work, but the entry points it reaches after
      the flag is set do nothing: `maintain()`'s next storage step, a storage step's dead-task
      checkpoint, a build's `checkpoint_flushing`. They still run under the outer hold, before
      the barrier passes, so this only shortens the close. A help step's checkpoint
      (`try_checkpoint`) is not an entry point of its own: it is reached only from `help()`.
    - What a refused entry point returns: `Step::Done` (task steps, `maintain()`,
      `maintain_one`, `build_step`), `false` (`maintain_storage()`, `maintain_storage_for`,
      `wal_spare_step`), `Err(Closed)` (`help()`, `checkpoint()`, `checkpoint_flushing()`, the
      `lsm_*` freezes, flushes and compactions). A build that meets `Closed` ends its step with
      `Done` and records no failure; it resumes at the next open.
39. **Item 26b/1, the entry points that take the gate:** `maintain`, `maintain_one` (the
    maintenance task's step), `maintain_blocking` (the maintenance `wait_for_index` runs without
    an executor), `storage_step`, `checkpoint_step`, `wal_spare_step`, `build_step` (the build
    task's step, and `wait_index_ready`'s without an executor), `help`, `maintain_storage`,
    `maintain_storage_for`, `checkpoint`, `checkpoint_flushing`, `lsm_freeze`, `lsm_flush`,
    `lsm_compact`, `lsm_compact_all`, `lsm_drain_level0`. Every task reaches the gate through
    its step function, so no task closure changed. No existing test took an entry point under
    an engine lock (the rank checker would have panicked): the 617 `rizzdb-txn` tests passed
    unchanged with the gate in place.
40. **Item 26b/1, the committer's three checks** (`Txn::commit_traced`, `admit_storage`).
    - Point 1 is the first statement of `commit_traced`, before the read-only and empty-write-set
      branches, so **every** commit of a transaction alive at the close returns `Closed` (also a
      read-only one and an empty one, which append nothing anyway): "every commit" in exit 6.
    - Point 2 is in the stall loop after the poisoned check, before the deadline, the help step
      and the wait; a help step that meets the close (`Err(Closed)` from its gate) ends the stall
      with `Closed` like `Poisoned`.
    - Point 3 is after the poisoned check in the section, before `validate_and_assign`.
    - DDL commits are not checked: DDL is on `Engine` only, and the one DDL a task step makes
      (`drop_index` after a failed build) runs inside the gated `build_step`, before the barrier.
41. **Item 26b/1, the waits.** `EngineInner::close` (called by `Engine::drop`) wakes them after
    the barrier: `lsm_env.progress.bump()` ends the stall loop's and `wait_index_ready`'s
    sleeps, and `RepControl::notify` of every bitmap index ends a forced query's wait for a
    re-attach. `RepShared::covered_or_wait` gains a `closed` predicate checked under its mutex
    with the deadline (the four handover tests pass `&|| false`); `Txn::index_capture` maps a
    failed forced wait at the close to `Closed`. `wait_index_ready` returns `Closed` after its
    poisoned check. **`wait_for_index`** (not named by the spec) is also a wait only a task ends
    with an executor; it returns `false` once the engine is closed, as for a poisoned one.
42. **Item 26b/1, what the cut and the lock moved.**
    - **No `sealed` flag:** its only reader was `Session::sync`, cut with `Session::read_at`
      (note 26). `seal_on_close` is unchanged (its errors are still ignored). `Session` offers
      `begin`, `begin_read_only` and `is_closed`; `session_sync_after_close` is cut with
      `Session::sync`.
    - **The directory lock** is `EngineInner::dir_lock: Option<Box<dyn VfsLock>>`, declared last.
      `from_parts` leaves it `None`, and `Engine::start` sets it before `Arc::new_cyclic`, so it
      is `Some` for every engine that exists; a failed `open` drops the guard on return as before.
      Note 6's `Engine::_dir_lock` is gone.
    - **`Txn::engine` is the last field** (the spec's sketch has it first), so an owned
      transaction that holds the last `Arc` drops its pin and catalog snapshot before the
      engine's state and its lock. `OwnedTxn` and `Session` are re-exported from the crate root;
      the compile-time assertions (`Session: Clone + Send + Sync + 'static`, `OwnedTxn: Send +
      'static`) are a `const` block in `accessors.rs`. Inside `txn.rs` the three
      `let engine = self.engine` became `&*self.engine`; no call site outside `rizzdb-txn`'s
      `txn.rs` and `accessors.rs` changed (exit 6), except the four `covered_or_wait` test calls
      of note 41.
43. **Item 26b/1, tests.**
    - In-crate (`crates/rizzdb-txn/src/close_tests.rs`, so the tests read the engine's state
      after the close through the session): `commits_after_close_are_refused`,
      `lock_held_until_last_session`, `stalled_commit_after_close_is_refused` (no executor, help
      flushes failing on run syncs, a `SimClock` backoff; after the close the faults are cleared
      and the clock passes the backoff, and still no help step, flush or commit follows),
      `waits_end_at_close` (`wait_index_ready` of a build a held executor never runs, a forced
      `index_lookup` of a bitmap index disconnected by an injected panic, and `wait_for_index`;
      deadlines of an hour on a `SimClock`), `help_in_flight_finishes_before_seal`,
      `flush_during_close_syncs_first` and `nested_entry_points_take_the_gate_once` (a test-only
      count of outermost acquisitions: one per help step with a help checkpoint, one for
      `maintain()`, `maintain_storage()`, and `checkpoint()` whose hook's commits help).
    - **`flush_during_close_syncs_first`'s construction:** a flush makes its `freeze_ts` durable
      at its job's start (`lsm.rs`, `make_durable`), so the window of round 3 M2 is a step that
      took the gate before the close and starts a flush after it. The test thread is that step:
      it holds the gate, drops the engine on another thread (the barrier waits), and then flushes
      a memtable an apply freeze took at a not yet durable `Async` commit; `durable_ts` reaches
      the frozen commits before the install, and the crash after the close recovers them.
    - Integration (`crates/rizzdb-txn/tests/sessions.rs`): `owned_txns_cross_threads` (four
      writers' transactions begun on the test thread and committed in `std::thread::spawn`
      threads, one handed between two threads, a read-only one reading its snapshot on another
      thread; the file carries `#[allow(clippy::disallowed_methods)]` with the reason) and
      `close_stress` (1 000 seeds through `seed::for_each_seed`, ≈ 8 s in a debug build): 8
      writers with a `ThreadExecutor`; writer 0's table has a flush hook that holds its storage
      task's first flush, inside the gated step, until the close, so writer 0 stalls at
      `max_frozen` and the close waits for an in-flight step; the close follows writer 0's stall
      after 0–2 ms. Checked: no file created, removed or appended to after `Engine::drop`
      returned (nor at the last reference's drop), and after a crash exactly the acknowledged
      keys of each writer are there (a commit refused with `Closed` left nothing).
    - Loom (`crates/rizzdb-txn/src/close_loom.rs`): `close_races_commit` (entry check, a help step
      under the gate, the section check and the append, against the close and the seal) and
      `close_races_task_entry` (a two-step task against the close's flag, stop and join).
    - **"Fails before":** the tests do not compile on the parent commit (no `Session`). Instead
      each was checked against a mutation of this item's code, and each fails: without the stall
      loop's check and the help step's gate, `stalled_commit_after_close_is_refused`; without
      the barrier, `help_in_flight_finishes_before_seal` and `flush_during_close_syncs_first`;
      with `EngineInner::sync` short-circuiting after the close,
      `flush_during_close_syncs_first`; without the commit's and `begin*`'s checks,
      `close_stress`; without `enter`'s second read of `closed`, both loom models.
44. **Item 26b/1, size and checks.** The item inserts 1 382 lines under `crates/` (66 deleted),
    against the estimate of 450 non-mechanical lines (≈ 1 170 inserted at the middle ratio 2.6):
    about 1 070 are tests and loom models, about 310 engine code and doc comments. The
    definition of done passed in full (1 307 tests, also with `RIZZDB_LSM_TINY=1` and
    `RIZZDB_STORAGE=column`; loom with both close models). The 300-run crash campaign
    (`release-checked`, seeds 1200–1249 × reference, LSM and column-primary storage × 0 % and
    50 % `Async`, `--rows 300 --iterations 2`; fresh seeds after note 37's 1150–1199): 300
    passed, 0 failed.
45. **Item 26b/2, the interface** (`crates/rizzdb-log/src/vfs.rs`). `Vfs::export` and
    `Vfs::local_dir` have the spec's signatures and no default; `ExportMode`, `Exported` and
    `copy_export` are re-exported from `rizzdb_log`'s root.
    - `copy_export(src, name, len, dest, to)` opens the source with `open_read`, checks that it
      has `len` bytes **before** it creates `to` (a short source creates nothing), copies in
      1 MiB chunks through `read_into` and `append`, then `sync`s the copy. It returns
      `Copied { bytes: len }`. A failure after the create leaves a partial `to`; the caller
      removes it (item 26b/3's error cleanup).
    - **The directory entry is the caller's** `dest.sync_dir()`, as the spec's contract states;
      `export` does not sync `dest`'s directory. The coordinator's "data sync, then dir sync" is
      read as that order (the export's `sync`, then the caller's one `sync_dir` after all its
      exports), so a backup pays one directory sync, not one per file.
46. **Item 26b/2, the implementations.**
    - **`StdVfs`** copies in every mode (`copy_export`); `mode` and `dest.local_dir()` are not
      consulted, so `Exported::Linked` is never returned (cut-list item 1, note 26). Its
      `local_dir` is its directory.
    - **`SimVfs`** clones the source's durable content under its mutex (pages shared, rule 9: no
      whole-file copy under the mutex), checks it has `len` bytes, and copies it out through
      `dest`'s `create`, `append` (64 KiB pages) and `sync`. The export is one operation of the
      source (`export`, counted and halted); `dest`'s calls are `dest`'s operations, so the
      copy is durable at once and its entry pending until `dest.sync_dir()`, whatever wrapper
      `dest` is. Its `local_dir` is `None`.
47. **Item 26b/2, wrappers.** All ten forward both methods to the wrapped `Vfs`: `CheckedVfs`;
    in `rizzdb-log` the test wrappers of `wal.rs` (`ScriptedRandom`), `checkpoint/edit_log_tests.rs`,
    `checkpoint/v2_tests.rs` and `tests/vfs_contract.rs` (`Plain`); in `rizzdb-txn`'s tests
    `lsm_storage.rs` (`FailRuns`), `lsm.rs` (`FailRemove`), `carry_forward.rs`, `checkpoint.rs`
    (`HookVfs`) and `persisted_recovery.rs` (`FailIndexReads`). `CheckedVfs` passes the export
    through its operation check as `export`, so an export inside the commit section is an
    engine bug like any other file operation there.
48. **Item 26b/2, tests.**
    - `export_contract` in `crates/rizzdb-log/tests/vfs_contract.rs`, run on `SimVfs` → `SimVfs`
      and on `StdVfs` → another `StdVfs` directory: a 2.5 MB file (three copy chunks) in both
      modes, a prefix, an empty export, a missing source, a source shorter than `len` (nothing
      created), an existing destination name, the destination's listing, the source unchanged.
    - `sim_export_requires_durable_bytes`: unsynced bytes are refused; the copy's bytes are
      durable, its entry is lost by some of 32 crashes before `dest.sync_dir()` and kept by all
      after it; one source operation; a halted export touches nothing in `dest`.
    - `std_vfs_export_copies`: `LinkOrCopy` copies (the source keeps one link, the destination is
      another inode); `local_dir`.
    - `checked_vfs::tests::lock_and_exists_are_forwarded` also checks `export` and `local_dir`.
    - **Not added:** the link test and the second-file-system fallback (cut-list items 1 and 2).
      **The injected-`EXDEV` test is dropped too:** with copy-only `StdVfs` there is no link
      attempt, so no `EXDEV`, `EPERM` or `ENOTSUP` fallback path exists to inject into; a seam
      for it would test code that is not there. `std_vfs_export_copies` checks instead that
      `LinkOrCopy` never links. The test returns with links.
49. **Item 26b/2, size and checks.** The item inserts 469 lines under `crates/` (3 deleted),
    against the estimate of 300 non-mechanical plus 80 mechanical lines; with links cut, about
    120 are the interface, `copy_export` and both implementations, about 130 the wrappers'
    forwarding, and about 220 tests. The definition of done passed in full (1 309 tests, also
    with `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`; loom). No engine path changed, so no
    crash campaign ran.
50. **The review fixes of 26b/1–2** (Review log).
    - **The gate is per engine** (L1): the thread-local is a short list of
      `(CloseState address, depth)` pairs, so "nested" means nested in the same engine. A step of
      engine A that reaches an entry point of engine B (a test hook, or later a tool driving two
      engines on one thread) takes B's gate, so B's close waits for it. The rank checker allows
      rank 0 under rank 0 for that (two engines' gates; one engine's gate is never re-acquired,
      by the list), and still refuses it under any engine lock. `CloseState::close`'s assertion
      checks the closing engine only. Two engines' steps nested on one thread both block their
      closes; neither close holds the other engine's gate, so no cycle forms.
    - **`CheckedVfs::export`** (N3) flags any export inside the commit section, even of a WAL
      segment, and leaves the rollover state alone; `dest`'s operations happen only inside that
      export, so they are covered by the one check (a `dest` that is itself a `CheckedVfs`
      checks its own).
    - Checks: the definition of done passed (1 311 tests; loom; `RIZZDB_STORAGE=column`). Under
      `RIZZDB_LSM_TINY=1` one timing test failed once,
      `eshop_paced_analytics_skips_above_its_capacity` (analytics latency p50 4.1 ms against a
      service p50 of 2.4 ms). It passed three times alone. Under synthetic load (every core
      busy) it failed both here and on `775033f`, so it is a timing assertion of the bench under
      load, not this change (row 37's process note).
51. **Item 26b/3, the interface** (`crates/rizzdb-txn/src/backup.rs`). `backup`, `BackupOptions`
    and `BackupReport` are as specified; `backup` is a method of `EngineInner` (like every other
    engine operation), so `Engine::backup` reaches it through `Deref`. `copied_bytes` includes
    the manifest's bytes; `linked_bytes` is 0 (copy only, note 26). `held_retired_bytes` is the
    bytes of the held manifest's files that the current manifest no longer names when the
    exports end (read under the manifest mutex, O(files)). A test-only hook
    (`set_backup_hook`, `BackupPoint::{Held, Sealed, Export(name)}`) runs with no engine lock
    held; the tests commit, flush, compact, checkpoint and run DDL in it.
52. **Item 26b/3, the steps as implemented.**
    - **Step 1:** `dest.lock()` first (so the source's own directory, already locked, gets
      `DatabaseLocked`), then `Poisoned` on a poisoned engine, then `DatabaseExists` if `dest`
      lists any name but `LOCK`. That is stricter than "no valid manifest, `holds_data` false":
      any stray file refuses, an interrupted backup included. The backup is an entry point of
      the storage gate (note 39).
    - **Step 2:** `Checkpointer::hold()` under the manifest mutex (item 26a/3's holds, already
      honoured by cleanup: retired files and covered segments).
    - **Step 3:** `wal_spare_step()` (best effort), then the seal in a **maintenance section**
      (drained, maintenance priority, like the other installs) through a new
      `Durable::seal_wal_through`, which returns the WAL's `appended_through` as `T` (in the
      drained section, `assigned_ts`; debug-asserted). A failed seal poisons the engine (the
      WAL has failed; `seal_on_close` ignores it only because nothing follows a close).
    - **Step 4:** one `list_segments` of the source (counted in `vfs_lists`). The first segment
      is the last one starting at or below `M.min_replay_from + 1`; the chosen ones run from it
      while they start at or below `T`. If `min_replay_from ≥ T` (a checkpoint at `T` with no
      replay), the segment holding `T + 1` starts above `T`, so none is chosen, and the
      manifest alone is the backup.
    - **Step 5:** each file at its `FileRef::len`, each segment at its current length
      (`open_read`), through the engine's `CheckedVfs` (an export inside the section would be
      flagged, note 50), outside every engine lock; then `dest.sync_dir()`.
    - **Steps 6–7:** `MANIFEST-<M.n>` (`ManifestV2::encode` under `dest.random_u64()`), created,
      synced, then `dest.sync_dir()`. On an error every name the backup created (or began to)
      is removed, newest first, and `dest` synced, ignoring their errors; a halted or crashed
      `dest` keeps them, which is the interrupted backup of exit 8.
53. **Item 26b/3, tests** (`crates/rizzdb-txn/tests/backup.rs`).
    - `backup_equals_snapshot`: 50 seeds (`seed::for_each_seed`), one LSM row table and one
      column-primary table (`column_primary_tables`) with a bitmap and an ordered index, a
      `ThreadExecutor`, four writers on owned transactions (inserts, updates, deletes). The hook
      forces flushes and a checkpoint between the hold and the seal, and a flush, a compaction
      or a checkpoint before every export. A read-only pin is taken before the backup; the test
      asserts `horizon ≤ T`, compares the restore (recovered to exactly `T`) with `read_at(T)`
      table by table (rows with their ids, definitions), the bitmap index per value and the
      ordered index's entries with what the rows give, after the restore's own maintenance
      (a fresh build: no executor in the restore).
    - `backup_hold_defers_deletion`, `backup_seal_without_frames` (two backups in a row: the
      second has the same `T` and adds no segment), `backup_prepares_a_spare` (`StdVfs`,
      `WalPreallocation::On`, no executor: `wal_spares_used` rises by one, `section_io` stays 0),
      `interrupted_backup_is_named` (a `dest` halted before the manifest's four operations, then
      crashed; and a failing manifest sync whose backup removes its files, after which the
      directory takes a new backup), `backup_refuses_nonempty_dest` (a stray file, a database
      open there, a closed one, the source's directory), `backup_during_index_build`,
      `backup_after_ddl`.
    - **`backup_after_ddl` drops an index, not a table:** the engine has no `DROP TABLE`. Between
      the hold and the seal it creates and writes a table, drops the bitmap index and adds a
      column.
    - `backup_crash_points` is item 26b/5's, with the crash loop's backup stream.
    - **Mutations**, each failing a test: no hold (`backup_hold_defers_deletion`,
      `backup_equals_snapshot`); the seal before the hold (`backup_equals_snapshot`: a flush
      between them puts rows above `T` into the held manifest); the first segment skipped (five
      tests).
54. **Item 26b/3, size.** The item inserts 838 lines under `crates/` (none deleted), against
    the estimate of 680 non-mechanical lines (≈ 1 770 inserted at the middle ratio 2.6): about
    300 in `backup.rs` (half of them doc comments), 20 in `rizzdb-log` and the engine's state,
    and about 520 tests. Copy-only (note 26) removed the link paths.
55. **Item 26b/3, checks.** Definition of done: fmt, clippy, check-disallowed, doctests, loom and
    the docs passed. The three nextest runs (plain, `RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`)
    each passed 1 318 of 1 319 tests. Each failure was the same timing test as in note 50,
    `eshop_paced_analytics_skips_above_its_capacity`: the runs shared the 4-core machine with
    another session's workspace test run (load ≈ 11; each run took about 1.7 × as long). It
    passed four times alone afterwards (three under `RIZZDB_LSM_TINY=1`), and it fails under
    load on `775033f` too (note 50). The 300-run crash campaign (`release-checked`, seeds
    1250–1299 × reference, LSM and column-primary storage × 0 % and 50 % `Async`,
    `--rows 300 --iterations 2`) passed 300 of 300; the crash loop has no backup stream yet
    (item 26b/5).
56. **Item 26b/4, the command** (`crates/rizzdb-bench/src/backup.rs`; `rizzdb-experiment backup
    --dir D --dest E [--rows N] [--commit-rate R] [--backups K] [--copy]`, defaults 1 M rows,
    100 commits/s, 20 backups). The database is the latency run's `items` table on LSM storage
    with the category index, on `StdVfs` in `D`, loaded, settled and checkpointed; lock
    statistics are on. Two writers paced at `R / 2` each run the latency run's mix (a fifth
    inserts, a tenth deletes, the rest updates). After one unmeasured second, the **backups
    window** runs the `K` backups in a row, each into its own `E/backup-<i>`. Then, between the
    windows, the source's rows at the last backup's `T` are read under a read-only pin taken
    before that backup (`horizon ≤ T` asserted), and the **window without backups** runs as long
    as the backups window took. A commit belongs to the window it started in. After the
    writers stop, the last backup is opened (the restore time): it must recover to exactly `T`,
    and its rows, with their ids, must equal the source's at `T`. The other backups are removed
    at the end.
    - **`--copy`** is kept as the spec names it and maps to `ExportMode::Copy`. Without it the
      mode is `LinkOrCopy`, which also copies since cut-list item 1 (note 26), so both measure
      the same; the suite passes `--copy`, which says what is measured.
    - **Reported** per backup: its duration, the seal's hold of the commit section (note 57),
      `T`, files, segments, copied, linked and held retired bytes; the series' p50 and maximum;
      per window its length, commits, failed commits, `commit()` p50, p99 and maximum, and the
      calls of 100 ms or more; the restore's open time and rows. The **gate line** states exit
      8's commit bound (no `commit()` of 100 ms or more during the backups); the linked-bytes
      gate is recorded as cut.
    - **Suite `ops`** gains `backup-nvme` (`--dir /mnt/nvme/backup --dest /mnt/nvme/backup-dest
      --rows 1000000 --commit-rate 100 --backups 20 --copy`), and `run_cmd` removes
      `/mnt/nvme/backup*` after it. `backup-pd` is not added (cut-list item 2, note 26). The dry
      run (`RIZZDB_SUITE_DRY=1 bash scripts/bench/gce-startup.sh ops`) lists it last.
    - Test `backup_bench_restores_at_small_scale` (`tests/experiments.rs`; 2 000 rows, three
      backups at 200 commits/s, the restore check inside the run, only the last backup kept).
57. **Item 26b/4, the seal's hold** (`crates/rizzdb-txn/src/anatomy.rs`, measurement only).
    The commit-section anatomy gains a sixth kind, `SectionKind::Seal`, set by the backup's
    seal (`seal_for_backup`), which was labelled `Maintenance` like the installs it shares
    `maintenance_section` with. The command takes the anatomy window before each backup and
    reads the `Seal` kind's longest hold after it. `AnatomyWindow::kind_max` and the latency
    run's `kind_max_us` have six entries (the new one last, so the others keep their indexes).
    The close's seal (`seal_on_close`) keeps its kind (`Other`).
58. **Item 26b/4, the local run** (release, `StdVfs` on this machine's disk, which shares the
    4-core VM's I/O; not a gate, exit 8's figures are GCP's): `backup --rows 1000000
    --commit-rate 100 --backups 20 --copy` took 25 s (load 9.5 s). Each backup took 186–404 ms
    (p50 234 ms) and copied 111–190 MB of 26 files and 1–20 segments; the seal held the section
    0.38–1.89 ms (p50 0.72 ms); held retired bytes 0 (no compaction ran in the 5-s window).
    Commits in the backups window: p50 3.05 ms, p99 25.5 ms, max 45.1 ms, none of 100 ms or
    more; in the window without: p50 1.64 ms, p99 5.62 ms, max 11.2 ms (502 commits each).
    The restore opened in 386 ms with 1 000 051 rows equal to the source at `T`.
59. **Item 26b/4, an observation for the coordinator: the WAL tail grows by a segment per
    backup.** Each backup seals the current segment and starts a new one (exit 8: "each
    backup adds one segment"), and with no checkpoint advancing `min_replay_from` in the window
    the `n`-th backup exports `n` segments. On `StdVfs` the bench's segments are preallocated
    to their full size (4 MiB), and step 5 exports each sealed segment at its length, zero-fill
    included, so the copied bytes rise by 4 194 304 B per backup (111 → 190 MB above). Recovery
    reads the zero tail as the end of the log, so this is correct; exporting a sealed segment
    only up to its last frame would save it but needs the frame end from the WAL, which the
    spec does not provide. Reported in `backup-nvme`, not changed here.
    **Size:** the item inserts 433 lines under `crates/` (7 deleted), against the estimate of
    180 non-mechanical lines (≈ 470 inserted at the middle ratio 2.6): 350 in the command's
    module (about a third doc comments and the report's lines), 40 in the test, 40 in `main`,
    the anatomy and the seal.
60. **Item 26b/5, the backup stream** (`crates/rizzdb-bench/src/crash.rs`,
    `crash_loop_durability`'s `backups`). On its own random stream (so the driver's other choices
    stay as they were), each round of the driver starts a backup with probability 0.01, if the
    engine is not poisoned and the source has not halted. The destination is a new `SimVfs`;
    half of the backups also halt it after 0–199 of its operations. The driver's own halt may
    land in the backup (its seal, listing and exports are source operations).
    - **`T`:** the driver is single-threaded, so nothing is in flight: a backup that succeeds
      must report `T` = the last acknowledged commit (asserted). A failure is allowed only if a
      side halted.
    - **The model at `T`:** the contents folded at `durable_ts` (the seal synced the WAL) plus
      every unsynced acknowledged commit, the side table's state and the `lines` writes.
    - **The restore** (`check_backup_restore`): the destination is crashed (pending directory
      entries applied at random) and opened. A refusal with `ManifestMissing` or `NotADatabase`
      is accepted only for a backup that failed (`backups_refused`). Otherwise it must recover
      to exactly `T` with no content fallback, and with the model's `items` rows, both `items`
      indexes, side table, `lines` table and ready ordered indexes equal to fresh builds, the
      setup's two among them (`backups_restored`). The checks are the ones every recovery of the
      loop runs.
    - A halt of the source in the backup ends the round like any other halt; the source then
      recovers through the loop's usual checks. `backup_halts` counts the halts on each side.
61. **Item 26b/5, the stream is opt-in in the library and on in the campaigns** (decided by
    agent judgment; the coordinator may reverse it). The stream's seals and exports change the
    driver's operation counts and its WAL segments, so with the stream on every pinned seed of
    `tests/crash_loop.rs` lost a path (`crash_loop_recovers_every_time` its `A + 1` recovery,
    the three async loops their lost `Async` suffix or torn group). Re-pinning six seeds
    would also take the stream's seals out of the async paths they pin. So
    `crash_loop_durability` takes `backups: bool`: the existing tests and `crash_loop_with`
    pass `false` and keep their seeds, `rizzdb-experiment crash` runs the stream unless
    `--no-backups` (so every campaign has it), and the new test
    `crash_loop_with_backup_stream` (LSM, half `Async`, 1 000 rows, 4 iterations; 44 s in debug)
    runs it on seed 10. That was the first of a `release-checked` search from 1 whose driver
    halt lands in a backup: 10 restores, 2 refusals, one halt on each side. Of seeds 1–12 at
    1 000 rows, only seed 10 had a source halt in a backup; of 1–30 at 300 rows, none had one.
    The source side is covered deterministically by `backup_crash_points` (note 62).
62. **Item 26b/5, `backup_crash_points`** (`crash.rs`; test `backup_crash_points` in
    `tests/crash_loop.rs`, on all three storages, seed 26 or `RIZZDB_SEED`). It works like
    `build_crash_points`. The fixture is 400 loaded `items` rows and a small table `bk`,
    checkpointed with flushes. Each run opens a crash of the fixture, commits four `bk` rows (a
    WAL tail after the replay point) and records the rows of both tables and `T`. Then it runs
    one backup whose hook commits a `bk` row before every export, above `T`. The first sweep
    halts the **source** after `k` operations, the second the **destination**; `k` runs from 0
    until a backup is not halted.
    - Each crashed destination is refused (only if the backup failed) or recovers to exactly
      `T`, with both tables' rows at `T`, ids included.
    - Each crashed source recovers every acknowledged hook commit and at most the one in flight
      (`CommitOutcomeUnknown`), with `items` unchanged.
    - Observed (debug, seed 26): source and destination sweeps of 20 and 18 operations on the
      reference storage, 38 and 36 on LSM and column-primary storage, a crash point before each
      operation and one after the last. Reference: 5 complete, 37 refused, 94 hook commits;
      LSM and column: 4 complete, 74 refused, 418 hook commits; 3 recoveries per storage kept
      the hook's commit in flight. The test asserts the sweep lengths (`backup_ops + 1` crash
      points per side), refusals, more than two complete restores, and hook commits.
    - **Mutation:** without the destination's `sync_dir` after the manifest (step 6), the test
      fails: a backup reported as succeeded opens as `ManifestMissing` after the crash.
63. **Item 26b/5, the 300-run crash campaign, size and checks.** `release-checked`, seeds
    1800–1849 × reference, LSM and column-primary storage × 0 % and 50 % `Async`, `--rows 300
    --iterations 2`, backup stream on: **300 of 300 passed** in 437 s. The runs started 1 756
    backups: 1 278 crashed destinations recovered to the model at `T`, 478 were refused as
    interrupted backups, and halts landed in 51 backups on the source side and 438 on the
    destination side.
    **Size:** the item inserts 375 lines under `crates/` (4 deleted), against the estimate of
    300 non-mechanical lines (≈ 780 inserted at 2.6): 310 in `crash.rs` (the stream, the
    restore check, `backup_crash_points`), 60 in the tests.
64. **Item 26b/5, checks, and a race in a 26b/1 test.** Definition of done before the commit:
    fmt, clippy, check-disallowed, nextest (1 326 tests), doctests, loom, the docs and
    `RIZZDB_LSM_TINY=1` passed. The `RIZZDB_STORAGE=column` run failed one test,
    `owned_txns_cross_threads` (`tests/sessions.rs`): a writer saw 60 rows in "the snapshot of
    its begin", not 10. **The test raced, not the engine:** each writer's transaction was begun
    inside the `map` that also spawned the previous writer's thread, so writer `w` could begin
    after writers below it had committed (60 = 10 + 2 × 25). It failed 1 in 300 runs alone on
    both storages, and 1 in 600 with `rizzdb-txn` at `89af2ce`, so it predates this item. The
    fix begins all four transactions before the first thread starts (0 failures in 1 500
    runs); then the column run was repeated and passed.
70. **Item 26a/4 follow-up, the explicit idle mark** (coordinator's analysis after the review;
    `checkpoint_capture.rs`, `LsmAuthority::mark_explicit_idle`, `tree_activity`). Rule 4 and
    the known limit promise that a fully idle database reclaims at an explicit
    `checkpoint_flushing`, but that call only froze and flushed: its flushes set the trees'
    volume marks (`mark_flushed`), so `tree_activity` never allowed the idle push-down, and a
    quiet tree kept its tombstone-heavy level-0 runs (on GCP, `lsm-reads --unsettled` read two
    such runs per tree after the settle: reads 1.2–1.7 × slower, an absent key 3.7 ×).
    - After its checkpoint, `checkpoint_flushing` marks every tree of every LSM table whose part
      of the memtables is empty (no traffic at the mark) **explicitly idle**. The mark lives
      beside the volume marks (`IdleMarks::explicit`, the same leaf mutex). While it is set and
      the tree has no traffic, `tree_activity` returns `TreeActivity::IDLE`: idle without the
      volume interval and without the cost limit.
    - **Once:** the mark is cleared by the tree's next run-writing flush install
      (`mark_flushed`), by its next write (the traffic flag, seen by the tree's next pick) and by
      the install of its next idle push-down from level 0, which consumes it. A pick that finds
      nothing to push, or a failed or stale install, leaves it. So one explicit call allows at
      most one cost-limit-free push-down from level 0 per quiet tree (every level-0 run plus the
      overlapping level 1); deeper push-downs and GC rewrites follow their usual rules.
    - **The plain checkpoint does not mark.** The checkpoint task, `try_checkpoint` and
      `checkpoint()` are unchanged, so every gated write-amplification path (exit 3's
      `push_downs_are_not_per_flush` and `trickle_table_is_not_idle`, exit 4's runs, which never
      call `checkpoint_flushing` in their window) is unaffected.
    - **The index build's call counts** (`build.rs`, `Advance::NeedsCheckpoint`; decided by agent
      judgment, the coordinator's default). That checkpoint runs only when a backfill install
      waits for the table's manifest entry or for `replay_from` to pass `T0`, at most a few times
      per build, and costs at most one push-down per quiet tree per call; a separate,
      non-marking entry point was not worth a second public flavour.
    - A flush that races the mark (a commit after the freeze, flushed by the storage task before
      the mark) can leave a just-written tree marked; it costs at most that one push-down.
    - Tests (`storage_policy.rs`): `flushing_checkpoint_reclaims_a_quiet_tree` (row and
      column-primary: a 300-row table with 240 rows deleted, `checkpoint_flushing` and storage
      steps; level 0 empty, two idle push-downs, no tombstone left in the row runs; a later
      delete's flush waits in level 0 again), `plain_checkpoint_does_not_mark_idle`,
      `explicit_idle_mark_expires_at_the_next_write_or_flush` (an update after the checkpoint
      writes only the row tree: the key tree is pushed down, the row tree waits, and stays
      waiting after the update's flush). The first and third **fail before** (the mark disabled:
      level 0 stays `(1, 1)`). `storage_bytes_ignore_the_clock` still holds.
71. **Item 26a/4 follow-up, `lsm-reads --unsettled-updates N`** (reported, not gated;
    `experiments::Unsettled`). After the settled load, `N` rounds of `rows / 10` updates of
    random present keys (1 000 per commit, the same stream as `--unsettled` continued), each
    round's memtable frozen and flushed, then the kinds read with no settle: several flushes'
    worth of updates in level 0, as the storage task's tiered intra-L0 merges and the byte rule
    left them (run names end in ` unsettled-updates N`). The `ops` suite runs it with `N` = 6
    (`lsm-reads-unsettled-updates`), so level 0 reaches a tiered group. Test
    `lsm_reads_unsettled_updates_completes`.
72. **Item 26a/4 follow-up, local figures** (release, `SimVfs`, this machine, 1 M rows,
    20 000 ops; not a gate). `lsm-reads --unsettled` before (the parent `137e626`'s engine) and
    after note 70, LSM cold: level 0 holds `(3, 2)` row and key runs at the reads before and
    `(1, 0)` after (the one row run is the updates' memtable); per `point by key` 5.24 → 2.98
    Bloom probes and 3.22 → 0.97 negatives, 2.03 → 2.01 blocks, 1.02 → 0.94 reads; per
    `point by absent key` 1.00 → 0.09 blocks, p50 1.52 → 0.34 µs (warm 1.44 → 0.28 µs); per
    `key range of 100` 8.39 → 5.51 blocks, 270 → 170 Bloom probes. The local p50s of the
    present-key kinds move within this machine's noise (cold `point by key` 11.5 → 12.3 µs,
    warm 9.3 → 6.3 µs); the counters are the comparison, and exit 4's runs are on GCP.
    `--unsettled-updates 6` (after) leaves `(2, 0)` level-0 runs over a deeper level 1–2: per
    `point by key` 4.09 Bloom probes and 2.08 negatives, `key range of 100` 7.66 blocks; cold
    `point by key` p50 13.1 µs (warm 14.6 µs).

73. **Item 26b/6, the post runs and what they found.** `p26-post-1..3` at `5aa44c4`, suite `ops`,
    every status `ok`, every kernel `6.1.0-56-cloud-amd64` (no control run). The diagnostic
    `p26a-check-1` at `137e626` (26a/4's policy, no 26b) was added to tell 26a's effects from 26b's.
    Exits 4 (criterion 6, the facet count, `--unsettled`), 8 and 11 are met or reported; two read
    figures missed: `wa-eq-100`'s point read (1.261 ×) and `lsm-reads`' LSM point by key warm
    (1.682 ×, two of three runs). The results doc lists every figure.
74. **Item 26b/6, the `lsm-reads` miss was the bench** (coordinator's analysis). In the two slow
    runs the first kinds read one more run than in the fast one, and the run was gone by the end of
    the command: `settle_quiet` returned while a storage task held a multi-step push-down
    (`maintain_storage` returns `false` while a task holds the compaction). `1422cae` makes
    `settle_storage` loop `settle_quiet` and then step `lsm_compact` on every LSM table until
    nothing is installed (capped at 600 s); bench only, no engine change. `960f5cb` adds the
    suite `ops-reads` (only `lsm-reads`). The rerun `p26-reads-1..3` at `960f5cb`: LSM point by
    key warm 1.086 ×, the column-primary table back to `[0, 2]`, every kind 0.975–1.099 × but
    column-primary point by key warm, 1.114 ×. Its baseline reads 5.01 or 6.92 blocks per op
    across `p25b-post-1..3`, so it is recorded as a narrow miss (row 43). Two engine notes go to
    P3: `maintain_storage` cannot tell "idle" from "busy" (a `CompactStep::Busy` would), and close
    abandons a multi-step compaction.
75. **Item 26b/6, the point-read miss and the commit p50** (coordinator's analysis). A local test
    of a 10 MB against a 0.5 MB memtable explains about 3 % of the point read's rise. A second pre
    run `p26-pre-2` at `07df571` (suite `ops-pre`) repeats `p26-pre-1`'s engine state (`r` 40.677,
    102 flushes) and reads 13.29 µs against 12.39: every post run (15.35–16.17 µs) is above both,
    so the rise (1.176–1.261 ×) is real and comes with 26a/4's larger memtables. Accepted for P2
    against the write amplification it buys; a memtable bound for point reads goes to P3
    (row 43). The paced commit p50's 1.53 × (not gated) did not reproduce locally (`137e626`
    against `5aa44c4`, 12 alternating pairs at 100 commits/s, medians 93.4 and 97.5 µs,
    Mann–Whitney p = 0.42), and `p26-pre-2` itself reads 73.8 µs, above every post run: VM spread.
    Spend after the post runs: `p26-pre-2` ≈ $0.18–0.21, the rerun ≈ $0.03–0.05; the phase
    ≈ $1.2–1.4 against the $2.0 cap.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (H1, high) | Intra-L0 cost model did not match merge-all (quadratic in `O / f`, ≈ 7.8 + 2 rewrites per byte at 0.7 MB); decision 7 backwards for small flushes | Tiered intra-L0 groups (newest contiguous ≥ `l0_trigger` runs, largest ≤ 2 × smallest), a run-count cap at `l0_stop − l0_trigger`, cost table recomputed for 0.5–16 MB, deterministic simulation `l0_cost_per_flushed_byte` (≤ 6 at the default, default = lowest maximum) in exit 3; decision 7 and ADR-0037 decision 2 and alternatives rewritten |
| spec | agent review round 1 (M1, medium) | Equal-work runs had clock-driven harness work (checkpoints every 10 s, `gc()` every 100 ms; `experiments.rs:1550-1555`, `main.rs:296`); the gate never exercises the WAL-retention rule or the engine's checkpoint (≈ 54–59 MB < 64 MiB) | `--checkpoint-commits 6000` and `--gc-commits 100` in both `wa-eq` runs, counts reported (exit 4, run plan, item 26a/0); the non-exercised rules named in exit 4 with their local tests |
| spec | agent review round 1 (M2, medium) | Expected (b) result misquoted (Phase 18's 6.1–6.5 × is without debt; with debt 7.3–7.8 ×); debt does not shrink with run length; p25b-post-1 is 158.7 × / 65 ×; WAL ≈ 6.0 MB; gate statistic undefined | Cost model rebuilt on `p25b-post-1` (with `p25-post-1` alongside); equal-work estimate re-derived with debt (≈ 6.6–8.7 ×, debt up to ≈ 2.2 × WAL-only under ADR-0037); statistic defined: median over `p26-post-1..3` of with-debt ÷ WAL-only, the 1.2 × check as a ratio of medians |
| spec | agent review round 1 (M3, medium) | Intra-L0 outputs would split at `run_target_bytes` and re-trigger; GC push-downs from L0 unspecified (would loop as intra-L0); no termination measure | Intra-L0 output is one run, never split; push-downs from L0 only as L0 → L1 merges the byte rule or cap allows, never intra-L0; lexicographic measure `(Σ (LEVELS − level), L0 runs)` stated; `delete_heavy_l0_terminates` and `tombstone_push_down_waits_for_the_byte_rule` added |
| spec | agent review round 1 (M4, medium) | Read amplification of fewer L0 → L1 merges unmeasured (`lsm-reads` settles first, `experiments.rs:1931-1938`) | Exit 4 gates `wa-eq-100`'s read operations p50 ≤ 1.2 × `p26-pre-1` (p99 reported) and a new `lsm-reads --unsettled` ≤ 1.15 ×; added to suites and item 26a/0 |
| spec | agent review round 1 (M5, medium) | After close, committers could still flush, compact or checkpoint through admission and help (`storage.rs:700-774`); task waits hang to their deadline (`root.rs:321`, `build.rs:636`) | `closed` checked at commit entry, in the stall loop before each help step, in the section and in storage steps; help work refused; the coverage wait and `wait_index_ready` return `Closed`; tests `stalled_commit_after_close_is_refused`, `waits_end_at_close`; `close_stress` with a stalled writer; ADR-0039 decision 3 |
| spec | agent review round 1 (M6, medium) | The seal is three syncs and a rename (`wal.rs:1170-1290`), and may create or zero-fill a segment inside the section; one segment per backup; `T` undefined when the segment has no frames | Real cost stated; a spare prepared outside every lock first (`backup_prepares_a_spare`); `T = appended_through` without frames (`backup_seal_without_frames`); ADR-0040 decision 2 and consequences updated |
| spec | agent review round 1 (M7, medium) | `backup_equals_snapshot` needs a pin at `T` (`read_at` below the horizon fails) | The test pins a read-only snapshot before the backup and asserts `T ≥ horizon` |
| spec | agent review round 1 (M8, medium) | The edit log freezes `ComponentEdit::apply`'s semantics into the format (`manifest.rs:1229-1295`) | Apply rules are payload version 1's meaning (ADR-0036 decision 1), any change bumps the version; `edit_apply_goldens` pin results on fixed base entries |
| spec | agent review round 1 (M9, medium) | A fallback to an older manifest could reach files cleanup removed (retired files go before manifests, `checkpoint.rs:695-761`) | Cleanup removes superseded manifests and syncs the directory before retired files and segments; a CRC-valid snapshot failing `decode_checked` is `CheckpointCorrupted`; tests `cleanup_removes_manifests_first`, `invalid_snapshot_is_corruption`; ADR-0036 decisions 4 and 6 |
| spec | agent review round 1 (L1, low) | The cut formula fired about 19 % early (2.6 × baseline against a 3.1 × total) | Both sides at 2.6: `A ÷ 5 010 × 12 660` (recomputed after round 1's additions), threshold 15 000 |
| spec | agent review round 1 (L2, low) | Citations: ADR-0036 "lists twice"; LevelDB's lock lines; `Durable::seal_wal`'s file; `sim.rs` lines; `appended_counter`'s crate | Fixed: one listing (`:504`) feeding both the number and the check; `PosixLockTable` `:499`, `LockFile` `:656`; `rizzdb-log/src/lib.rs:177` and `wal.rs:1170`; `Inner` at `sim.rs:262-283`; `rizzdb-log/src/lib.rs:226` |
| spec | agent review round 1 (L3, low) | The tolerant remove lists on any remove error | `Vfs::exists` (required) replaces the listing; the `lists` gate now covers error paths |
| spec | agent review round 1 (L4, low) | "2 000 runs in the database" was ambiguous | "in other tables" in both exit 1 gates |
| spec | agent review round 1 (L5, low) | NFS emulates `flock` with POSIX locks (no same-process exclusion); fork and exec inheritance | A process-wide set of held lock paths as a backstop; `O_CLOEXEC` and fork stated; ADR-0038 decision 1 and consequences |
| spec | agent review round 1 (L6, low) | `export` and `local_dir` had defaults, against the "required" rationale for `lock` | All four new methods required; `copy_export` shared helper; every wrapper forwards (≈ 80 mechanical lines) |
| spec | agent review round 1 (L7, low) | `std::thread::spawn` is disallowed (`clippy.toml:27`); the loom filter needs a `*_loom` module | `#[allow]` with a reason on the one test; `close_races_commit` in `close_loom.rs` |
| spec | agent review round 1 (L8, low) | The commit gate during one backup samples few commits | 20 backups in a row against an equal window without; the seal's hold reported per backup |
| spec | agent review round 1 (L9, low) | An interrupted backup's state was unnamed | Named in exit 8, the `backup` doc comment and ADR-0040: `ManifestMissing` at open, `DatabaseExists` at a new backup, the operator deletes it; test `interrupted_backup_is_named` |
| spec | agent review round 1 (L10, low) | Removing the age rule and the L0 count trigger exceed the plan's wording | Decision 16 |
| spec | agent review round 1 (L11, low) | A file could reach `2 × snapshot + 1 MiB`, above `MAX_MANIFEST_LEN` past ≈ 31 MiB snapshots | A roll also when the next frame would cross 64 MiB; the weaker amortization above 32 MiB snapshots stated as a limit |
| spec | agent review round 1 (L12, low) | `horizons()` reads the clock; the clock test must hold no pins across commits | Stated in exit 3's gate and the test plan |
| spec | agent review round 2 (M1, medium) | The L0 → L1 cap made every L0 → L1 merge at small flushes cost `1 + O / B0` (0.5 MB: ≈ 1.4 + 3.0; 64 KiB ≈ 23 at ratio 1); varying sizes defeated the 2 × rule; gate sizes stopped at 0.5 MB | Only the byte rule merges into level 1; at the cap (10 runs) the cheapest adjacent pair is merged within level 0; group factor 4 and maximal extent from the newest start; the simulation gate now covers 64 KiB–16 MB, uniform and varying streams, `O` 32/40/48 MiB, at most 8 (draft: 7.3 at ratio 1); cost table, decision 7 and ADR-0037 corrected |
| spec | agent review round 2 (M2, medium) | Quiet trees never push tombstones out of level 0 (`compact.rs:20-24`, `:327-333`); `delete_heavy_l0_terminates` passes trivially | Idle push-down: a tree with no flush for `checkpoint_wal_bytes` of WAL pushes tombstone-heavy L0 runs down once per idle interval; never per flush; tests `deleted_table_reclaims_when_idle`, `push_downs_are_not_per_flush`; a fully idle database reclaims at its next writes or an explicit call (known limit) |
| spec | agent review round 2 (M3, medium) | Close checks `closed` only at step start; a help step in flight (`storage.rs:747-752`) could write after the seal | A storage gate (reader-writer, rank 0): steps hold it shared after reading `closed`; `Engine::drop` sets `closed`, takes it exclusive, then stops tasks and seals; test `help_in_flight_finishes_before_seal`; `close_stress`'s claim now follows from the gate; ADR-0039 decision 3 |
| spec | agent review round 2 (M4, medium) | A failed roll whose remove also failed could leave `MANIFEST-<n+1>` CRC-valid while later appends to `n` are acknowledged and cleanup deletes inputs `n+1` references | Any failed roll closes the current log; the next install rolls above every attempted number; files stranded and deletions suspended until it succeeds; test `failed_roll_then_install`; ADR-0036 decision 5 |
| spec | agent review round 2 (L1, low) | The default-ratio rule could tie (ratios 1 and 2) | Within 5 % counts as tied; the smaller ratio wins |
| spec | agent review round 2 (L2, low) | The simulation was under-specified (what counts, whether `O` grows, the group's extent, the meaning of "never reaches `l0_stop`") | Defined: intra-L0 plus L0 → L1 output bytes over flushed bytes (not the bench's counter); `O` fixed per case at 32/40/48 MiB; the maximal group from the newest qualifying start; the run-count check is the rule's bound with serialized steps, the stall stays the backstop |
| spec | agent review round 2 (L3, low) | Ratio-4 figures at 8 and 16 MB were wrong (four runs already give `B0 ≥ O`: ≈ 2.05 and 1.52) | Cost table, decision 7 and ADR-0037 alternatives use the simulated figures |
| spec | agent review round 2 (L4, low) | The diagnosis misattributed merges: `p25b-post-1` is 6 merges, 2 trivial, 0 GC, 6 push-downs (`p25-post-1` 4, 4, 0, 4); push-downs carry about half of the bytes; the simulation has no tombstones | Cost model row rewritten; ADR-0037's context corrected; push-downs from level 0 now obey the byte rule or the idle rule, and the simulation's lack of tombstones is stated |
| spec | agent review round 2 (L5, low) | Raw data not committed | The coordinator commits `docs/experiments/raw/p25b-post-*` with the Phase 25b results; the spec only references it |
| spec | agent review round 2 (L6, low) | "Margin 1.3–3.4 ×" was a difference | A factor of 1.15–1.5 in the cost model and the risks |
| spec | agent review round 2 (L7, low) | The backup's spare is not guaranteed (a concurrent rollover; `SimVfs` makes none) | Best effort, stated; without a spare the seal creates its segment inside the section, which exit 8's hold measurement includes; `backup_prepares_a_spare` runs on `StdVfs` with preallocation on and no concurrent rollover |
| spec | agent review round 2 (L8, low) | Level 0's priority in the picker was undefined | Level 0's score: `B0 × r / O` under the byte rule, `n / l0_trigger` with a group or at the cap, else 0, so GC and deeper levels are not blocked; idle push-downs are GC steps; test `l0_score_zero_without_group` |
| spec | agent review round 2 (L9, low) | Level 0 can hold more than `O` (16 MB flushes: 64 MB); `Session::sync` after close unspecified | Up to about 2 × `O`, in decision 7, the risks and ADR-0037; `Session::sync` after close returns `Ok(durable_ts)` without syncing, or `Poisoned`; test `session_sync_after_close` |
| spec | agent review round 3 (H1, high) | Holding the gate exclusive across `stop_tasks` deadlocks: a task blocked on the shared side behind the writer is joined (`executor.rs:43-47`, `:129-132`) | The exclusive acquisition is a barrier, taken and released at once before the tasks stop; later acquirers re-read `closed` and leave; spec exit 6, the Close algorithm and ADR-0039 decision 3; loom `close_races_task_entry` (a task between its check and its acquisition) |
| spec | agent review round 3 (M1, medium) | Nested shared acquisitions deadlock behind a waiting writer or trip the rank checker (`storage.rs:815-826`, `maintenance.rs:13-31`, `locks.rs:93-96`); the test checkpoint hook commits under rank 1 (`checkpoint_capture.rs:105`, `:343-345`) | The gate is taken only at outermost entry points (listed), with a thread-local held flag so nested calls skip it; acquired only with no engine lock held; the hook path covered by the flag; test `nested_entry_points_take_the_gate_once` |
| spec | agent review round 3 (M2, medium) | A short-circuited sync after close could let an in-flight flush install a run ahead of the WAL through the durable hook (`lib.rs:280-289`, `:734-755`) | Only `Session::sync` short-circuits, and only once `sealed` is set after the seal; `EngineInner::sync` and the durable hook are unchanged; test `flush_during_close_syncs_first` |
| spec | agent review round 3 (M3, medium) | Idle push-downs fire about once per interval on a trickle-written tree (cost follows other traffic); the traffic guard's fate was unstated (`lsm.rs:2488-2549`, `compact.rs:448-451`) | Idle requires the traffic flag clear (kept, with work item 9's trivial-move exception) and no write or flush of the tree for C; a cost limit of `max(C, 4 × (B0 + O))` of WAL between idle push-downs; test `trickle_table_is_not_idle` (1.05 C and 2.1 C) |
| spec | agent review round 3 (M4, medium) | Cost figures depend on the seed and stop point; ratio 2 beats 1 by more than 5 % in longer runs; adversarial sizes reach 9–10 | Each case runs to 50 × `O` flushed bytes, 10 seeds, gated on the maximum, reported as a distribution; the selection is pre-registered (the coordinator's rule) and re-run on the real picker in 26a/4; no default hard-coded in decision 7, ADR-0037 or the `LsmConfig` doc; adversarial streams reported and stated as a known limit (≈ `log2(O / f)`) |
| spec | agent review round 3 (L1, low) | "≤ 10 runs plus in-flight flushes (`max_frozen` 2)" is wrong during a long compaction; timed model shows stalls at 1 MB flushes | Corrected: at most 10 after its steps, up to the stall during a long compaction; stall counts and time reported in exit 4's runs |
| spec | agent review round 3 (L2, low) | Idle details unspecified (per tree, the mark, global WAL, relation to the traffic flag and the trivial-move exception, reopen) | Specified in rule 4: per tree, the mark set at the tree's own writes and run-writing flush installs, in memory, reset at open, over global WAL; the traffic flag and its exception kept; reopening more often than C never idles (known limit); test `idle_mark_ignores_other_trees_flushes` |
| spec | agent review round 3 (L3, low) | The tiny cap `l0_stop − 1` left a margin of 1 | `l0_stop − 2` under tiny settings too (tiny `l0_stop` is 12) |
| spec | agent review round 3 (L4, low) | Failed-roll wording: stale `n+1` removal, suspension when the remove succeeded, full disk | Failed attempts' names join the known manifests, so cleanup removes a stale one; no suspension when the remove and directory sync succeeded; full disk keeps deletions suspended (known limit); ADR-0036 decision 5 |
| spec | agent review round 3 (L5, low) | The cap's "as in rule 2" was vague | The cap's output is one run, never split; the drop rule counts older L0 runs outside the pair and levels ≥ 1, as `at_base` does |
| 26a/0–1 | review of 26a/0–1 (`fedd290`, `f436c3e`, `ccca06f`; no correctness findings, 4 low) | Lock order, release on every path, `StdVfs` canonical set and flock, `SimVfs` crash, wrappers, every listing consumer, `--commits` exactness, counted checkpoints, bytes per source and the unsettled state checked; exit 5 tests fail under two mutations. Low: (1) note 5 vs note 9 on `p26-pre-1`'s commit; (2) `lsm_reads_unsettled_completes` did not assert a non-empty level 0; (3) `scan_costs` reused a directory holding only `LOCK`; (4) a renamed held directory says "held by another process" | (1) note 5 points to note 9; (2) the test asserts level 0 is non-empty; (3) `LOCK` alone is not a table; (4) left as is (still `DatabaseLocked`). Items 26a/0–1 are Reviewed |
| 26a/2–3 | review of 26a/2–3 (`2bd687a`, `18aa2d3`; deep, no production defects, 5 test-strength findings) | (1) `durable_holds` (`crash.rs:1100-1116`) accepted any durable prefix of the current manifest that decodes, weaker than "at most one unsynced frame": without the append's `sync_data` (`checkpoint.rs:853`) it still passed; (2) `failed_roll_then_install` only asserted that the chosen state was one of all states seen; (3) the reviewer's scratch tests (random crash points with manifest faults, crash–recover–crash, memory equals disk after every step) were worth keeping; (4) `installs_and_cleanups_list_nothing` never ran the runtime orphan scan (no deferred orphans at its reopen); (5) a failed roll whose removal succeeded stayed in `known`, and cleanup counted its not-found remove in `stats.deleted` (`checkpoint.rs:1111-1121`) | (1) `check_installs` first requires the current manifest file's durable bytes to decode to `Engine::current_manifest()` (the last acknowledged state, or the one an undone failed install left); without the append's sync it now fails there in the LSM and column-primary crash loops, and the other crash-loop tests fail at their own checks; (2) the chosen state is the last acknowledged one or a later attempt (each install's attempt is recorded); (3) `random_crash_points_keep_acknowledged_installs` (16 seeds) and `crash_recover_crash_keeps_acknowledged_installs` (3 seeds) in `checkpoint/edit_log_tests/crash_points.rs`, and `memory_equals_disk_after_every_step` in `tests/manifest_log.rs` (`work` takes a check after each step); with the failed roll's strand and suspension disabled, both crash-point tests and `failed_roll_then_install` fail; (4) compaction inputs retired after the last cleanup, a quiet reopen, a crash before its first install and a reopen of the crash image: its deferred orphans are all deleted by the runtime orphan scan, with no listing; (5) a removed failed roll is forgotten, and cleanup counts only manifests it actually removed (`remove_counted`); test `a_removed_failed_roll_is_forgotten`. Items 26a/2–3 are Reviewed |
| 26a/4 | deep review of 26a/4 (`8a3d703`; M, reproduced) | With `l0_trigger` 1 compaction never stops: a one-run window is always similar, so below the byte rule `Group(i..i+1)` rewrites one level-0 run into an equal copy forever (`compact.rs`, `level0_rule`, rule 2); `maintain_storage()` never returns | An intra-L0 group needs `max(l0_trigger, 2)` runs; the termination claim states that every intra-L0 merge lowers the run count; regression tests `l0_trigger_one_terminates` and `l0_trigger_one_compaction_ends` (fails before), `intra_l0_merges_need_two_runs_and_the_cap_ignores_the_trigger` (note 37) |
| 26a/4 | deep review of 26a/4 (L) | The cap scored `n / l0_trigger`, so with `l0_trigger > l0_stop − 2` the pair merge did not fire at `l0_stop − 2` as documented | The cap scores `n / min(l0_trigger, n)` (at least 1); module documentation and note 37 |
| 26a/4 | deep review of 26a/4 (coverage) | No test crashed an intra-L0 install; the crash loop was not shown to reach one | `an_intra_l0_merge_crashed_at_every_operation` (20 crash points); `CrashStats::intra_l0_merges`, asserted in the LSM and column-primary crash loops; a 300-run campaign after the fix. Item 26a/4 is Reviewed |
| 26b/1–2 | deep review of 26b/1–2 (`137e626..775033f`; no high or medium; L1 reproduced) | L1: the gate's depth counter was per thread, not per engine (`close.rs`, `enter`): a thread inside engine A's step reaching engine B's entry point skipped B's gate, so B's barrier passed while the thread worked inside B (storage work after B's seal); and `CloseState::close`'s debug assertion fired when an engine was dropped on a thread inside another engine's step | The thread-local holds a depth per `CloseState` (keyed by its address); an entry point of another engine takes that engine's gate (rank 0 may be taken while another gate is held); the assertion checks only the closing engine; test `the_gate_is_per_engine` (the reviewer's repro); note 50 |
| 26b/1–2 | deep review of 26b/1–2 (N1, note) | `EngineInner::close`'s doc said "wake, then barrier"; the code passes the barrier first | Doc corrected (barrier, then wake; the waits hold no gate) |
| 26b/1–2 | deep review of 26b/1–2 (N2, note) | A forced index capture after the close returns `Closed`, also where it would have been `NotCovered` | Accepted by the coordinator as recorded in note 41; no change |
| 26b/1–2 | deep review of 26b/1–2 (N3, note) | `CheckedVfs::export` checked only the source name: an export of a `wal-` name inside the commit section passed, and the check moved the rollover state | Every export inside the section is flagged, whatever its file, without touching the rollover state; `dest`'s operations happen only inside that flagged export; test `an_export_in_the_commit_section_is_an_engine_bug`; item 26b/3 exports outside the section; note 50 |
| 26a/4 | coordinator analysis after the review (follow-up; GCP `lsm-reads --unsettled`) | An explicit `checkpoint_flushing` did not reclaim a quiet tree's tombstone-heavy level 0 as rule 4 and the known limit promise: it only froze and flushed (`checkpoint_capture.rs:92-100`), and its flushes reset the idle mark (`mark_flushed`), so `tree_activity` (`lsm.rs:2532-2540`) never allowed the push-down; two such runs per tree stayed after the settle (reads 1.2–1.7 ×, absent key 3.7 ×) | The explicit idle mark (note 70): set after the checkpoint on trees without traffic, cleared by the next flush, write or idle push-down; plain checkpoints do not mark. Tests `flushing_checkpoint_reclaims_a_quiet_tree` (fails before), `plain_checkpoint_does_not_mark_idle`, `explicit_idle_mark_expires_at_the_next_write_or_flush`; `lsm-reads --unsettled-updates N` reported (note 71) |
| 26b/1 | coordinator, from the 26b/5 agent (test race) | `owned_txns_cross_threads` (`crates/rizzdb-txn/tests/sessions.rs`) began each writer's transaction in the `map` that spawned the previous writer's thread, so a later writer could see earlier commits (≈ 1 in 300 runs) | All four transactions begin before any thread starts (`7ab6d5a`, note 64); 0 failures in 1 500 runs |
| 26b/3–5 | agent review of 26b/3–5 (1, low) | A failed backup's cleanup removed the manifest and the data files with one `sync_dir` at the end (`backup.rs:119-122`); a crash during it could keep the manifest's entry and lose the data files' (open: missing file, not `ManifestMissing`) | The last created name (the manifest, when it exists) is removed and synced first, then the rest; module doc updated |
| 26b/3–5 | agent review of 26b/3–5 (2, low) | `dest`'s own entry in its parent directory is never synced | Documented in `backup.rs`'s module doc (the caller syncs the parent, as with `Engine::create`); no change to the API |
| 26b/3–5 | agent review of 26b/3–5 (3–4, test gaps) | No crash test runs storage work during a backup (the crash config has no executor; `backup_crash_points`' hook only commits); no backup racing close; no crashed destination with preallocated segments; `backup_equals_snapshot` ignored its `Held` checkpoint's result | The checkpoint's result is now asserted (30 seeds pass). The rest is accepted for P2: the hold's deferral is covered by `backup_equals_snapshot` and `backup_hold_defers_deletion`, a deleted chosen segment fails the export; listed for the P2 review |
| 26b/4 | agent review of 26b/3–5 (6, note) | The bench's restore check covers only the last backup's `ITEMS` rows at `T`, uncrashed | Accepted: the crash properties are the crash loop's and `backup_crash_points`' job; the bench measures cost |
| 26b/6 | coordinator analysis of the post runs (bench race) | `settle_storage` (`crates/rizzdb-bench/src/experiments.rs`) returned while a storage task held a push-down, so `lsm-reads` read a tree still changing (LSM point by key warm 1.682 ×) | `1422cae`: the settle finishes compactions; rerun `p26-reads-1..3` (note 74; row 43) |
| 26b/6 | coordinator analysis of the post runs (point read, commit p50) | `wa-eq-100`'s point read 1.261 × against a single pre run; paced commit p50 1.53 × | Second pre run `p26-pre-2`: the point read's rise is real, accepted for P2 with a P3 item; the commit p50 is VM spread (note 75; row 43) |

## Outcome

Measured on `p26-post-1..3` at `5aa44c4` against `p26-pre-1..2` at `07df571` (exit 4) and
`p25b-post-1..3` (exit 9), with `p26a-check-1` at `137e626` as a diagnostic and the `lsm-reads`
rerun `p26-reads-1..3` at `960f5cb` after the bench's settle fix. Every run used the same kernel,
so no control run was made. See [phase-26-results.md](../experiments/phase-26-results.md).

| Exit | Outcome |
| --- | --- |
| 1 Edit log | Met by items 26a/2–3 (notes 10–25), ADR-0036. |
| 2 Generation C | Met by item 26a/2 (notes 10–15). |
| 3 No clock, cost by bytes | Met by item 26a/4 and its follow-ups (notes 27–37, 70–72), ADR-0037. |
| 4 Criterion 6 on GCP | Criterion 6 met: median `r` of `wa-eq-100` 4.159 (gate ≤ 10, pre 40.68), the two rates 0.9995 ×, equal work in every run; facet count 1.004 ×; `lsm-reads --unsettled` 0.915–1.142 ×. **Missed:** the point read p50, 1.261 × `p26-pre-1` (1.176 × `p26-pre-2`), accepted for P2 (row 43). |
| 5 Directory lock | Met by item 26a/1 (notes 6–8), ADR-0038. |
| 6 Owned sessions | Met by item 26b/1 (notes 38–44, 50), ADR-0039. |
| 7 Export | Met by item 26b/2 (notes 45–50), copy only (row 41). |
| 8 Online backup | Met: local tests (26b/3, notes 51–55) and 0 commits ≥ 100 ms during 20 backups in every post run (max 70 ms). The linked-bytes gate is cut (row 41). |
| 9 No regression | Met but one kind: e-shop paced p50s 0.825–1.012 ×, closed loop 1.006 ×, `latency-lsm` 0.981 ×, `recovery-lsm` 0.993 ×, 0 stalls; `lsm-reads` (rerun) 0.975–1.099 ×. **Missed narrowly:** column-primary point by key warm 1.114 ×, accepted (row 43). |
| 10 Correctness | Met: the definition of done at every item; crash campaigns of 600 (26a/3), 300 (26a/4) and 300 (26b/5, with the backup stream) runs, all passed. |
| 11 Open items | Reported: open run handles per million rows, `wa-eq` 26.0 (pre 19.0), `recovery-lsm` 24.0. Rows 33(d) and 37(d) stay P3 items. |

**What differed from the design.**
- The cut rule fired after 26a/2–3; items 1–3 of the cut list apply (row 41).
- The explicit idle mark (note 70) and `--unsettled-updates` (note 71) were added after 26a/4's
  review.
- The crash loop's backup stream is opt-in in the library (row 42(a)).
- The bench's settle now drives compactions to the end (`1422cae`), and `lsm-reads` was rerun.
- **Size:** `crates/` and `scripts/` gained 12 644 insertions (1 132 deleted) over the phase,
  inside the estimate of ≈ 10 600–15 500.


## Retro

- **A single pre run cannot carry a 1.2 × gate on a paced latency.** Point-read p50s move by
  ≈ 7 % between two runs of the same commit and by up to ≈ 20 % in `wa-lsm-100`. Gating against
  one pre run made a real but modest rise look like it might be VM spread, and settling that
  cost a second 2.3-hour run. Run the pre of a latency gate at least twice.
- **A bench settle must wait for the engine, not for the queue.** `settle_quiet` saw an empty
  queue while a task was mid-compaction. The fix is in the bench; the engine should say "busy"
  (P3).
- **A diagnostic run between the two halves pays for itself.** `p26a-check-1` placed the point
  read's rise in 26a/4 at once, so no time went to 26b's code.
- **The equal-work protocol worked.** With commit, checkpoint and `gc()` counts fixed, the
  write-amplification gate read the same at both rates to within 0.05 %; Phase 25b's
  rate-dependent figures are gone.
