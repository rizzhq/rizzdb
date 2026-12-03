# Phase 66 — Range Facets from Ordered Indexes, Dense Counts for a Small `E` (ISS-0035)

- **Status:** Closed (2026-12-02; fast tier, `RIZZDB_STORAGE=column` fast tier)
- **Roadmap item:** ISS-0035
- **Goal:** Cloud Trace of the demo (2026-12-02): a facet request with a price or `attr_n`
  range (`max_price`, `min_n1`) took `FacetPath::Fetch` or `FacetPath::Scan`, 2.6–6 s on Cloud
  Run without load and 10–20 s in a burst; the same request without the range answered from
  bitmaps in ~100 ms. A request with a category and a brand (a small `E`) took 64–104 ms against
  25 ms for a category alone.

## Behavior

- **Range conjuncts as row sets** ([ADR-0032 amendment](../../adr/0032-filtered-facet-counts-and-bitmap-selection.md#2026-12-02-phase-66-range-conjuncts-as-row-sets-from-ordered-indexes)):
  an automatic facet query (`facets`, `facet_rows`) takes each column ranged by `<`, `<=`,
  `>`, `>=` (not `Float64`) out of the residual when a readable ordered index holds it after an
  equality prefix of single-value filter conditions (the longest prefix first). Its entries in
  the range, read without rows (`index_range_keep_columns` with no columns, own writes
  included), become `FacetRequest::rows` (intersected with a full-text match). For a
  non-nullable column whose range holds more than half of the prefix's entries (the storage's
  estimates), the entries outside it are read instead and become the new
  `FacetRequest::rows_not`, which the engine takes out of the visible rows (and own rows).
  With no other residual the request takes `FacetPath::Bitmap`. A forced path keeps the
  conjunct residual; the `Fetch` and `Scan` paths apply `rows_not` too.
- **`Candidates::from_sorted`:** builds a set from ascending sequences one chunk at a time.
- **Dense counts** (`DenseCandidates`, `rizzdb-index`): a facet count prepares `E_c − X` once per
  counted position; its sparse chunks (≤ 4096 values) are also kept as 8 KiB bitsets, and a value
  chunk of ≤ 4096 values is counted by one bit test per value instead of an array merge
  (`|E| + |V|` steps per value). At most 1024 chunks are made dense.
- **Demo:** ordered indexes `idx_products_n1 (attr_n1, id)` and `idx_products_n2 (attr_n2, id)`
  (built online on an existing database by `ensure_indexes`).

## Tests

- `facet_paths::facet_paths_equal_the_oracle` (LSM, column): ordered indexes on `e`, `(a, e)` and
  the nullable `h`, and range conjuncts on them (one- and two-sided, flipped literals), at pinned
  and current snapshots and with own writes; every path equals the oracle.
- `facet_paths::wide_ranges::{lsm,column}`: 3,000 rows in committed runs, ranges holding most
  entries (the `rows_not` branch), an equality prefix, a nullable column; the automatic path is
  `Bitmap` and equals the oracle, with own writes too.
- `pbitmap::tests::candidates_match_btreeset` (extended: `from_sorted`, `DenseCandidates`),
  `pbitmap::tests::dense_candidates_count_sparse_and_dense_chunks`.

## Outcome (1,000,000 products, `--release`, local, warm; facet query time)

| Request | Before | After |
| --- | --- | --- |
| `category=1&max_price=290900` | 1,699 ms (`Scan`) | 46 ms (`Bitmap`) |
| `category=4&brand=…&in_stock&s3=…&min_n1=2250` | 240 ms (`Fetch`; 3.4 s cold) | 73 ms (`Bitmap`) |
| `category=1&brand=…&max_price=290900&s2=32 GB` | ~290 ms whole request (`Fetch`) | 80 ms (`Bitmap`) |
| `category=1&brand=NordTech` (small `E`) | 82 ms | 36 ms |
| `category=2&brand=…&in_stock=true` (small `E`) | 90 ms | 35 ms |
| `category=2&min_price=10000&max_price=90000` | — (`Scan`) | 178 ms (`Bitmap`; ~400k entries read) |

Not addressed: a two-sided range over a large share of the table still reads its entries
(~400 ns each, a key allocation per entry); scoping counts to given values (`FacetQuery`
value scoping) was not needed for the demo's small `E`.
