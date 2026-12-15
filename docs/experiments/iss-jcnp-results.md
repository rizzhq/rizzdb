# ISS-jcnp — bitmap index as pieces, measured

Run `ms36-bitmap-2` (suite `ms36-bitmap`, commit `b947a770`), `c3-standard-4-lssd`, data on local
NVMe. Run `ms36-bitmap-1` (commit `99e8fe5e`) is the same suite without the `signed` variants
and the 1 % step; its figures agree within 4 %. The prototype is
`experimental/rizzdb-bitmap-proto`; the decision is
[ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md).

## Method

- Workloads, 200 000 rows each, 200 queries, 15 rounds, variants alternated inside a round, every
  answer checked against the engine's:
  - `eshop facets`: the e-shop benchmark's facet query (filters, selections, four counted
    positions); `eshop filtered scan`: the candidate rows of its filters;
  - `probe`: `fts-probe`'s `pure_bitmap_facets` query.
- Variants:
  - `engine`: the resident index of the current code;
  - `mem-N`: N immutable pieces in memory. The first holds every row; the later ones rewrite 25 %,
    5 % or 1 % of the rows between them. A piece lists the rows it wrote, and a reader masks
    rewritten rows out of older pieces. This is what an index inside data runs can do, with N the
    number of run files, and also the simplest form of segments;
  - `signed-N`: a base piece and N−1 deltas that name, per value, the rows that gained and the
    rows that lost it. The base is read unmasked. Possible for segments only: the writer needs
    the row's old image;
  - `file-N` / `cold-N`: `mem-N` read from one file per piece, decoded bitmaps cached / the cache
    emptied before every query.
- Figures are medians in µs per query.

## E-shop facet query

| rewritten | engine | mem-1 | mem-2 | mem-4 | mem-16 | mem-64 | signed-2 | signed-4 | signed-16 | cold-1 | cold-4 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 25 % | 306 | 1075 | 1710 | 2217 | 4176 | 10250 | 1222 | 1513 | 2157 | 1747 | 3390 |
| 5 % | 306 | 1077 | 1561 | 1998 | 3945 | 9503 | 1196 | 1300 | 1742 | 1741 | 2954 |
| 1 % | 308 | 1079 | 1328 | 1594 | 2623 | 4446 | 1141 | 1210 | 1459 | 1741 | 2499 |

## `fts-probe` facet query

| rewritten | engine | mem-1 | mem-2 | mem-4 | mem-16 | mem-64 | signed-2 | signed-4 | signed-16 | cold-1 | cold-4 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 25 % | 66 | 66 | 254 | 367 | 1222 | 3436 | 88 | 115 | 176 | 192 | 740 |
| 5 % | 66 | 66 | 175 | 452 | 1333 | 4085 | 79 | 88 | 133 | 192 | 704 |
| 1 % | 68 | 66 | 106 | 171 | 404 | 1030 | 72 | 79 | 98 | 195 | 408 |

## E-shop filtered scan (candidate rows)

| rewritten | engine | mem-1 | mem-4 | mem-16 | mem-64 | signed-2 | signed-16 |
|---|---:|---:|---:|---:|---:|---:|---:|
| 25 % | 60 | 8 | 53 | 154 | 445 | 8 | 8 |
| 5 % | 59 | 8 | 91 | 181 | 362 | 8 | 8 |
| 1 % | 59 | 8 | 48 | 84 | 114 | 8 | 8 |

## Maintenance

| workload | rewritten | build one piece from 200 000 rows (ms) | merge 2 pieces (ms) | merge 16 pieces (ms) | bytes, 1 / 4 / 16 files |
|---|---|---:|---:|---:|---|
| eshop | 25 % | 80 | 6.4 | 27.5 | 2.05 MB / 2.93 MB / 3.24 MB |
| probe | 25 % | 20 | 1.2 | 2.0 | 0.59 MB / 0.97 MB / 1.01 MB |
| eshop | 5 % | 79 | 14.6 | 34.3 | 2.05 MB / 2.29 MB / 2.42 MB |
| probe | 5 % | 20 | 0.3 | 2.0 | 0.59 MB / 0.68 MB / 0.69 MB |
| eshop | 1 % | 80 | 7.4 | 16.6 | 2.05 MB / 2.12 MB / 2.18 MB |
| probe | 1 % | 23 | 0.1 | 0.6 | 0.59 MB / 0.61 MB / 0.63 MB |

## Findings

- **One piece reads like the resident index** on the `fts-probe` query (66 vs 66–68 µs). On the
  e-shop query the prototype's evaluator is 3.5× slower than the engine even with one piece
  (1075 vs 306 µs); that gap is the evaluator's, so pieces are compared with `mem-1`.
- **Masked pieces cost per piece, whatever their size.** Against `mem-1`, two pieces cost 1.6×
  (e-shop) and 3.8× (`fts-probe`) with 25 % rewritten and still 1.2× and 1.6× with 1 %. Sixteen
  pieces cost 3.9× and 18×; sixty-four cost 9.5× and 52×.
- **Signed deltas cost by their content.** One delta with 1 % of the rows costs 1.06× and 1.09×;
  fifteen deltas with 1 % between them 1.35× and 1.48×; one delta with 25 % costs 1.14× and 1.33×.
- **The filtered scan** is 8 µs on one piece and on signed deltas, 48–91 µs on 4 masked pieces and
  114–445 µs on 64 (engine: 59 µs). The filter columns do not change in this workload, so signed
  deltas hold nothing for them.
- **Decoding bitmaps for every query** costs 1.6× (e-shop) and 2.9× (`fts-probe`) on one piece.
- **Merging pieces is cheaper than building one from rows:** 6–34 ms against 80 ms (e-shop), 0.1–2 ms
  against 20–23 ms (`fts-probe`). An index inside a data run is built from rows at every
  compaction of that run.

## Limits

- Integer codes, no deletes, no snapshot visibility (no dirty-row recheck), no concurrent writer.
- The in-memory delta of the target design was not built; `signed-2` with 1 % stands in for it.
- 200 000 rows; larger tables were not measured.
- `oltp-embedded`, `eshop-analytics` and `rizzdb-sqlbench` use no bitmap index and were not
  measured.
