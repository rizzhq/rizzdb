---
id: ISS-mf8b
title: "Fix Round 2 P0s in txn ordered-index pre-images, unique-index snapshot readiness, and COPY parser/framing"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-mf8b — Fix Round 2 P0s in txn ordered-index pre-images, unique-index snapshot readiness, and COPY parser/framing

## Goal

Fix all confirmed Round 2 Red-Team P0 and security/robustness findings across `rizzdb-txn`, `rizzdb-lsm`, and `rizzdb-server`:
1. `Txn::create_index_def` left pre-images uncaptured for existing ordered indexes when a row had already been updated on non-indexed columns (`skip_index`) before staging a new index, causing subsequent `DELETE`/`UPDATE` to omit `OldEntry` tombstones and permanently diverge ordered indexes.
2. Online unique index backfills stamped entries at `T0` from snapshot `S > T0`, and staged `CREATE UNIQUE INDEX` assigned virtual `IndexId`s that could collide with concurrently committed indexes on shared `Arc<Table>` — probing `authority.reader.index_probe` via live `index_complete` leaked future rows across MVCC snapshots or probed another transaction's index.
3. `ValueChunk::structural` for `JsonShredded` recursed into residual bytes before checking that the residual encoding byte is not `Encoding::JsonShredded`.
4. `CopySqlParser` sliced UTF-8 strings at byte offsets without char-boundary checks (`try_kw` and `parse_string`), panicking on multi-byte UTF-8 input; `CopyRecordParser` ignored backslash escapes when splitting TEXT delimiters, kept dangling backslashes, permitted `DELIMITER '\'` in TEXT mode, and entered `in_quotes` on unquoted embedded quotes in CSV mode (silently merging rows).
5. `handle_describe` ignored `pgwire_write` errors, `write_copy_in_response` used `.expect(...)` on `u16` length conversion, and `AuthConfig`/`TlsConfig` derived `Debug` exposing secrets.

## Outcome

- `crates/rizzdb-txn/src/txn/ddl.rs`: When `Txn::create_index_def` backfills buffered writes for a newly staged ordered index and `!self.indexes.has_old(table, *rid)`, capture `old_entries` for all existing ordered indexes on `table` as well so `has_old(table, rid)` always guarantees complete pre-images.
- `crates/rizzdb-txn/src/{table.rs, lsm.rs, lsm/apply.rs, build.rs, testing.rs, txn/read.rs, txn/write.rs, txn/mod.rs}`: Replaced boolean `index_complete` probing with `ApplySink::index_complete_since(IndexId) -> Option<Timestamp>` / `set_index_complete_at(IndexId, Timestamp)` recording the exact `Phase::Flag` timestamp `F` (`Timestamp::ZERO` for synchronously built/ready indexes). Gated `index_probe` in `row_id_by_unique_index`, `assert_unique_index_exists`, and `index_check_with` on `!self.is_staged_index(ix.id) && index_complete_since(ix.id).is_some_and(|since| read_ts >= since)` (falling back to snapshot scan on reads and preserving ADR-0030 decision 4 `SchemaChanged` on writes), and gated `ready_unique_indexes_of` on snapshot catalog `index_ready`.
- `crates/rizzdb-lsm/src/encoding/mod.rs`: Rejected `Encoding::JsonShredded` residual tag before recursing into `ValueChunk::structural`.
- `crates/rizzdb-server/src/{copy.rs, protocol.rs, wire.rs, lib.rs}`: Fixed UTF-8 byte/char slicing in `CopySqlParser`, implemented backslash-aware TEXT delimiter splitting + trailing-backslash and `DELIMITER '\'` rejection, added `csv_at_field_start` state to reject unquoted embedded quotes in CSV framing, propagated `handle_describe` write errors, replaced `write_copy_in_response` `.expect` with `io::Error`, and added secret-redacting `Debug` impls for `AuthConfig` and `TlsConfig`.
- Verified with targeted regression tests across all 3 crates, `scripts/check-closeout.py --pre-push`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
