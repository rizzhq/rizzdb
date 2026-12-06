---
id: ISS-0098
title: "A point read of a row whose block is not in the cache costs about 30 us against SQLite's 2-4"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0091
created: 2026-12-04
closed: 2026-12-06
---

# ISS-0098 — A point read of a row whose block is not in the cache costs about 30 us against SQLite's 2-4

## Goal

- With the files in memory, a row by primary key that the caches have not seen costs
  RizzDB 0.03-0.04 ms; ten such rows by an `IN` list 0.28 ms (row-primary) and 0.33 ms
  (column-primary, two columns) against SQLite's 0.035 ms for the ten (engine comparison,
  serving class, the session, 2026-12-04, each repeat other keys). A key read again costs
  0.004 ms. SQLite walks its B-tree to the cell and decodes it; where RizzDB's time goes
  (finding the run and group, checking and decoding the whole block or chunk, filling the
  block and row caches) is not measured.
- The class: serving reads of keys spread over a table larger than the caches.
- When closed: the read is profiled (the query profile, then `perf`) next to SQLite on the
  comparison's data and on a table of other shape, the issue records where the time goes,
  and the general costs are removed or filed. Related: ISS-0082, ISS-0093.

## Outcome

Profiled uncached serving point and batch reads with `QueryProfile` (`RIZZDB_SQLBENCH_PROFILE=1`,
`perf` unavailable in this container) next to SQLite on two 1M-row tables in `/dev/shm`: the
comparison's 16-column `facts` table and a narrow 3-column table (`id BIGINT PRIMARY KEY, grp
BIGINT NOT NULL, val DOUBLE NOT NULL`, indexed on `grp`).

### Where the time goes

1. **Block decode and allocation per uncached 4 KiB entries block (~8–10 µs CPU + ~2.8 µs `pread`):**
   Before this change, decoding a `Tree::Keys` block allocated 7–9 heap buffers (under-sizing
   `keys` at `count * 8` and materializing 150 × 32-byte `Option<RunValue>` slots), charging
   ~11.5 KiB in `BlockCache` for a 4 KiB block; decoding a `Tree::Rows` lazy block allocated 6
   buffers and eagerly allocated a `OnceLock` cell per row even when only projected columns were
   read. Remaining ~8–10 µs/block is structural: CRC-32C over the 4 KiB block, validating entry
   order and row framing across all entries in the block, and inserting into the sharded
   `BlockCache`.
2. **Row-primary multi-point columnar projection (`indexed equality, aggregate`):**
   `multi_point_read_columns` fell back to `multi_point_read_projected` for format-1 entries runs,
   materializing `Vec<Option<Value>>` + `sparse_row` + `Row` (`Arc<[Value]>`) per hit and then
   copying every row again in `Txn::get_many_columns` even for read-only transactions.
3. **Key-list lookups (`ten rows by key list`):**
   `Txn::get_many_by_pk_projected` resolved key owners one key at a time (`TableReader::key_owner`)
   instead of batching the `Tree::Keys` lookup, and `Scan::RowPoints` unpacked the columnar `Batch`
   into `Vec<(RowId, Vec<Value>)>` only to re-pack it into a `Batch`.
4. **Structural difference vs SQLite on uncached multi-key reads:**
   SQLite stores `INTEGER PRIMARY KEY` (`rowid`) inline in one B-tree (10 leaf pages for 10 keys)
   with no block checksum and no whole-page validation. RizzDB separates `Tree::Keys` (`PK -> RowId`)
   and `Tree::Rows` (`RowId -> Row`, ADR-0024/ADR-0025), touching 2 blocks per key on row-primary
   tables (20 × 4 KiB blocks for 10 keys) and validating every block on cache miss; on
   column-primary tables, uncached full-row point reads validate whole 65,536-row chunks on cache
   insert (ADR-0034: 2.71 ms on 16-col `facts`, 0.83 ms on 3-col `narrow`; cached point reads take
   0.018 ms).

### Changes

- **Compact zero-copy entries blocks (`crates/rizzdb-lsm/src/run/block.rs`, `cursor.rs`, `fetch.rs`):**
  `Values::RawKeys` keeps owned `Tree::Keys`/`Tree::Index` block bytes zero-copy with one `Box<[u32]>`
  offset table, reading owners in place via `Block::build_row` and allocating `cells` lazily only
  if `Block::value` borrows `&RunValue` (>2× smaller cache charge per block). `Values::LazyEntries`
  likewise keeps owned `Tree::Rows` block bytes zero-copy with one `Box<[u32]>` offset table and
  lazy `cells` allocation.
- **Batched key owners, read-ahead hints, and direct `Batch` reads (`table.rs`, `lsm/read.rs`,
  `txn.rs`, `reader.rs`, `exec.rs`):**
  Added `TableReader::key_owners` (implemented on `LsmAuthority` as one root load + `RowCache`
  check + deduplicated `multi_point_read`), `RunHandle::will_need_block` hints for multi-block
  batched reads, read-only zero-copy fast path in `Txn::get_many_columns`, and
  `Txn::get_many_by_pk_batch` wired directly to `Scan::RowPoints`.
- **Direct columnar projection for format-1 runs (`fetch.rs`, `version.rs`, `iter.rs`):**
  Added `RunHandle::get_sorted_entries_columns` / `Levels::get_sorted_entries_columns`, wiring
  format-1 `multi_point_read_columns` to append projected columns directly via `Block::append_columns`
  with zero intermediate `Row` allocations.

### Measurements (1M rows, `/dev/shm`, median ms, all digests identical)

Comparison `facts` table (16 columns):

| query | row before | row after | col before | col after | sqlite |
| --- | ---: | ---: | ---: | ---: | ---: |
| `row by primary key` | 0.059 | 0.057 | 2.649 | 2.707 | 0.065 |
| `three columns by primary key` | 0.017 | 0.017 | 0.018 | 0.018 | 0.033 |
| `indexed range, limit 50` | 0.204 | 0.168 | 0.364 | 0.310 | 0.134 |
| `ten rows by key list` | 0.344 | 0.319 | 0.206 | 0.194 | 0.086 |
| `indexed equality, aggregate` | 45.319 | **9.194** (4.93×) | 0.720 | 0.712 | 2.819 |

Narrow 3-column table (`id`, `grp`, `val`, 1M rows):

| query | rizzdb-row | rizzdb-column | sqlite |
| --- | ---: | ---: | ---: |
| `row by pk` | 0.039 | 0.834 | 0.034 |
| `10 rows by pk list` | 0.344 | 0.184 | 0.088 |
| `indexed eq aggregate` | 6.903 | 0.578 | 2.633 |

