# Reference implementations

Open-source databases we study when designing an issue. They are shallow clones in `refs/`
(gitignored), fetched or updated with:

```bash
./scripts/fetch-refs.py
```

**Study, don't copy.** RizzDB has no license yet. Read these for ideas and for failure modes we
need to handle. Do not paste their code. If a design is adapted closely, cite the source file in
the spec or ADR.

## What to read, by RizzDB topic

| Topic (ADR / phase) | Where to look |
| --- | --- |
| WAL record framing, torn tails, checksums (ADR-0002, phase 1) | `leveldb/doc/log_format.md`, `leveldb/db/log_reader.cc`; `sqlite/src/wal.c` (frame checksums, salt values, recovery); `postgres/src/backend/access/transam/xlog.c` |
| Versioned manifests, file lifecycle, orphan cleanup (ADR-0012) | `leveldb/doc/impl.md` (MANIFEST/CURRENT), `leveldb/db/version_set.cc`, `leveldb/db/db_impl.cc` (`RemoveObsoleteFiles`); `tigerbeetle/src/vsr/superblock.zig` (redundant superblock copies) |
| Checkpoints (ADR-0002, ADR-0012) | `duckdb/src/storage/checkpoint_manager.cpp`, `duckdb/src/storage/write_ahead_log.cpp`; `postgres/src/backend/access/transam/README` |
| MVCC visibility and snapshots (ADR-0003, ADR-0005, ADR-0006) | `toydb/src/storage/mvcc.rs` (small, well-commented MVCC over a KV store); `postgres/src/backend/access/heap/heapam_visibility.c`, `postgres/src/backend/utils/time/snapmgr.c` |
| Version GC and pruning (ADR-0006) | `postgres/src/backend/access/heap/pruneheap.c` (horizon-based pruning); `duckdb/src/transaction/duck_transaction_manager.cpp` (cleanup of old versions) |
| Conflicts, SI anomalies, later SSI (ADR-0005) | `postgres/src/backend/access/heap/README.tuplock`; `postgres/src/backend/storage/lmgr/README-SSI` (for the serializable milestone) |
| Column storage with MVCC and updates (ADR-0007, phase 4) | `duckdb/src/storage/table/row_group.cpp`, `row_version_manager.cpp`, `update_segment.cpp`, `column_data.cpp` |
| Column encodings and zone maps (ADR-0007) | `duckdb/src/storage/compression/` (RLE, bit-packing, dictionary); `postgres/src/backend/access/brin/README` (block range summaries) |
| Bitmap index (ADR-0008, phase 5) | `roaring-rs/roaring/src/treemap/` |
| Batches, operators, aggregation (ADR-0009, phase 6) | `datafusion/datafusion/physical-plan/src/aggregates/`; `datafusion/datafusion/catalog/src/table.rs` (scan/pushdown contract); `toydb/src/sql/execution/` (simple executor) |
| Access-path selection and optimizer (phase 6, later) | `datafusion/datafusion/physical-optimizer/` |
| SQL test corpus (M7, later) | `datafusion/datafusion/sqllogictest/`; SQLite's `test/` directory |
| Deterministic simulation and fault injection (ADR-0011) | `tigerbeetle/docs/internals/vopr.md`, `testing.md`, `tigerbeetle/src/vopr.zig`, `tigerbeetle/src/testing/storage.zig` (simulated faulty disk); `sqlite/src/test_vfs.c` (fault-injecting VFS) |
| Rust storage engine structure, crash safety (ADR-0001, P1 paged store) | `redb/docs/design.md`, `redb/src/tree_store/`; `sqlite/src/pager.c` |
| Columnar replica of a row store, delta + stable layers (ADR-0007, Phase 7c) | `tiflash/dbms/src/Storages/DeltaMerge/` (`Segment.cpp`, `Delta/`, `DeltaIndex/`, `DMVersionFilterBlockInputStream.cpp`); `tiflash/docs/design/2022-12-08-support-MVCC-bitmap-filter.md`, `2023-08-31-reduce-wait-index-in-random-write.md` |
| Fresh-snapshot coverage, waiting for a replica to catch up (F5) | `tiflash/dbms/src/Storages/KVStore/Read/LearnerRead.h`, `LearnerReadWorker.h`; `tiflash/docs/design/2023-02-21-tiflash-supports-stale-read.md` |
| Per-segment background maintenance (F4) | `tiflash/dbms/src/Storages/DeltaMerge/DeltaMergeStore_InternalBg.cpp`, `DeltaMergeStore_InternalSegment.cpp` |
| Distributed MVCC, Percolator 2PC, timestamps (M8) | `tikv/src/storage/txn/actions/` (`prewrite.rs`, `commit.rs`, `check_txn_status.rs`), `tikv/components/txn_types/src/`, `tikv/components/concurrency_manager/src/`; `tiflash/docs/design/0000-00-00-architecture-of-distributed-storage-and-transaction.md` |
| Distributed version GC with a safe point (ADR-0006, M8) | `tikv/src/server/gc_worker/` (`gc_manager.rs`, `compaction_filter.rs`) |
| LSM operation: open-file bound, write stalls, compaction picking (ADR-0014, ADR-0037) | `rocksdb/db/table_cache.cc`, `rocksdb/db/column_family.cc` (`RecalculateWriteStallConditions`), `rocksdb/db/compaction/compaction_picker_level.cc` |
| SQL parsing, test corpus runner, wire protocol (P4) | `sqlparser-rs/src/parser/`, `sqllogictest-rs/sqllogictest/src/`, `pgwire/src/api/` |
| Vectorized `PREWHERE`/lazy reads and `GROUP BY` hash tables (`Q2`) | `clickhouse/src/Storages/MergeTree/MergeTreeRangeReader.cpp`, `clickhouse/src/Interpreters/Aggregator.cpp`, `clickhouse/src/Common/HashTable/TwoLevelHashTable.h` |
| Event, bitmap and cohort analytics (`E1`) | `clickhouse/src/AggregateFunctions/AggregateFunctionGroupBitmap.cpp`, `AggregateFunctionGroupBitmapData.h`, `AggregateFunctionRetention.cpp`, `AggregateFunctionWindowFunnel.cpp` |
| Partition pruning and skipping indexes (`P1`, `X1`) | `clickhouse/src/Storages/MergeTree/PartitionPruner.cpp`, `MergeTreeIndexMinMax.cpp`, `MergeTreeIndexBloomFilter.cpp`, `MergeTreeIndexBloomFilterText.cpp` |
| Overall architecture of a small Rust SQL database | `toydb/docs/architecture.md`, `toydb/docs/architecture/` |

## Repositories

| Name | Upstream | Language | License | Why |
| --- | --- | --- | --- | --- |
| postgres | github.com/postgres/postgres | C | PostgreSQL | MVCC, WAL, pruning, SSI; the semantic target for SQL behavior |
| sqlite | github.com/sqlite/sqlite | C | Public domain | WAL mode, pager, VFS abstraction and fault-injection testing |
| datafusion | github.com/apache/datafusion | Rust | Apache-2.0 | Vectorized operators, planner, table provider contract (ADR-0009 evaluation) |
| duckdb | github.com/duckdb/duckdb | C++ | MIT | Closest analogue: columnar storage with MVCC and updates |
| leveldb | github.com/google/leveldb | C++ | BSD-3-Clause | Small, clear log format and versioned manifest |
| toydb | github.com/erikgrinaker/toydb | Rust | Apache-2.0 | Educational Rust SQL database with MVCC; readable end to end |
| redb | github.com/cberner/redb | Rust | MIT / Apache-2.0 | Rust embedded store, crash-safe commits, design doc |
| tigerbeetle | github.com/tigerbeetle/tigerbeetle | Zig | Apache-2.0 | Deterministic simulation (VOPR), storage fault model |
| roaring-rs | github.com/RoaringBitmap/roaring-rs | Rust | MIT / Apache-2.0 | The bitmap library planned for ADR-0008 |
| tikv | github.com/tikv/tikv | Rust | Apache-2.0 | Distributed transactional KV under TiDB: Percolator transactions, Raft, GC safe point (M8) |
| tiflash | github.com/pingcap/tiflash | C++ | Apache-2.0 | TiDB's columnar replica: delta merge over a row store's change stream, learner reads; the closest analogue to RizzDB's hybrid bet |
| rocksdb | github.com/facebook/rocksdb | C++ | Apache-2.0 / GPL-2.0 | The reference LSM: table cache and open-file bound, write stalls and slowdown, compaction picking, block format |
| arrow-rs | github.com/apache/arrow-rs | Rust | Apache-2.0 | Arrow arrays, validity bitmaps and compute kernels (ADR-0009, P4 batches) |
| sqlparser-rs | github.com/apache/datafusion-sqlparser-rs | Rust | Apache-2.0 | SQL parser and AST used by DataFusion (P4 SQL frontend) |
| sqllogictest-rs | github.com/risinglightdb/sqllogictest-rs | Rust | MIT / Apache-2.0 | `sqllogictest` runner and file format (P4 SQL corpus) |
| pgwire | github.com/sunng87/pgwire | Rust | MIT / Apache-2.0 | PostgreSQL wire protocol in Rust (P4 server) |
| clickhouse | github.com/ClickHouse/ClickHouse | C++ | Apache-2.0 | Vectorized execution (`PREWHERE`, two-level `GROUP BY` hash tables), bitmap/cohort/funnel analytics (`E1`), MergeTree partition pruning and skipping indexes (`P1`, `X1`); sparse checkout (`src`, `base`, `programs`) |

Candidates for later, not cloned yet: FoundationDB (simulation testing at scale), CockroachDB
and Pebble (distributed MVCC, a Go LSM; M8), Lance (versioned columnar format).

In cloud sessions the environment's setup script runs `scripts/fetch-refs.py`, so `refs/` is
present when a session starts (P2 decision log row 68). Until then P2's specs cited several of
these from memory; a citation is checked against `refs/` before it goes into a spec.
