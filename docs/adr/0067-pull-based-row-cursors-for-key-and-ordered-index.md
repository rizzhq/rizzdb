# ADR-0067 — Pull-based row cursors for key and ordered-index ranges

- **Status:** accepted
- **Created:** 2026-12-14
- **Amends:** [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md)
- **Amended by:** [ADR-0085](0085-resource-oracle-generated-statements-under-a.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)
- **Related:** [ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

## Context

The `Txn` range reads (`scan_range*`, `index_range*`) returned a whole range as one `Vec` or
`Batch`. Every caller in `rizzdb-query` had to chunk, meter and cancel-check around them, and
each caller that did not was an unbounded-memory or uncooperative-loop defect (an allocation the query memory pool never saw, a loop that
ignored cancellation). The executor also needs its batches in ascending `RowId` order (float
aggregates depend on row order), which a key-ordered stream would not give.

## Decision

- `rizzdb_txn::RowCursor` is the pull-based read of a range. Opening it
  (`Txn::scan_range_cursor`, `Txn::index_ranges_cursor`) reads the range's overlaid entries
  (key or index tree with the write set merged) and keeps only `RowId` and own row images,
  sorted by `RowId`, charged to the query memory pool for the cursor's life.
  `RowCursor::next_batch` polls cancellation and fetches the committed rows of the next
  entries by one projected `multi_get` under the read guard, merging own images. A primary-key
  range with no own write to the table and no `First`/`Last` keep reads row ids only (the
  storage's fused key walk with an empty projection), without materializing the keys.
- A batch holds at most `stream_batch_rows` rows and, once the row width is known from earlier
  batches, about 256 KiB (the first batch takes 256 rows). Rows stored by `RowId` make the
  sorted fetch the natural order; no key-order merge is needed.
- `index_ranges_cursor` takes several ranges and a `shared_limit` flag, so `IN` lists with a
  `First`/`Last` keep count their limit across ranges in one place.
- `scan_range_keep_columns` and `index_range_keep_columns` are the cursor collected into one
  batch (`RowCursor::collect_batch`, metered as it grows). The `Reader` trait exposes the
  cursors as `scan_range_stream` / `index_ranges_stream` (`Batches`), and the executor's
  `Scan::RowRange`, `Scan::OrderedIndex` and `Scan::OrderedIndexIn` (outside the filter-limit
  pushdowns, which stop early on their own) read them as `Input::Stream`.

## Alternatives considered

- **Stream in key order:** the executor would have to merge or re-sort to keep `RowId` order,
  holding the range again.
- **A fixed row count per batch:** wide rows (hundreds of bytes of text) made one batch alone
  exceed small pools; a byte target adapts.

## Consequences

The entries of a range (16 bytes each, plus own images) are still held while it is read; a
range of hundreds of millions of rows needs a key-chunked cursor (per-chunk sort would break
`RowId` order across chunks). Callers outside `rizzdb-txn` that still call the whole-range
reads are the targets of the deny lint that follows.

## Amendments

### 2026-12-14

Outside `rizzdb-txn`, the cursors are the rule and whole-range reads the exception.
`cargo xtask check-disallowed` reports every call of `scan_range`, `scan_range_columns`,
`scan_range_keep_columns`, `index_range_keep_columns`, `index_read`, `multi_get` and
`fetch_rows_columns` in production code of `rizzdb-query`, `rizzdb-server` and `rizzdb`. A call
passes only with a `// whole-read: <why it is bounded>` marker, so the allowlist and its reasons
live at the call sites: chunked id lists, top-N pages, reserved candidate sets, trait defaults
and forwarding wrappers. A marker comment was chosen over a central list so that a moved or
renamed caller keeps its reason and a new caller cannot reuse another's.

### 2026-12-15

Chunks and batches are bounded by bytes as well as rows. A row bound alone let wide rows (MBs
each) make one chunk or batch the whole table, outside the query pool and the cancellation
polls. Every row-reading chunk (row-tree walks, columnar scans) ends at about 4 MiB of values;
a batch stream hands over a batch at about 4 MiB whatever `stream_batch_rows` allows; id-list
fetches of DML size each chunk from the rows already read (16 ids first). A row scan's text
dictionary, kept across chunks, is materialized past 1 MiB of strings. The 4 MiB figure keeps
narrow-row chunks at their row bound (8 KiB rows still fill 512 rows) while holding a wide-row
statement near one chunk.

### 2026-12-15

Two reads still sized their first batch by rows before any row's width was known. A row cursor's
first batch takes 4 rows instead of 256 (256 rows of 1 MiB were a 256 MB batch); its later
batches keep their byte sizing. A column-primary group slice was sized by rows only and its rows
were not counted toward the chunk's bytes, so one slice could decode a whole group of wide rows.
A slice now takes at most the sequences whose output values fit in what is left of the chunk's 4
MiB, estimated from the group's stored output chunks times 8 (an FSST code decodes to at most 8
bytes) spread over its entries; a group whose estimate fits is sliced as before (nearly every
group, so the slices the fast paths rely on are unchanged), and the rows a slice adds count
toward the chunk's bytes. Found by the resource oracle ([ADR-0085](0085-resource-oracle-generated-statements-under-a.md)): a key-range read and a
column-store full scan of 1 MiB rows each held about 105 MB under an 8 MiB pool; they now hold
about 9 MB.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Routes primary-key `RowCursor` scans through the unified `Tree::Index(pk_id)` ordered-index cursor path.

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Expands `xtask` `whole_range_reads` enforcement to `rizzdb-exec` alongside `rizzdb-query`, `rizzdb-server`, and `rizzdb`.
