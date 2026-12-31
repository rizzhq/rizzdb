# ADR-0034 — Column run format 2: row groups, typed encodings and a scan that merges only overlaps

- **Status:** accepted
- **Created:** 2026-11-19
- **Amends:** [ADR-0014](0014-lsm-row-store.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0019](0019-lock-hold-invariant.md)
- **Amended by:** [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md), [ADR-0127](0127-native-interval-and-time-types.md)
- **Related:** [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)

## Context

A column-primary table ([ADR-0015](0015-column-primary-tables.md)) is an LSM table whose row-tree runs hold column blocks of at
most 1 024 entries or 16 KiB. Its columnar scan
(`crates/rizzdb-txn/src/lsm/colscan.rs`) is a k-way merge by `(sequence, ts)` over every source
of the root:
- every entry of every source is compared;
- a `Vec<Value>` is built per candidate row;
- a block whose zone map excludes the filter still decodes its key sections and takes part in
  the merge, because its versions may hide older ones.

[ADR-0015](0015-column-primary-tables.md)'s consequences say as much: "every columnar scan merges the sequence, ts and kind
sections of every source … zone maps save decode CPU, never I/O".

Early measurements on 10 M order lines showed Q2 and Q3 taking 1.9 s warm against ~36
and 32 ms on one thread (53 × and 60 ×). Earlier optimizations
left the figure at 1.5–1.6 s. The cost is per entry and per value, not I/O: cold and warm times
are equal.

A compacted level holds one version per row in almost every block, below every live snapshot.
Its `RowId` ranges overlap other sources only where recent writes landed. So the merge does real
work only for the few `RowId` ranges that more than one source holds.

## Decision

1. **Run format 2 (row groups).** Run header byte 17 (`format`) gains the value 2: the data
   region is a sequence of **row groups**. A row group holds the entries of a contiguous range
   of sequences.
   - **Groups split only between sequences.** The one exception is a group whose entries reach
     the writer's bound inside a sequence. The bound is `max_group_entries`, a hard cap on every
     group: at most the format bound of 2^20, at least the deep `group_entries`, 2^20 by default
     and 128 under tiny settings. The writer then closes
     the group inside the sequence and continues the sequence in the next group, marking both
     groups (directory flags `continued` and `continues`). This keeps the writer's memory bounded
     by one group, and a continued sequence is always resolved by the merge.
   - **Chunks.** A group is a set of chunks: sequences, timestamps, kinds (absent when the group
     is *clean*), then one chunk per value slot. Every present chunk carries its own CRC32C, and
     its length in the directory includes the CRC. A reader can therefore read and check one
     chunk alone.
   - **Other formats.** Format value 1 is no longer written, and a run of format
     1 is `StorageCorrupted`. Runs of format 0 (entries) are unchanged.
2. **The group directory is run metadata.** Per group, the directory records:
   - `first_seq`, `entries`, `distinct` (sequences) and `puts`;
   - flags: `clean`, which is set **if and only if** `distinct = entries = puts` (canonical),
     plus `continues` and `continued`;
   - `min_ts` and `max_ts`;
   - the chunk lengths and the zone maps.

   It is stored where the an earlier revision zone block was (footer bytes 24–28 give its length), it is
   covered by `meta_crc`, and it is pinned in the `RunHandle` like the index and the filter. At
   open, `Σ entries` must equal the properties' `entries` and `Σ distinct` must equal
   `distinct_keys` minus the number of groups with `continues`. Per group, `first_seq ≤` the
   index's `last_key` and `last_key − first_seq + 1 ≥ distinct`.
   - **Trust.** A reader trusts the directory under `meta_crc`, as an earlier revision trusted zone maps.
     Every field is checked against the chunks whenever those chunks are decoded.
   - **Debug builds** also check, with uncounted, uncached reads, the fields that a skip or a bulk
     read relied on without decoding.
3. **Group sizes are a writer setting by output level.** Flush outputs, spill runs and level-0
   compaction outputs close a group at 4 096 entries or an estimated 64 KiB. Rewrites into level
   1 and below close at 65 536 entries or an estimated 512 KiB. The estimate is defined in the
   spec, and it is deterministic. A **trivial move** keeps a run's groups as they are, so a deep
   level can hold shallow groups. This is a known limit: it is reported as a group-size histogram,
   and nothing regroups on push-down.
4. **Typed encodings, chosen per chunk.** Value chunks use one of these encodings:
   - FOR (`I64` physical types): frame of reference plus bit-packing;
   - FLOAT: plain canonical bits;
   - BOOL: a bitmap;
   - DICT (`I64`, `Text`, `Json`): a sorted dictionary plus bit-packed codes;
   - PLAIN (`Text`, `Json`): an offset array plus the bytes;
   - RLE (`I64`, `Bool`): bit-packed run ends plus run values.

   Every encoding is random-access: one value is found in O(1), or in O(log runs) for RLE,
   without decoding its neighbours. Dispatch is by `PhysicalType` only ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).

   The writer picks the smallest admissible encoding, with ties in a fixed order. That choice is
   a writer policy, not a decode rule. Within its encoding, a chunk must be canonical: minimal
   widths, the minimum as the base, sorted and used dictionaries, merged runs.
5. **Chunks: the cache and the checks.**
   - **Cache unit and charge.** The block cache's unit becomes a chunk, keyed by `(file, group
     offset, chunk)`. Every cached chunk is held **encoded**, key chunks included: a point read
     binary-searches the FOR-packed sequences one value at a time. A chunk is charged its encoded
     length, plus a rank array of 4 bytes per 512 bits of validity or kinds, plus a fixed overhead.
   - **Point reads, `multi_get` and fetches** insert into the cache, after a full check of the
     chunk (all rules, UTF-8 and canonical JSON included).
   - **Dense groups.** A group is dense if it is clean and `last_seq − first_seq + 1 = entries`.
     Then `seq[i] = first_seq + i`, so scans, fetches and point reads compute positions, bounds
     and row ids and do not read its sequences chunk. This is the baseline, not an option. G3 for
     such a group is trusted under `meta_crc`. Release builds check it whenever the sequences
     chunk is decoded (by a `RunCursor`: compaction, GC, row scans), and debug builds always
     do.
   - **Scans only peek**. Every chunk a scan reads gets a **structural
     check**: CRC, header, lengths, widths, offset bounds, validity popcount, last run end. Every
     value a scan hands out is checked individually: type range, UTF-8, canonical JSON, a code
     below `k`, and a checked `base + delta`. When a scan decodes a chunk's slots contiguously
     from the first to the last, a per-scan accumulator also collects the chunk's minimum and
     maximum, padding, dictionary use and run boundaries over those slices. When the slice that
     ends the chunk is read, it verifies the canonical rules and the zone (the **fused check**). The
     accumulator is folded inside the decode loops of `decode_range` and `select`. The check is
     recorded in the scan, not in the shared chunk, so chunks stay immutable. In release builds
     every rule is still checked whenever a chunk is decoded whole, or inserted into the cache.
     PLAIN Text and Json zones are left to that full check.

     Per-value canonical form of the values a scan never touched (the minimum as the base, every
     dictionary entry used, sorted entries, the zone's tightness) is trusted under the chunk's CRC
     until a full decode or a cache insert checks it.
6. **The scan merges only overlaps.** A format-2 run source exposes its next group's
   `first_seq` from the directory without reading the group. Let `b` be the smallest head among
   the *other* sources. For a format-2 source whose next sequences lie below `b`, no other source
   holds a version of those rows.
   - **Zone skip before the merge.** A whole group below `b` whose zone excludes the pushed-down
     filter is skipped without reading any chunk. Within a loaded group, an isolated slice of an
     excluded group emits nothing, and its filter chunk is not decoded.
   - **Bulk (the no-merge fast path).** In a clean group with `max_ts ≤ T`, every entry below `b`
     is its row's only version and is visible at `T`. Such a slice is emitted as typed vectors.
   - **Local resolution.** Otherwise, entries below `b` are resolved within the group: the newest
     entry `≤ T` per sequence decides, and a tombstone hides the row.
   - **Merge.** Sequences that two or more sources hold are merged with today's rule, with values
     gathered into typed columns by `(source, put index)` at the chunk's end, never as a
     `Vec<Value>` per row of a run. Slots are not decoded whole for the merge. The merge also
     takes every sequence of a memtable or of an entries-format run (row-primary LSM tables),
     which are never bulk, and every continued sequence.

   The result equals the full merge at every snapshot (README invariant 1). This rests on one
   fact: the merge consumes sequences in ascending order. So every entry another source has not
   consumed is at or above its head, and every entry it has consumed is below the current
   sequence.

   A zone-skipped group counts as one unit of the `ChunkedRead` work bound, so a call does
   bounded work whatever the group sizes. `examined_through` stays a valid, monotone overlay
   point, but it no longer equals the full merge's chunk by chunk (the spec amends the
   `ChunkedRead` contract).
7. **Late materialization and vectorized filters.** In a bulk or locally resolved slice, the
   pushed-down filter's chunk is evaluated first, into a selection vector. DICT chunks evaluate
   the filter once per dictionary entry, and RLE chunks once per run. The other needed chunks are
   then decoded only at the selected positions. When the selection is dense (at least 1/8 of the
   candidates), they are decoded in full and gathered instead.
8. **Scan memory is bounded per scan** (revised after review round 3, M3).
   - **Per source** (≤ 21), a scan holds at most one group's needed chunks: at most `group_bytes`
     plus the encoded bytes of the group's last sequence, which may run past the target up to
     `max_group_entries`. It also holds the source's fused checks and its unflushed merge
     winners.
   - **Winners are flushed** (gathered into the output) when the source leaves the group and at
     the chunk's end.
   - **Beyond the sources,** the scan holds one output chunk with its heap bytes, Text and JSON
     included. Nothing is decoded beyond the output.
9. **Row cursors and writers over format 2.** `RunCursor`, which serves compaction and GC
   inputs, `RowId`-range scans and the whole-row path, holds one decoded group per run. Writer
   steps are bounded by one input group per source and one output group, instead of 1 024
   entries and one 16 KiB block. No lock is held during a step ([ADR-0019](0019-lock-hold-invariant.md) is unaffected), and the
   step bound only affects maintenance pacing.

## Alternatives considered

- **Keep 1 024-entry blocks and only add the fast path.** The fast path's per-block cost (a
  directory entry, a zone check, one decode call per chunk) and the per-block dictionaries and
  FOR bases would stay at 10 000 blocks per 10 M rows. Large groups amortize them, compress
  better and match standard analytical row-group sizes (~64K–128K rows).
- **Pages inside chunks** (Parquet-style data pages or segmented column blocks in
  256 KiB blocks, while its 2 048-value vectors are only its processing unit). A cold point read
  would then read one page instead of one chunk, for the price of a second index level and a
  second CRC granularity. This is deferred: column-primary tables serve analytics and inserts in
  P2, and the e-shop does no point reads on `order_lines`. A cold point read reads up to one chunk
  per needed column (≤ 512 KiB per group in all). This is a known limit.
- **Requiring the canonical encoding choice at decode**. That
  would encode every alternative at every cache insert. Golden tests pin the writer's choice
  instead.
- **Fully checking every chunk a scan reads.** That doubles the scan's per-value work for chunks
  it only gathers from. The fused check costs one pass the decode makes anyway, and the
  structural check bounds every access.
- **Scans that fill the cache.** Rejected again: a scan of a table larger
  than the cache would evict the point-read working set.
- **Regrouping on push-down** (turning trivial moves into rewrites): it adds write amplification
  to insert-only tables for a per-group saving that the cost model puts at a few ms per 10 M rows.
- **A separate segment-shaped column store beside the LSM** ([ADR-0015](0015-column-primary-tables.md)'s first alternative).
  Still a second storage engine.

## Consequences

- A scan of a compacted column-primary table merges nothing. Its cost is decoding the needed
  chunks, with the check fused into the decode. Zone maps now save I/O as well as CPU for
  isolated groups. This replaces [ADR-0015](0015-column-primary-tables.md)'s consequence "zone maps save decode CPU, never I/O"
  for those groups.
- The fast path's correctness depends on the directory's `clean`, `max_ts`, `first_seq`,
  continuation flags and zones. They are:
  - written by the one run writer and asserted against the chunks in debug builds;
  - covered by `meta_crc`;
  - checked against the chunks whenever those are decoded.

  For a dense group the scan also trusts `first_seq`, `entries`, `clean` and `last_key` to
  imply `seq[i] = first_seq + i`. A writer bug in any of them would give wrong answers. That is why the oracle property test, the model
  differential under tiny settings and the `RIZZDB_STORAGE=column` CI job all run the fast path.
- Cold point reads on column-primary tables read whole chunks of larger groups (a known limit).
  Warm point reads and fetches decode single values from cached encoded chunks. A column table of
  about 1 M small rows fits the bench's 128 MiB cache.
- Compaction and flush memory grows from one 16 KiB block to one group per input source plus one
  output group. The spec gives the bound.
- Format 1 column runs are refused. Under decision D2 there is no migration: a database written
  before this generation is refused at open by its manifest magic.
- Revisit pages inside chunks if a P3 workload point-reads column-primary tables cold.

On acceptance:
- [ADR-0015](0015-column-primary-tables.md) receives an amendment note pointing here (block bounds, the zone-map consequence,
  decision 9's cached block);
- [ADR-0014](0014-lsm-row-store.md)'s an earlier revision amendment note is extended with header byte 17 = 2;
- [ADR-0019](0019-lock-hold-invariant.md) gets an amendment note: a skipped group counts as one unit of a read hold, and
  compaction is counted in groups (drafted there as proposed).

## Amendments

### 2026-11-26

Changes from the initial decision:

- **Cut:** RLE (decision 4) is not written and is refused on read; `Encoding::Rle` is a reserved tag only (P2 decision log rows 30(a), 58; a P4 item if a query needs it).
- **Cut:** filters do not evaluate once per dictionary entry or once per run (decision 7); `ValueChunk::select` decodes and tests per value (rows 30(a), 58).
- **Added:** a code-domain filter for FOR slots without NULLs, `ValueChunk::select_i64`.

### 2026-11-27

- The columnar scan (the Context's `crates/rizzdb-txn/src/lsm/colscan.rs`) is `rizzdb_lsm::colscan`, in `crates/rizzdb-lsm/src/colscan.rs`, its decisions unchanged.

### 2026-12-04

- **Changed (decision 1, the data region):** the row groups of a run are no longer always
  written one after another. The writer keeps the groups it closes until they hold
  `cluster_bytes` (8 MiB by default; `LsmConfig::cluster_bytes`, 0 for the layout as it was)
  and writes them as a **cluster**: chunk 0 of each group, then chunk 1 of each, through the
  value slots. A cluster takes the bytes its groups would have taken, where they would have
  been, so the index entries (a group's offset and length), the file's length and the other
  blocks do not change; a group's chunks, their CRCs and its directory fields do not change.
- **Changed (decision 2, the directory):** a group's flags gain bit 3 (value 8), `clustered`:
  the group belongs to the cluster of the group before it. Group 0 never has it (G2). A run
  without the flag is the layout as accepted, so earlier runs are read unchanged; an earlier
  build refuses a run with the flag as an unknown flag (G2), and so never misreads one. The
  handle pins, per cluster of several groups, the offset where each chunk index begins.
- **Why:** where a first read of a file region costs a fixed time whatever its size (a lazily
  loaded image, network or object storage, a cold cache), a scan of a few columns paid for
  every region of the table: measured on a Cloud Run image at 1 MiB regions and
  about 2 ms a region on 8 threads, an aggregate over 2 of 23 columns touched about 110
  regions for 1.9 MB. With a column's chunks together it touches a few ranges per cluster.
- **Cost:** a read of several columns of one group that is not cached (a point read, a fetch
  by row id, a group read whole by a cursor) finds its chunks in as many places as columns,
  where they lay side by side; the writer holds one cluster in memory per run being written.
- **Alternatives considered:** larger groups; a file per column (many more files to
  open, name and retire, against the engine's open-run-file bound); a format of column
  blocks allocated from the file (requiring a new format and a block allocator); no bound on a
  cluster (the writer's memory would follow the run's size).

### 2026-12-05

- **Changed:** decision 3's byte bound of a group written into level 1 and below is an
  estimated 2 MiB (it was 512 KiB); 65 536 entries, the shallow bounds (4 096 entries,
  64 KiB) and the tiny settings stay. A writer setting: runs written before are read as they
  are.
- **Why:** the bound counts the row's bytes, so a table of 15 columns closed its groups at
  about 4 200 rows and a wider one sooner, and a scan pays per group whatever it reads: a
  read and its check per chunk, and a DICT Text slot's dictionary. Measured on 1M rows of
  15 columns: a `GROUP BY` on a text column of 1 000 values 31 ms at 512 KiB,
  14 ms at 2 MiB and 10 ms at 8 MiB; the other scans 5 to 15 % faster at 2 MiB and little
  more at 8 MiB; point reads and short key ranges the same at all three (cached).
- **Cost:** the limits that follow the bound are four times what they were. A scan holds at
  most one group's needed chunks per source: up to 2 MiB per deep source when every column
  is read. A cold point read of a column-primary table reads at most one chunk per needed
  column, 2 MiB per group in all ("Alternatives considered", pages inside chunks). A
  compaction holds one group per input. The block cache held a group's chunks in one of its
  16 shards, which a group of 2 MiB fills unevenly (a shard is 8 MiB at the default memory
  budget): the shard is now chosen by the chunk's whole key, and with a cache the bound is at
  most a quarter of a shard, so below a budget of 256 MiB groups are smaller. 8 MiB was not
  taken: it gives little more and makes
  these limits sixteen times the old ones.

### 2026-12-05

- **Changed:** decision 5's "scans only peek" holds for a scan whose chunks are large
  against the cache. A scan whose chunks (the columns it reads, over every group of the
  table's column runs) take at most a quarter of the block cache's capacity reads them
  through the cache: a miss is read, fully checked and inserted, a hit is used without a
  read or a check.
- **Why:** a scan that only peeks reads, sizes and checks every chunk again each time it
  runs: about 600 reads and as many CRC passes for three integer columns of 1M rows, a
  quarter of the statement's time. The alternative rejected in
  this ADR ("scans that fill the cache": a scan of a table larger than the cache would
  evict the point-read working set) is still rejected for such scans; the bound of a
  quarter of the capacity, by the bytes the scan itself reads, keeps the rest of the cache
  for point reads and other scans, as earlier work decided for row scans.
- **Cost:** the first scan of kept columns pays the full check where it paid the fused one
  (once per chunk while it stays cached). Several scans of different columns can together
  turn the cache over; each alone cannot take more than a quarter.

### 2026-12-07

- **Changed (decision 4, typed encodings):**
  - Restores **`Encoding::Rle` (byte 6)** for `I64` and `Bool` (`q > 0`): `runs u32 | FOR_u64(runs) ends | FOR_i64(runs) values` (for `I64`) or `first u8` (for `Bool`, since canonical merged runs alternate). Random access is O(log runs) by binary search on `ends`; `decode_range` walks runs linearly; full and fused checks verify canonical `ends` (`0 < ends[0] <.. < ends[runs - 1] == q`), merged adjacent runs, G12 type range, and G13 zone.
  - Adds **`Encoding::Fsst` (byte 7)** for `Text`, `Json`, and `Bytes` (`q > 0`): `FsstTable | FOR_u64(q + 1) offsets | compressed bytes`, where `FsstTable` stores `n_syms u8 (1.=255) | lens[n_syms] (1.=8) | sym_bytes` and `0xFF` escapes a literal byte. Each value decompresses independently in O(output len); `ValueChunk::extra_heap_bytes` charges `size_of::<FsstTable>()` to the block cache.
  - Adds **`Encoding::DictFsst` (byte 8)** for `Text`, `Json`, and `Bytes` (`q > 0`): `k u32 | FsstTable | FOR_u64(k + 1) offsets | compressed dict bytes | width u8 | packed(q codes)`. Preserves every `DictText` optimization (dictionary-code batches, `text_dict_after` deduplication across groups, per-entry `LIKE` evaluation, and G13 zone derivation from min/max codes).
  - Tie-break order in `encode_slot` (smallest byte length always wins first): `For | Float | Bool < Rle < Dict < DictFsst < Fsst < Plain`.
- **Why:** High- and medium-cardinality string/JSON chunks fell back to uncompressed `PLAIN` or large uncompressed `DICT` payloads, leaving ~5× raw compression headroom on disk (`docs/experiments/perf-audit-2026-12.md`), and sorted/low-run integer and boolean columns had no run-length encoding.

### 2026-12-07

- **Changed (decision 4, typed encodings):**
  - Adds **`Encoding::JsonShredded` (byte 9)** for `PhysicalType::Json` (`q > 0`; [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)): `subcol_count u16 (1.=128) | [path_len u16 | path_bytes | type_tag u8 | Zone | chunk_len u32 | ValueChunk(q)]* | residual_len u32 | [ValueChunk(q)]`, with subcolumn paths strictly ascending and prefix-free. Each shredded subcolumn is a standard nullable `ValueChunk` (`Int64`, `Float64`, `Bool`, or `Text`, inheriting `FOR`, `RLE`, `DICT`, `DICT_FSST`, `FSST`, `BOOL`, `FLOAT`, and per-subcolumn `Zone` maps checked under G13); unshreddable values (explicit JSON `null`, mixed-type keys, arrays, non-object roots, empty nested objects, `-0.0`, non-roundtripping numbers, overflow paths) stay in the optional `residual` `DataType::Json` `ValueChunk` (omitted when empty, never recursively shredded).
  - Tie-break order in `encode_slot` (smallest byte length always wins first): `For | Float | Bool < Rle | JsonShredded < Dict < DictFsst < Fsst < Plain`.
  - `ValueChunk::extra_heap_bytes` accounts for all nested subcolumn and residual chunks; `ValueChunk::decode_json_subcolumn`, `gather_json_subcolumn`, `select_json_subcolumn`, and `json_subcolumn_may_match` allow `colscan` to prune groups on subcolumn zones and decode/filter single shredded subcolumns without reconstructing or parsing full JSON documents.
- **Why:** Semi-structured `DataType::Json` columns previously stored opaque JSON blobs, forcing analytical queries over JSON paths to decode and parse entire documents for every row without zone pruning.

### 2026-12-09

- **Changed (decision 4, encoding selection):**
  - `encode_slot` now uses an **Analyze-then-Encode** selector (`choose_best_encoding`
    in `crates/rizzdb-lsm/src/encoding.rs`) that computes exact encoded byte lengths (and strict
    FSST lower bounds) before allocating codec buffers, avoiding materializing losing candidates
    while preserving the exact same `(length, rank)` winner and on-disk chunk format.
  - Redundant FSST symbol-table training is skipped on low-cardinality text and shredded JSON
    chunks where dictionary encoding already dominates.
- **Why:** Materializing every candidate codec per column chunk dominated bulk-load and flush CPU
  time without changing the winning bytes on disk.

### 2026-12-09

- **Changed (decision 4, typed encodings):**
  - Adds pure-Rust zero-dependency **`Encoding::Delta2` (byte 10)** for `PhysicalType::I64` (`q >= 3`; [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)): `FOR_u64(n_blocks + 1) block_offsets | blocks`, where each block of up to 128 values stores `v0 i64 | [d0 i64 | [width u8 | packed(m - 2 zigzag(d2), width)]]`. Supports O(1) block-indexed random access, fast block-wise `decode_range`, and vectorized `select_i64` with full G7 (minimal block width, zero padding, canonical offsets), G12 (type range), and G13 (zone) validation.
  - Adds pure-Rust zero-dependency **`Encoding::FloatXor` (byte 11)** for `PhysicalType::F64` (`q >= 2`; [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)): `FOR_u64(n_blocks + 1) block_offsets | blocks`, where each block of up to 128 values stores `v0 u64` followed by an MSB-first Gorilla/Chimp XOR bitstream (`0` for equal, `10` + reused window, `11` + 5-bit lead + 6-bit `(sig_len - 1)` + significant bits), verifying canonical `F64` bits (G12), exact byte consumption and zero trailing padding bits (G7), and exact zone bounds (G13).
  - Updated strict tie-breaking rank in `encode_slot` (smallest byte length always wins first): `For | Float | Bool (0) < Rle | JsonShredded (1) < Delta2 | FloatXor (2) < Dict (3) < DictFsst (4) < Fsst (5) < Plain (6)`. Both codecs use zero-allocation exact length estimators (`delta2_encoded_len`, `float_xor_encoded_len`) in the Analyze-then-Encode selector so losing codecs are never materialized.
- **Why:** Monotonic/regularly spaced timestamps (`start_ns`, `end_ns`, `timestamp_ns`, sequential `id`) previously fell back to ~32–40 bit/value `FOR`, and smooth `Float64` metrics/measurements stored raw 64-bit IEEE words; adding pure-Rust blocked `Delta2` and `FloatXor` compresses both dramatically with zero new C dependencies.

### 2026-12-10

- **Changed (decisions 1, 2, 3, and 8 — per-row-group byte bound):**
  - Adds a format-level hard cap **`MAX_GROUP_BYTES = 64 MiB`** enforced at directory decode in `GroupMeta::check_local` via checked summation of `chunk_lens`, plus a configurable writer bound **`max_group_bytes`** on `GroupBounds`, `RunOptions`, and `LsmConfig` (`16 MiB` standard, `16 KiB` tiny, validated to satisfy `1 <= shallow group_bytes <= deep group_bytes <= max_group_bytes <= MAX_GROUP_BYTES`).
  - `GroupBuilder::close_before_with_bytes` (computing `self.estimate()` at most once per entry) now closes a non-empty group inside a single `RowId` sequence with `Close::Continuation` (`continued` / `continues`) when the group's byte estimate (or adding the incoming entry's byte hint) reaches `max_group_bytes`, and closes across sequences with `Close::Boundary` before overshooting `max_group_bytes`, while still admitting single oversized rows into 1-entry groups.
- **Why:** Previously a single `RowId` with many large `Text`/`Json` MVCC versions could accumulate up to `max_group_entries` (`2^20`) versions in one row group without bound, creating multi-gigabyte groups during flush, compaction, and scan.

### 2026-12-14 — [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md)

Bounds format-v2 variable-length column, dictionary, and FSST decompression pre-allocation via `BoundedDecodeSink` / `BoundedColumnSink`.

### 2026-12-14 — [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md)

Caps column-group scan slices to ~4 MiB of decoded value bytes inside pull-based `RowCursor` batches.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Adds `Encoding::BlobMixed = 13` for format-v2 column chunks containing out-of-row `BlobRef` descriptors.

### 2026-12-28 — [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

Caches encoded format-v2 column chunks and group directories inside `BlockCache`'s physical-slab `SizeClassSlabCache`.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Adds 16-byte fixed-width columnar chunk `Encoding::Interval = 15` with `ZoneValue::Int128(span_micros)` zone-map pruning.
