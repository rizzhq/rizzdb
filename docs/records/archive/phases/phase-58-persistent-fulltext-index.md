# Phase 58 — Engine-Managed Persistent Full-Text Search Index (`CREATE FULLTEXT INDEX`) (ISS-0030)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0030
- **Goal:** Promote `FtsIndex` from an application-managed in-memory structure to a first-class, engine-managed, durable secondary index in RizzDB: SQL DDL (`CREATE FULLTEXT INDEX ... ON table (col1, ...)` / `USING FULLTEXT`), automatic maintenance on `INSERT`/`UPDATE`/`DELETE`, CRC32C-checked binary `.fts` file persistence on `checkpoint()`/`close()`, instant cold-start loading (< 1 s even for 1M products), automatic crash-recovery rebuild fallback, and `Database::fts_search(...)` with MVCC-consistent batched `RowId` fetches.

## Scope

1. **`rizzdb-core` (`schema.rs`) & `rizzdb-log` (`codec.rs`, `meta.rs`):**
   - Added `IndexKind::Fulltext { columns: Vec<ColumnId> }` (tag `3` in `codec.rs`), `IndexDef::is_fulltext()`, `IndexDef::fulltext_columns()`, and `DataType::Text` column validation.
   - Filtered `Meta::bitmap_indexes()` and `rizzdb-query` `bitmap_scan` by `!bitmap_positions().is_empty()` so fulltext indexes are cleanly isolated from bitmap paths.
2. **`rizzdb-index` (`fts.rs`):**
   - Added `FtsIndex::encode_with_ts(persisted_ts)` and `FtsIndex::decode_with_ts(file, bytes)` (`RZFTS001` format v1 with native roaring serialization and trailing `crc32c` checksum) + roundtrip & bit-flip/truncation unit tests.
3. **`rizzdb-txn` (`fts.rs`, `lib.rs`, `open.rs`, `ddl.rs`, `checkpoint_capture.rs`):**
   - Implemented `FtsStore`, `Engine::create_fulltext_index`, automatic commit apply (`INSERT`/`UPDATE`/`PATCH`/`DELETE`), atomic VFS persistence (`fts-{id:08}.fts` via temp + sync + rename) on create/`checkpoint()`/`close()`, `DROP INDEX` cleanup, `Engine::open()` O(1) fast-path load (with automatic rebuild on missing/stale/corrupt `.fts`), and `Engine::fts_search` / `Engine::fts_stats` with batched MVCC `multi_get`.
4. **`rizzdb-query` (`sql/parser.rs`, `sql/mod.rs`) & `rizzdb` facade (`lib.rs`):**
   - Parsed `CREATE FULLTEXT INDEX name ON table (cols)` and `CREATE INDEX name ON table USING FULLTEXT (cols)`.
   - Exposed `FtsRows`, `FtsStats`, `Database::fts_search`, and `Database::fts_stats`.
5. **`rizzdb-demo-shop` (`seed.rs`, `shop.rs`):**
   - Declared `CREATE FULLTEXT INDEX idx_products_fts ON products (name, brand, color, attr_s1, attr_s2, attr_s3, attr_s4, attr_s5, attr_s6)` in `seed.rs`.
   - Removed all manual `FtsIndex` construction and `RwLock<FtsIndex>` from `shop.rs`; `ShopApp` queries `self.db.fts_search("idx_products_fts", ...)` directly.

## Outcome (Measured on 1,000,000 Products, `--release`)

| Metric | Before Phase 58 (manual rebuild) | After Phase 58 (persisted `.fts`) |
| --- | --- | --- |
| Cold startup (`1,000,000` products) | `31.48 s` | **`0.86 s` (36.6× faster!)** |
| Cold-open `VmRSS` | `215.4 MiB` | **`141.6 MiB`** |
| Post-query `VmRSS` / `VmHWM` | `381.6 / 419.4 MiB` | **`163.4 / 166.2 MiB`** |
| Persisted `.fts` file size | — | `38 MiB` (`173 MiB` total DB) |
| `/api/suggest?q=wifi` (1M) | `4.0 ms` | **`4.4 ms`** |

- Verified with `fts_binary_roundtrip_and_corruption_detection` (`rizzdb-index`), `phase58_persistent_fulltext_index_ddl_dml_reopen_and_crash_rebuild` (`rizzdb`), and `rizzdb-demo-shop` end-to-end HTTP tests.


## Amendment (2026-12-02, Phase 63)

The `.fts` format is version 2: terms are stemmed (plural stemmer in `tokenize`). A version 1
file no longer decodes, so the index is rebuilt from its table on open
([Phase 63](phase-63-full-text-facets-and-stemming.md)).
