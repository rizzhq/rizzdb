# Phase 19 — Engine decomposition and legacy removal

- **Status:** Draft
- **Plan section:** [`docs/p2-plan.md#phase-19--engine-decomposition-and-legacy-removal`](../p2-plan.md)
- **ADRs:** none new. Decision D2 (no compatibility) removes the P0 upgrade of ADR 0012's
  recovery and the WAL format 1 of ADR 0002; both ADRs get an amendment note.
- **Size:** M

## Goal and exit criteria

Make the engine smaller and easier to change before the commit-path and read-path rebuilds
(Phases 20 and 21). Behavior does not change.

1. **Legacy deleted.** The following are removed with their tests:
   - WAL format 1 and manifest v1;
   - the P0 checkpoint upgrade (`.ckpt`, `Checkpointer::upgrading`, the recovery `legacy` and
     `upgrade` plans, `RecoveryReport::upgraded`);
   - `MirroredDurable` and the code only it reaches (`Checkpointer::write_from`,
     `write_from_with`, `StateSource`, `recover_full_state`);
   - the dead `EngineConfig::pump_batch`.

   A database written by format 1 or P0 now fails to open with `Error::Unsupported`, naming
   the format.
2. **Full-state `.tbl` stays,** as the reference (and columnar test) authority's persistence.
   These authorities are the test oracle, and the crash loop and differentials reopen them.
   Removing `.tbl` would remove those tests (P2 decision log row 7).
3. **`lib.rs` split.** `crates/nexdb-txn/src/lib.rs` keeps the crate docs, module list and
   re-exports, `Engine`, `EngineInner` (struct and construction) and the commit-section types.
   It ends at ≤ 1 200 lines. The rest moves, unchanged, into modules by concern:

   | Module | Contents |
   | --- | --- |
   | `config.rs` | `EngineConfig`, `PinPolicy`, retention budget types, `TestHooks` |
   | `ddl.rs` | `create_table`, `create_projection`, `add/rename/drop_column`, `alter_table`, `create_index` |
   | `checkpoint_capture.rs` | `checkpoint*`, `capture_checkpoint`, `capture` module, `install_capture`, `write_and_install`, derived-file checks, `CaptureProbe`, `CheckpointHook` |
   | `maintenance.rs` | `maintain*`, task spawning, representation accessors, waits and rebuilds |
   | `retention.rs` | `gc`, `retention`, live and retained bytes, retention counters |
   | `lsm_control.rs` | the `lsm_*` control and test hooks |
   | `stats.rs` | `reset_maxima`, anatomy, lock and sync stats, row accessors for tests |

   The tests in `lib.rs` move with the code they test.
4. **Tuning separated from test hooks.** The test-only and fault-injection fields move from
   `EngineConfig` into `EngineConfig::test: TestHooks` (`#[doc(hidden)]`, `Default`):
   `columnar_tables`, `conflict_prune_batch`, `work_batch`, `break_uniqueness`,
   `inject_rep_panic`, `inject_authority_panic`, `max_index_codes`, `read_faults`,
   `load_representations`. `EngineConfig` keeps only tuning and storage choices.
5. **No behavior change.**
   - The full definition of done passes.
   - No test is deleted except those of the removed legacy (exit 1), each listed in the
     implementation notes.
   - The `eshop` closed-loop smoke test and `commit-disk` on `SimVfs` stay within noise
     (commit p50 ±10 %) of the Phase 18 commit.

## Scope

**In:** exits 1–5.

**Out:**
- **The catalog as an `Arc` snapshot** (plan item). It moves to Phase 21. There, `Authority` is
  split, and the authority map and `last_mutation` that share the `Store` lock with the
  catalog move too. Done here, the swap would be redone in Phase 21 (decision log row 8).
- **Any change to the commit path** (Phase 20).

## Design

### Removal order

1. **`nexdb-log` tests on `MirroredDurable`.** These are `tests/crash.rs`, `tests/recovery.rs`,
   and the `MirroredDurable` cases of `tests/recovery_v2.rs`. They test the log crate through a
   P0-style full-state mirror. The engine-level recovery tests (`nexdb-txn` `recovery_v2.rs`,
   `checkpoint.rs`, `persisted_recovery.rs`, the crash loops) cover the same recovery paths
   through the real authorities, so these tests go with the type.
2. **Format 1.** `codec.rs` and `wal.rs` lose their format branches. The reader rejects
   format 1 with `Unsupported`. Manifest v1 goes, with `AnyManifest` reduced to v2. Recovery
   planning loses `legacy` and `upgrade`.
3. **The engine.** `recovery.rs` and `lib.rs` lose the `legacy` rows parameter, the upgrading
   lease bypass and the re-persist trigger. The P0 upgrade tests in `nexdb-txn`
   `tests/recovery_v2.rs` go, and a new test checks that a format 1 WAL and a P0 checkpoint
   are refused.
4. **The fixtures.** `write_p0_checkpoint`, `write_manifest_v1` and the `wal_format` switch go
   from `nexdb-log` `testing.rs`.

### Split mechanics

- **Pure moves.** Each moved method stays an `impl EngineInner` (or `impl Engine`) block in its
  new module, with visibility widened only to `pub(crate)` where a module boundary needs it.
- **Commits.** One commit per module, so each diff is a move. They are checked with
  `git diff --color-moved=dimmed-zebra` in review.

### `TestHooks`

```rust
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct TestHooks {
    pub columnar_tables: Vec<String>,
    pub conflict_prune_batch: Option<usize>,
    pub work_batch: Option<usize>,
    pub break_uniqueness: bool,
    pub inject_rep_panic: /* unchanged type */,
    pub inject_authority_panic: /* unchanged type */,
    pub max_index_codes: Option<usize>,
    pub read_faults: /* unchanged type */,
    pub load_representations: /* unchanged type */,
}
```

- **Types and defaults:** each field keeps its current type and default.
- **Call sites:** every `EngineConfig { x: …, .. }` becomes
  `EngineConfig { test: TestHooks { x: …, ..TestHooks::default() }, .. }`; about 240 sites,
  mechanical.

## Test plan

- **Definition of done.** The full DoD, including loom and `NEXDB_LSM_TINY`.
- **New refusal test.** Format 1 and P0 inputs are refused with `Unsupported`.
- **Inventory.** The implementation notes list the deleted tests, each with the legacy feature
  it tested.
- **Performance check.** Exit 5's comparison, run on the same host before and after.

## Open questions

None.

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Remove `MirroredDurable`, format 1, manifest v1 and the P0 upgrade | Exit 1, 2; refusal test | — | Pending | |
| 2 | `TestHooks` | Exit 4 | — | Pending | |
| 3 | Split `lib.rs` | Exit 3 | 1, 2 | Pending | |
| 4 | Verification | Exit 5 | 3 | Pending | |

## Implementation notes

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |

## Retro
