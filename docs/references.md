# Reference implementations

Open-source databases we study when designing an issue or milestone. They are shallow clones in
`refs/` (gitignored), fetched or updated with:

```bash
./scripts/fetch-refs.py                 # clone or update every reference repo
./scripts/fetch-refs.py cockroach pgbouncer  # update only selected repo(s)
```

**Study, don't copy.** Read these for ideas, invariants, and failure modes we need to handle. Do
not paste their code; if a design is adapted closely, cite the verified source file in the spec or
ADR.

## How to study references

Run this workflow before activating a milestone, planning a rewrite, or designing any non-trivial
subsystem:

1. **Map & sync:** find relevant repositories below and refresh them with
   `./scripts/fetch-refs.py [name ...]`. If the domain lacks a strong clone or a monorepo's sparse
   checkout omits the relevant directory, add it to [`scripts/fetch-refs.py`](../scripts/fetch-refs.py)
   first and fetch it.
2. **Compare 2–4 references in parallel:** for multi-area work, split by architectural domain
   (one read-only `research` subagent per area) and inspect multiple engines side by side so we
   catch where mature databases disagree and why.
3. **Stress-test against RizzDB:** compare our proposed design against the reference code for edge
   cases, concurrency/crash/OOM failure modes, and RizzDB constraints (`ADR-0011` deterministic
   seams, `ADR-0050` minimal deps, `unsafe_code = "deny"`).
4. **Verdict + verified paths:** produce an explicit `Confirmed` / `Refine` / `Rethink` verdict
   for each area with file paths and symbols verified directly in `refs/` (never cite from memory).
5. **Persist the map:** fold refinements into the milestone/issue spec or ADR, and append newly
   verified `Topic → Where to look` rows below so future sessions do not re-search from scratch.

## What to read, by RizzDB topic

| Topic (ADR / phase) | Where to look |
| --- | --- |
| WAL record framing, torn tails, checksums ([ADR-0002](adr/0002-logical-only-wal.md), phase 1) | `leveldb/doc/log_format.md`, `leveldb/db/log_reader.cc`; `sqlite/src/wal.c` (frame checksums, salt values, recovery); `postgres/src/backend/access/transam/xlog.c` |
| Versioned manifests, file lifecycle, orphan cleanup ([ADR-0012](adr/0012-catalog-ddl-and-manifest.md)) | `leveldb/doc/impl.md` (MANIFEST/CURRENT), `leveldb/db/version_set.cc`, `leveldb/db/db_impl.cc` (`RemoveObsoleteFiles`); `tigerbeetle/src/vsr/superblock.zig` (redundant superblock copies) |
| Checkpoints ([ADR-0002](adr/0002-logical-only-wal.md), [ADR-0012](adr/0012-catalog-ddl-and-manifest.md)) | `duckdb/src/storage/checkpoint_manager.cpp`, `duckdb/src/storage/write_ahead_log.cpp`; `postgres/src/backend/access/transam/README` |
| MVCC visibility and snapshots ([ADR-0003](adr/0003-single-commit-sequencer.md), [ADR-0005](adr/0005-snapshot-isolation-first-committer-wins.md), [ADR-0006](adr/0006-snapshot-registry-and-gc-horizon.md)) | `toydb/src/storage/mvcc.rs` (small, well-commented MVCC over a KV store); `postgres/src/backend/access/heap/heapam_visibility.c`, `postgres/src/backend/utils/time/snapmgr.c` |
| Version GC and pruning ([ADR-0006](adr/0006-snapshot-registry-and-gc-horizon.md)) | `postgres/src/backend/access/heap/pruneheap.c` (horizon-based pruning); `duckdb/src/transaction/duck_transaction_manager.cpp` (cleanup of old versions) |
| Conflicts, SI anomalies, later SSI ([ADR-0005](adr/0005-snapshot-isolation-first-committer-wins.md)) | `postgres/src/backend/access/heap/README.tuplock`; `postgres/src/backend/storage/lmgr/README-SSI` (for the serializable milestone) |
| Column storage with MVCC and updates ([ADR-0007](adr/0007-column-segments-with-delta-merge.md), phase 4) | `duckdb/src/storage/table/row_group.cpp`, `row_version_manager.cpp`, `update_segment.cpp`, `column_data.cpp` |
| Column encodings and zone maps ([ADR-0007](adr/0007-column-segments-with-delta-merge.md)) | `duckdb/src/storage/compression/` (RLE, bit-packing, dictionary); `postgres/src/backend/access/brin/README` (block range summaries) |
| Bitmap index ([ADR-0008](adr/0008-bitmap-index-candidate-superset.md), phase 5) | `roaring-rs/roaring/src/treemap/` |
| Batches, operators, aggregation ([ADR-0009](adr/0009-own-batch-type-arrow-later.md), phase 6) | `datafusion/datafusion/physical-plan/src/aggregates/`; `datafusion/datafusion/catalog/src/table.rs` (scan/pushdown contract); `toydb/src/sql/execution/` (simple executor) |
| Access-path selection and optimizer (phase 6, later) | `datafusion/datafusion/physical-optimizer/` |
| SQL test corpus (M7, later) | `datafusion/datafusion/sqllogictest/`; SQLite's `test/` directory |
| Deterministic simulation and fault injection ([ADR-0011](adr/0011-deterministic-io-and-simulation.md)) | `tigerbeetle/docs/internals/vopr.md`, `testing.md`, `tigerbeetle/src/vopr.zig`, `tigerbeetle/src/testing/storage.zig` (simulated faulty disk); `sqlite/src/test_vfs.c` (fault-injecting VFS) |
| Rust storage engine structure, crash safety ([ADR-0001](adr/0001-in-memory-authoritative-row-store.md), P1 paged store) | `redb/docs/design.md`, `redb/src/tree_store/`; `sqlite/src/pager.c` |
| Columnar replica of a row store, delta + stable layers ([ADR-0007](adr/0007-column-segments-with-delta-merge.md), Phase 7c) | `tiflash/dbms/src/Storages/DeltaMerge/` (`Segment.cpp`, `Delta/`, `DeltaIndex/`, `DMVersionFilterBlockInputStream.cpp`); `tiflash/docs/design/2022-12-08-support-MVCC-bitmap-filter.md`, `2023-08-31-reduce-wait-index-in-random-write.md` |
| Fresh-snapshot coverage, waiting for a replica to catch up (F5) | `tiflash/dbms/src/Storages/KVStore/Read/LearnerRead.h`, `LearnerReadWorker.h`; `tiflash/docs/design/2023-02-21-tiflash-supports-stale-read.md` |
| Per-segment background maintenance (F4) | `tiflash/dbms/src/Storages/DeltaMerge/DeltaMergeStore_InternalBg.cpp`, `DeltaMergeStore_InternalSegment.cpp` |
| Distributed MVCC, Percolator 2PC, timestamps (M8) | `tikv/src/storage/txn/actions/` (`prewrite.rs`, `commit.rs`, `check_txn_status.rs`), `tikv/components/txn_types/src/`, `tikv/components/concurrency_manager/src/`; `tiflash/docs/design/0000-00-00-architecture-of-distributed-storage-and-transaction.md` |
| Distributed version GC with a safe point ([ADR-0006](adr/0006-snapshot-registry-and-gc-horizon.md), M8) | `tikv/src/server/gc_worker/` (`gc_manager.rs`, `compaction_filter.rs`) |
| LSM operation: open-file bound, write stalls, compaction picking ([ADR-0014](adr/0014-lsm-row-store.md), [ADR-0037](adr/0037-change-driven-storage-policy.md)) | `rocksdb/db/table_cache.cc`, `rocksdb/db/column_family.cc` (`RecalculateWriteStallConditions`), `rocksdb/db/compaction/compaction_picker_level.cc` |
| SQL parsing, test corpus runner, wire protocol (P4) | `sqlparser-rs/src/parser/`, `sqllogictest-rs/sqllogictest/src/`, `pgwire/src/api/` |
| Vectorized `PREWHERE`/lazy reads and `GROUP BY` hash tables (`Q2`) | `clickhouse/src/Storages/MergeTree/MergeTreeRangeReader.cpp`, `clickhouse/src/Interpreters/Aggregator.cpp`, `clickhouse/src/Common/HashTable/TwoLevelHashTable.h` |
| Event, bitmap and cohort analytics (`E1`) | `clickhouse/src/AggregateFunctions/AggregateFunctionGroupBitmap.cpp`, `AggregateFunctionGroupBitmapData.h`, `AggregateFunctionRetention.cpp`, `AggregateFunctionWindowFunnel.cpp` |
| Partition pruning and skipping indexes (`P1`, `X1`) | `clickhouse/src/Storages/MergeTree/PartitionPruner.cpp`, `MergeTreeIndexMinMax.cpp`, `MergeTreeIndexBloomFilter.cpp`, `MergeTreeIndexBloomFilterText.cpp` |
| Full-text search: Block-Max WAND, BM25, SIMD postings, FST | `tantivy/src/query/bm25.rs`, `tantivy/src/query/boolean_query/block_wand_union.rs`, `tantivy/src/query/boolean_query/block_wand_intersection.rs`, `tantivy/src/postings/skip.rs`, `tantivy/src/postings/block_segment_postings.rs`; `lucene/lucene/core/src/java/org/apache/lucene/search/WANDScorer.java`, `similarities/BM25Similarity.java`, `util/bkd/BKDReader.java` |
| Typo-tolerant e-shop search and roaring-bitmap faceted filtering | `meilisearch/crates/milli/src/search/facet/facet_distribution.rs`, `facet_range_search.rs`, `meilisearch/crates/milli/src/search/fst_utils.rs` |
| Clustered B-tree OLTP, buffer pool LRU, redo group commit, range/skip-scan optimizer | `mysql/storage/innobase/buf/buf0lru.cc`, `mysql/storage/innobase/log/log0write.cc`; `mysql/sql/range_optimizer/range_optimizer.cc`, `index_skip_scan.cc`, `group_index_skip_scan.cc`, `index_merge.cc` |
| Fast random-access string compression for columnar scans | `fsst/fsst.h`, `fsst/fsst.cpp`, `fsst/fsst12.h` |
| Time-series / OTel merge-tree storage and delta/zstd encodings | `victoriametrics/lib/mergeset/block_stream_writer.go`, `block_stream_reader.go`, `encoding.go`; `victoriametrics/lib/encoding/nearest_delta2.go`, `int.go`, `float.go` |
| Read-your-writes unified overlay & conflict/fallback guards | `foundationdb/fdbclient/include/fdbclient/ReadYourWrites.h`, `fdbclient/ReadYourWrites.cpp` (`RYWImpl::read`), `fdbclient/RYWIterator.{h,cpp}`, `fdbclient/WriteMap.h`; `pebble/db.go` (`Reader`), `pebble/get.go` (`getInternal`), `pebble/batch.go` (`SeqNumBatchBit`), `pebble/merging_iter.go` |
| Metamorphic multi-config testing, crash-clone & delta reduction | `pebble/metamorphic/meta.go` (`RunAndCompare`), `metamorphic/options.go`, `metamorphic/test.go` (`restartDB`), `metamorphic/history.go`, `metamorphic/retryable.go`, `metamorphic/simplify.go`, `pebble/internal/metamorphic/reduce_test.go`; `pebble/vfs/mem_fs.go` (`CrashClone`), `pebble/vfs/errorfs/errorfs.go` |
| File lifecycle (`live`/`zombie`/`obsolete`), manifest pinning, recovery & shutdown barriers | `pebble/obsolete_files.go` (`disableFileDeletions`, `deleteObsoleteFiles`), `pebble/version_set.go` (`logAndApply`, `addObsoleteLocked`), `pebble/read_state.go`, `pebble/checkpoint.go`, `pebble/recovery.go`, `pebble/open.go`, `pebble/level_checker.go`, `pebble/db.go` (`DB.Close`); `foundationdb/design/recovery-internals.md` |
| Deterministic `BUGGIFY`, randomized knobs, fault hooks & coverage probes | `foundationdb/flow/include/flow/Buggify.h`, `flow/Knobs.cpp`, `flow/include/flow/FaultInjection.h`, `flow/include/flow/SimBugInjector.h`, `flow/include/flow/CodeProbe.h`, `flow/CodeProbe.cpp` |
| Hostile `pgwire` framing, binary `NUMERIC`/array codecs & extended-query DDL validation | `cockroach/pkg/sql/pgwire/pgwirebase/encoding.go` (`ReadBuffer`, `DecodeDatum`, `decodeBinaryArray`, `validateStringBytes`), `cockroach/pkg/sql/pgwire/types.go` (`writeBinaryDecimal`), `cockroach/pkg/sql/pgwire/encoding_test.go`, `cockroach/pkg/sql/conn_executor_prepare.go` (`execBind`), `cockroach/pkg/sql/pgwire/testdata/pgtest/prepared_stmt_invalidation` |
| Engine-scoped query/plan caching & dependency invalidation | `cockroach/pkg/sql/querycache/query_cache.go`, `cockroach/pkg/sql/plan_opt.go`, `cockroach/pkg/sql/opt/memo/memo.go` (`Memo.IsStale`), `cockroach/pkg/sql/opt/metadata.go` (`CheckDependencies`), `cockroach/pkg/sql/opt/cat/catalog.go` (`DependencyDigest`) |
| Transactional catalog, schema-first `search_path`, canonical views & `GENERATED ALWAYS` | `cockroach/pkg/sql/catalog/resolver/resolver.go` (`ResolveExisting`, `ResolveTarget`), `cockroach/pkg/sql/catalog/descs/collection.go`, `uncommitted_descriptors.go`, `cockroach/pkg/sql/opt/optbuilder/create_view.go`, `util.go` (`resolveDataSource`), `insert.go`, `update.go` (`addUpdateCols`) |
| Cascades decorrelation (`EXISTS` + SRFs), volatility guards & typed array builtins | `cockroach/pkg/sql/opt/norm/rules/decorrelate.opt`, `scalar.opt` (`EliminateExists*`), `project_set.opt`, `join.opt`, `cockroach/pkg/sql/opt/props/volatility.go`, `cockroach/pkg/sql/opt/memo/logical_props_builder.go`, `cockroach/pkg/sql/sem/builtins/builtins.go` (`array_position`) |
| Automated SQL logic-bug oracles (TLP, NoREC, PQS, DQE) & query fuzzing | `sqlancer/src/sqlancer/common/oracle/NoRECOracle.java`, `TLPWhereOracle.java`, `DQEBase.java`; `sqlancer/src/sqlancer/postgres/PostgresOracleFactory.java`, `oracle/PostgresPivotedQuerySynthesisOracle.java`, `oracle/tlp/PostgresTLPAggregateOracle.java`, `gen/PostgresExpressionGenerator.java`, `gen/PostgresInsertGenerator.java`; `cockroach/pkg/internal/sqlsmith/tlp.go`, `scalar.go` (`makeExists`, `makeUseSequence`) |
| Native SQL arrays, inner-NULL ordering, order-preserving list keys & `int2vector` | `postgres/src/include/utils/array.h`, `postgres/src/backend/utils/adt/arrayfuncs.c` (`array_cmp`, `array_eq`, `hash_array`, `array_in`), `int.c` (`int2vectorin`), `oid.c` (`oidvectorin`), `numeric.c` (`cmp_numerics`, `hash_numeric`); `duckdb/src/common/vector_operations/comparison_operators.cpp` (`DistinctNullComparator`); `arrow-rs/arrow-row/src/list.rs` (`encode_one`), `variable.rs`, `lib.rs`; `cockroach/pkg/sql/sem/tree/parse_array.go`, `datum.go` (`DTimestampTZ`), `pkg/sql/rowenc/encoded_datum.go`, `index_encoding.go`, `pkg/util/encoding/decimal.go`, `encoding.go` |
| Unified FD file cache, singleflight reopen & generic segment lifecycle | `pebble/file_cache.go` (`FileCache`), `pebble/internal/genericcache/shard.go` (`findOrCreateValue`), `pebble/commit.go` (`commitPipeline.publish`); `rocksdb/db/table_cache.cc`, `db/blob/blob_file_cache.cc`, `cache/lru_cache.cc`; `tantivy/src/index/segment_reader.rs`, `src/plugin.rs` (`SegmentPlugin`), `src/indexer/segment_manager.rs`, `src/indexer/segment_updater.rs`, `src/reader/mod.rs` |
| CTE DAG/inlining, spilling `Window`/`SetOp`, RAII memory reservations & volatility | `postgres/src/backend/optimizer/plan/subselect.c` (`SS_process_ctes`), `executor/nodeCtescan.c`, `executor/nodeWindowAgg.c` (`tuplestore_trim`, `invtransfn`), `executor/nodeSetOp.c` (`setop_retrieve_sorted`), `optimizer/path/joinpath.c` (`get_memoize_path`); `duckdb/src/optimizer/cte_inlining.cpp`, `execution/operator/aggregate/physical_window.cpp`, `function/window/window_aggregate_function.cpp`, `execution/physical_plan/plan_set_operation.cpp`; `datafusion/datafusion/execution/src/memory_pool/mod.rs` (`MemoryReservation`), `pool.rs`, `drift.rs`; `cockroach/pkg/sql/opt/optbuilder/with.go`, `norm/with_funcs.go` |
| Drift-free sharded memory accounting & scalable deadlock detection | `duckdb/src/include/duckdb/storage/buffer/buffer_pool.hpp`, `src/storage/buffer/buffer_pool.cpp` (`MemoryUsageCounters` signed `int64_t` + `TOTAL_MEMORY_USAGE_INDEX`); `rocksdb/cache/clock_cache.cc`, `cache_reservation_manager.h`; `postgres/src/backend/storage/lmgr/deadlock.c`, `proc.c` (`deadlock_timeout`); `mysql/storage/innobase/lock/lock0wait.cc`; `tikv/src/server/lock_manager/deadlock.rs` (`DetectTable`); `cockroach/pkg/kv/kvserver/concurrency/lock_table.go`, `lock_table_waiter.go` |
| Transactional GUCs (`GucStack`), `SIGTERM` drain, `CancelRequest`, `SCRAM-PLUS` & streaming portals | `postgres/src/backend/utils/misc/guc.c` (`GucStack`, `push_old_value`, `AtEOXact_GUC`, `ReportChangedGUCOptions`), `utils/misc/README`, `libpq/auth-scram.c` (`mock_scram_secret`, channel binding), `tcop/pquery.c` (`PORTAL_ONE_SELECT`, `FillPortalStore`), `postmaster/postmaster.c`, `storage/ipc/latch.c`; `cockroach/pkg/sql/pgwire/server.go` (`WaitForSQLConnsToClose`, `drainImpl`), `pre_serve.go`, `conn.go`, `conn_executor_exec.go`; `pgwire/src/api/auth/sasl/scram.rs`, `api/portal.rs`; `pgbouncer/src/client.c`, `scram.c`, `sbuf.c`, `pooler.c`, `varcache.c` |
| Overall architecture of a small Rust SQL database | `toydb/docs/architecture.md`, `toydb/docs/architecture/` |

## Repositories

| Name | Upstream | Language | License | Why |
| --- | --- | --- | --- | --- |
| postgres | github.com/postgres/postgres | C | PostgreSQL | MVCC, WAL, pruning, SSI; the semantic target for SQL behavior |
| sqlite | github.com/sqlite/sqlite | C | Public domain | WAL mode, pager, VFS abstraction and fault-injection testing |
| datafusion | github.com/apache/datafusion | Rust | Apache-2.0 | Vectorized operators, planner, table provider contract ([ADR-0009](adr/0009-own-batch-type-arrow-later.md) evaluation) |
| duckdb | github.com/duckdb/duckdb | C++ | MIT | Closest analogue: columnar storage with MVCC and updates |
| leveldb | github.com/google/leveldb | C++ | BSD-3-Clause | Small, clear log format and versioned manifest |
| toydb | github.com/erikgrinaker/toydb | Rust | Apache-2.0 | Educational Rust SQL database with MVCC; readable end to end |
| redb | github.com/cberner/redb | Rust | MIT / Apache-2.0 | Rust embedded store, crash-safe commits, design doc |
| tigerbeetle | github.com/tigerbeetle/tigerbeetle | Zig | Apache-2.0 | Deterministic simulation (VOPR), storage fault model |
| roaring-rs | github.com/RoaringBitmap/roaring-rs | Rust | MIT / Apache-2.0 | The bitmap library planned for [ADR-0008](adr/0008-bitmap-index-candidate-superset.md) |
| tikv | github.com/tikv/tikv | Rust | Apache-2.0 | Distributed transactional KV under TiDB: Percolator transactions, Raft, GC safe point (M8) |
| tiflash | github.com/pingcap/tiflash | C++ | Apache-2.0 | TiDB's columnar replica: delta merge over a row store's change stream, learner reads; the closest analogue to RizzDB's hybrid bet |
| rocksdb | github.com/facebook/rocksdb | C++ | Apache-2.0 / GPL-2.0 | The reference LSM: table cache and open-file bound, write stalls and slowdown, compaction picking, block format |
| arrow-rs | github.com/apache/arrow-rs | Rust | Apache-2.0 | Arrow arrays, validity bitmaps and compute kernels ([ADR-0009](adr/0009-own-batch-type-arrow-later.md), P4 batches) |
| sqlparser-rs | github.com/apache/datafusion-sqlparser-rs | Rust | Apache-2.0 | SQL parser and AST used by DataFusion (P4 SQL frontend) |
| sqllogictest-rs | github.com/risinglightdb/sqllogictest-rs | Rust | MIT / Apache-2.0 | `sqllogictest` runner and file format (P4 SQL corpus) |
| pgwire | github.com/sunng87/pgwire | Rust | MIT / Apache-2.0 | PostgreSQL wire protocol in Rust (P4 server) |
| clickhouse | github.com/ClickHouse/ClickHouse | C++ | Apache-2.0 | Vectorized execution (`PREWHERE`, two-level `GROUP BY` hash tables), bitmap/cohort/funnel analytics (`E1`), MergeTree partition pruning and skipping indexes (`P1`, `X1`); sparse checkout (`src`, `base`, `programs`) |
| tantivy | github.com/quickwit-oss/tantivy | Rust | MIT | Rust full-text search engine: Block-Max WAND, BM25, SIMD bitpacked postings, FST term dictionary, columnar fast fields |
| meilisearch | github.com/meilisearch/meilisearch | Rust | MIT | E-shop typo-tolerant prefix search and roaring-bitmap faceted filtering (`milli`); sparse checkout (`crates/milli`, `crates/index-scheduler`) |
| mysql | github.com/mysql/mysql-server | C++ | GPL-2.0 | InnoDB buffer pool LRU, redo group commit, range/skip-scan/index-merge optimizer; sparse checkout (`storage/innobase`, `sql/range_optimizer`, `sql/join_optimizer`) |
| fsst | github.com/cwida/fsst | C++ | MIT | Fast Static Symbol Table string compression with random access for columnar scans |
| lucene | github.com/apache/lucene | Java | Apache-2.0 | Core search algorithms behind Elasticsearch: WANDScorer, BM25, BKD point trees; sparse checkout (`lucene/core/src/java`) |
| victoriametrics | github.com/VictoriaMetrics/VictoriaMetrics | Go | Apache-2.0 | High-compression time-series/OTel merge-tree storage and delta/zstd encodings; sparse checkout (`lib/storage`, `lib/mergeset`, `lib/encoding`) |
| pebble | github.com/cockroachdb/pebble | Go | Apache-2.0 / BSD-3-Clause | Go LSM with strict refcounted file/obsolete-file lifecycle, zombie reader pinning, manifest/WAL recovery, and `internal/metamorphic` randomized equivalence testing |
| cockroach | github.com/cockroachdb/cockroach | Go | BSL-1.1 (study only) | Memory-safe PG v3 wire protocol (`pgwire`), Cascades optimizer (`opt`), transactional catalog/views/`search_path`, query cache, datum/decimal key encoding (`rowenc`, `util/encoding`), concurrency lock table (`kvserver/concurrency`), and `sqlsmith`; sparse checkout (`pkg/sql/pgwire`, `pkg/sql/opt`, `pkg/sql/catalog`, `pkg/sql/sem`, `pkg/sql/rowenc`, `pkg/sql/querycache`, `pkg/internal/sqlsmith`, `pkg/util/encoding`, `pkg/kv/kvserver/concurrency`) |
| sqlancer | github.com/sqlancer/sqlancer | Java | MIT | Automated SQL logic-bug oracles (TLP, NoREC, PQS, DQE, CERT) and PostgreSQL dialect query generator |
| foundationdb | github.com/apple/foundationdb | C++ | Apache-2.0 | Deterministic simulation at scale (`BUGGIFY`), unified read-your-writes transaction buffer (`ReadYourWritesTransaction` / `RYWIterator`), and design docs; sparse checkout (`fdbclient`, `flow`, `design`) |
| pgbouncer | github.com/pgbouncer/pgbouncer | C | ISC | Lightweight event-driven PostgreSQL connection multiplexer, non-blocking pre-auth/`CancelRequest` demux, SCRAM verifier handling, and session GUC tracking (`varcache.c`) |

Candidates for later, not cloned yet: Lance (versioned columnar format).

In cloud sessions the environment's setup script runs [`scripts/fetch-refs.py`](../scripts/fetch-refs.py), so `refs/` is
present when a session starts. Check every citation against `refs/` before putting it into a spec.
