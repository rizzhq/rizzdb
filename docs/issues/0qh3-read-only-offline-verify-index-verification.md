---
id: ISS-0qh3
title: "Read-only offline verify, index verification accuracy, and release overflow and panic hardening"
status: planned
priority: P1
milestone: MS-0042
depends: []
created: 2026-12-22
---

# ISS-0qh3 — Read-only offline verify, index verification accuracy, and release overflow and panic hardening

## Goal

Addresses findings 21 (`STO_verify_false_positive`), 22 (`DUR-verify-not-readonly`, silent
recovery/torn-tail/seg-rebuild), and 29 (`[profile.release] overflow-checks`, reachable `expect` /
`panic!` surface) of the [2026-12-21 review](../reviews/2026-12-21-claude.md), plus all sibling
`verify.rs` bugs found in our codebase audit:

1. **Strictly read-only offline `rizzdb-server verify --data <dir>`:**
   - Implement a read-only open/inspect path for offline `verify` that never acquires a write
     `LOCK` mutation, never deletes spare/orphan WAL segments, never writes a new `MANIFEST-*`,
     and never runs `close()`/`seal_on_close()`. It must succeed on a `chmod -R a-w` directory,
     leave directory file hashes/mtimes byte-identical, and report what WAL replay / torn-tail
     truncation would occur without mutating disk.
   - Surface `RecoveryReport` (`replayed`, `torn_tail`, discarded tail bytes, `orphans_deleted`,
     rebuilt `.seg` files) to server startup logs and the public `rizzdb` API.
2. **Fix all 6 accuracy defects in `crates/rizzdb-txn/src/verify.rs`:**
   - **FTS JSON columns (`verify.rs:1252`):** extract tokens from both `Value::Text` and
     `Value::Json` columns (eliminating false positives on README's `USING FULLTEXT (name, specs)`
     and false negatives on JSON-only FTS indexes).
   - **FTS tokenizer parity (`verify.rs:1253`):** tokenize with `emit_parts = true` matching
     indexing (`PreparedFtsDoc::from_text`, eliminating false positives on hyphenated words like
     `"Wi-Fi"`), and issue exact quoted queries (by `IndexId`) so missing postings cannot hide
     behind prefix/typo fallback.
   - **JSON bitmap parity (`verify.rs:1230-1246, 1388-1411`):** align expected counts with
     `json_bitmap_eval`'s text/numeric coercion and `OverflowPath` rechecks (eliminating false
     positives on mixed `2` / `"2"`, `1.0` / `1`, and `1e2`).
   - **Online build readiness (`verify.rs:1039` vs `1060-1077`):** filter `bitmap_ixs`, `json_ixs`,
     and `fts_ixs` for readiness/coverage just like `ordered_ixs`, avoiding false positives during
     concurrent online index builds.
   - **Revive dead `.blb` cross-check & unify snapshot (`verify.rs:393-398, 1019, 1098-1131`):**
     inspect unresolved blob refs directly before resolution (fixing dead `row.blobs()` code) and
     hold the manifest/blob pin across `begin_read_only()` so file-level and cross-structure checks
     inspect one consistent snapshot; validate row values against `check_row` (catching invalid
     UUID/array values).
   - **Bounded `verify_wal` / `build_scrub_queue`:** restrict verification to segments pinned by
     `FileHold` and never assert `allow_torn_tail = false` on the live active tail segment.
3. **Enable `[profile.release] overflow-checks = true` (A/B measured) & harden panic surface:**
   - Add `[profile.release]` with `overflow-checks = true` in `Cargo.toml` and measure its impact
     with `scripts/bench-smoke.py` A/B against the pre-`MS-0042` baseline.
   - Replace user-input- and disk-corruption-reachable `.expect()`/`panic!` sites with clean errors:
     - `CREATE INDEX` per-table `u16::MAX` check matching `manifest/edit.rs:696` / `wire.rs:309`.
     - `row_sequence(&kv.key)` (`rizzdb-store/src/lsm/read.rs`, `rizzdb-lsm/src/iter.rs`,
       `colscan/*`, `run/fetch.rs`) returning `StorageCorrupted` on malformed key lengths.
     - `crates/rizzdb-txn/src/recovery.rs` and `crates/rizzdb-log/src/wal.rs` recovery `.expect()` /
       direct map indexing returning `WalCorrupted` / `CheckpointCorrupted`.
     - `crates/rizzdb-server/src/wire.rs:1118` (`write_param_description`) returning `io::Error`.

Reproducers: [`STO_verify_false_positive.sql`](../reviews/2026-12-21-claude/STO_verify_false_positive.sql),
[`DUR-verify-not-readonly.txt`](../reviews/2026-12-21-claude/DUR-verify-not-readonly.txt).

When this closes: `STO_verify_false_positive.sql` passes with `VERIFY OK`, `rizzdb-server verify`
passes on a `chmod -R a-w` directory and catches every injected corruption class in a negative
test matrix, `overflow-checks = true` is enabled and A/B measured, and disk/SQL-reachable panics
return structured errors.
