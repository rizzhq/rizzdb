---
id: ISS-bxvb
title: "Move the LSM authority out of rizzdb-txn and make the reference store test-only"
status: done
priority: P2
milestone: MS-0041
depends: [ISS-mbzj]
created: 2026-12-15
adrs: [ADR-0091, ADR-0041, ADR-0024]
closed: 2026-12-18
---

# ISS-bxvb — Move the LSM authority out of rizzdb-txn and make the reference store test-only

## Goal

About 10k lines of storage code live inside the transaction crate behind a 25-method reader trait, and the in-memory reference authority is still selectable in production configuration. Move the LSM authority behind a narrower storage trait in its own crate and compile the reference store only for tests.

## Outcome

- Extracted `crates/rizzdb-store` (8,639 production / 1,095 support / 4,655 test lines) directly below `rizzdb-txn` in the workspace DAG (`ADR-0091`; amended `ADR-0041` and `ADR-0024`), moving `LsmAuthority`, `LsmEnv`, `LsmConfig`, `BlobCatalog`, `CheckedVfs`, `StorageCounters`, `StorageProgress`, `LsmStats`, chunked read cursors, and storage traits out of `rizzdb-txn`.
- Narrowed `TableReader` from 20 methods (25 prior to `ADR-0090`) to 11 orthogonal methods (`lower`, `get`, `multi_get`, `scan`, `scan_columns_owned`, `index_get`, `index_probes`, `index_entries`, `index_entries_count`, `index_range`, `estimate`) plus `TableReaderExt::index_probe` and `EphemeralTable` for staged DDL.
- Gated `RefAuthority`, `RowStorage::Reference`, and full-state checkpoint helpers strictly under `#[cfg(feature = "testing")]`, defaulted `rizzdb-bench` to `RowStorage::Lsm`, rejected `TableStorage::Reference` during both DDL staging and open in non-`testing` builds, and added `crates/rizzdb-store/src/reference.rs` to `xtask count-lines` `SUPPORT_FILES`.
- Updated `tools/xtask`, `.config/nextest.toml`, `scripts/check-closeout.py`, `scripts/tests/check_closeout_test.py` (including `LOOM_CRATES` and unit `mod diff` discovery), `.github/workflows/{ci,nightly}.yml`, `docs/architecture.md`, and `README.md`.
- Verified with independent diff review (fixed 3 findings: non-`testing` DDL guard, `rizzdb-store` in `LOOM_CRATES`, and `WORK_BOUND` chunking in `RefAuthority::index_probes`), `scripts/check-scripts.py`, `scripts/check-closeout.py --pre-push` (14/14, 1,550 workspace CI tests + 9 bench fast tests), `scripts/check-bench-plain.py` (13/13 `testing: off`), `cargo check -p rizzdb --no-default-features --all-targets`, `cargo doc --workspace --no-deps --all-features`, `rizzdb-store` loom tests (2/2), and `rizzdb-store` release differentials (44/44).
