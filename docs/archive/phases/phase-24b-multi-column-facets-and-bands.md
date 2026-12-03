# Phase 24b — Facet indexes over several columns, numeric bands

- **Status:** Done (2026-11-19): post runs `p24b-post-1..3` at `2574915` against
  `p24b-pre-1..3` at `4e9fcd7` ([results](../experiments/phase-24b-results.md)). Every gate of
  exits 5, 6 and 8 is met except two, recorded as misses: the paced `facet_global` p50
  (1.135 × pre, gate ≤ 1.1 ×) and the forced bitmap lookup on the row table at 1 % without
  `--multi` (1.196 × pre, gate ≤ 1.15 ×). Exits 1–4 and 7 are met (see
  [Outcome](#outcome)).
  Approved (2026-11-18, agent judgment under the P2 delegation, two review rounds).
  The draft's five open questions were decided by the coordinator (decisions 10–14). Round 1
  had 19 findings (3 high, 9 medium, 7 low) and round 2 had 7 (1 high, 2 medium, 4 low), all
  resolved in the [Review log](#review-log). ADR-0033 is Accepted. Decision log row 24.
- **Plan section:** [`docs/p2-plan.md#phase-24b--facet-indexes-over-several-columns-numeric-bands`](../p2-plan.md)
- **ADRs:** [0033](../../adr/0033-multi-column-bitmap-indexes-and-bands.md) (new, Accepted:
  bitmap indexes over several columns with one root, one writer and one dirty set per
  position; numeric bands as a position's value; the format generation that carries them);
  extends [0031](../../adr/0031-bitmap-dirty-only-on-change.md) (dirty on change, now per position
  and by band) and [0032](../../adr/0032-filtered-facet-counts-and-bitmap-selection.md) (filtered
  counts and bitmap selection, now over positions); relies on 0008 (superset with recheck),
  0016 (synchronous maintenance), 0022 (persisted representations, index files), 0026
  (decimal, date, timestamp: `Value` order is SQL order), 0027 (patches)
- **Problems:** architecture review P6 (facets); the Phase 24 spec's
  ["Deferred to Phase 24b"](phase-24-facets-v2.md#deferred-to-phase-24b) and its carried rules
  M3, M5, L5 and L8; decision 16's in-stock selection (50 %), moved here with the stock band
- **Depends on:** Phase 24 closed (2026-11-18, P2 decision log row 23)
- **Size:** **above L**, not the plan's M. The estimate is ≈ 3 800 non-mechanical lines plus
  ≈ 300 mechanical lines (the `IndexKind::Bitmap` match sites and the format fixtures), which at
  Phases 23–24's measured ratios is ≈ 10 200–12 100 inserted lines in `crates/`. Decision log
  row 19 called ≈ 10 800 above L. **Not split** (coordinator, review round 1 H1): a split would
  need a second pre/post pair, about $3 on GCP, plus a second format generation or a staged one,
  so one measurement is kept. Decision 10 sets a projected-total cut rule at the checkpoint after
  item 4c. See [Work items](#work-items).

## Goal and exit criteria

A bitmap index can cover several columns of one table. It has one root, one writer and one
lifecycle for all its columns (its *positions*), and one dirty set per position, so a price
change does not make the color counts recheck that row. A position can be *banded*: its value is
the band number of a numeric column under fixed bounds, so the e-shop's price bands and its
in-stock flag come from `price` and `stock` themselves. The workload then no longer has to
maintain derived columns in the writer, and a stock decrement dirties the in-stock position only
when the stock crosses a bound. Facet reads, the planner and the facet paths address positions.
The index-file and catalog formats carry positions and bands as a new format generation.

The targets below are fixed in this draft, before the `p24b-pre` runs (P2 decision log row 6).
Following Phase 24's retro (decision log row 23), **every count gate is per operation or on the
paced run**, where pre and post do the same work. Absolute counts over a time window are
reported only.

1. **Bands (ADR-0033 decisions 3–4).**
   - `Bands` holds 1–255 strictly ascending bounds of the column's type: `Int64`, `Decimal`,
     `Date` or `Timestamp`. `Float64` and `Text` are refused. The band of a value `v` is the
     number of bounds `≤ v`, in `0..=len`. It is stored as `Value::Int64`, and a position's
     bitmaps, codes, latest values, dirty set and counts all use band numbers.
   - Dirty on change (ADR-0031) compares bands. A put or patch that keeps the band leaves the
     position's D, codes and `dirty_inserts` unchanged, even when the raw value changes. Unit
     test per storage: a model of D over random sequences of in-band changes, band crossings,
     patches of other columns, deletes and re-inserts equals the writer's D exactly after every
     commit, and `check_rules` passes.
   - **Every site that reads an indexed value takes the band** (carried rule M5; review round 1
     M9 completed the list). Each site has its own test:

     | Site | Test |
     | --- | --- |
     | `apply_mutation` (`crates/rizzdb-txn/src/index.rs:677`) | in-band change skipped, crossing applied (band model) |
     | `unchanged` (`:957`) | a put keeping the band outside D is skipped and counted |
     | the patch slot in `replay_exact` (`:1002`) | a band-crossing patch replayed through a loaded writer equals the live apply |
     | `settle_loaded` (`:1072`) | a loaded banded writer settles to a fresh build |
     | `LoadedIndexWriter::from_loaded` (`:1219`) | inversion of a banded file gives band codes (codes `0..=len`) |
     | `row_keeps_bounded` (`:241`) | a prune over versions that cross bands keeps exactly the bands of its keep-sets |
     | `dirty_matches` (`:2074`), `own_matches` (`:2120`) | a dirty row and an own image counted by band |
     | `facet_plan` validation (`crates/rizzdb-txn/src/facets.rs:162`) | a band number above `len` is `InvalidQuery` |
     | the recheck evaluation (`evaluate`/`meets`, `facets.rs:325`, `:506`) | a rechecked row whose raw value differs but band equals counts in its band |
     | the handover build (`IndexBuild`, `:1606`) | build equals the band oracle |
     | `IndexShared::default` (`:102`) | a column added with a default and banded gives short rows the default's band |
     | `rizzdb-query`'s caller evaluation (`Counter::fold`, `crates/rizzdb-query/src/facets.rs:299`; the `Fetch` and `Scan` paths) | the three facet paths equal on band selections and counts |
2. **Multi-column indexes (ADR-0033 decisions 1–2).**
   - `IndexKind::Bitmap { columns: Vec<BitmapColumn> }` with 1–16 distinct, live, NOT NULL
     columns of a bitmap type. Each column appears at most once per index (L5's rule; the crash
     loop's side table therefore gains a column). The one-column, unbanded form is today's index.
     Its reads, counts and `explain` output are unchanged (goldens).
   - **One writer, one apply.** A commit that touches the table is one `IndexStats::apply_commits`
     per index, whatever its number of positions (counter test: a products commit of the e-shop's
     seven-position index is exactly one apply). The writer applies each mutation once, comparing
     per position.
   - **The patch rule is per position** (review round 1 H2). For a patch, each position's column
     is first tested against the patch's slots. A position whose column the patch does not name
     is skipped with no comparison, no `dirty_since` refresh, no `dirty_by_ts` move and no skip
     counted. A patch that names none of the index's columns reads no image. `replay_exact`
     applies the same per-position test. Test: a stock patch on a row that is in `D_price` leaves
     `D_price`, that row's `dirty_since` and `dirty_by_ts` key, and every counter unchanged, live
     and through a loaded writer's replay.
   - **One dirty set per position.** A row enters position `p`'s D only when its value or band at
     `p` changes. Per-position `dirty_inserts` and `unchanged_skips`
     (`Engine::index_dirty_inserts_by_position`, `index_unchanged_skips_by_position`).
     Unit test: a price change that crosses a band dirties the price position only; the other
     positions' D stay empty, and a facet request that counts color and filters on category
     fetches no row (`rows_fetched = 0`).
   - **One capture.** A facet request or bitmap scan over any number of positions of one index
     captures its root once. New counter: `IndexStats::facet_root_captures`.
   - **One build scan.** The handover build reads the table once for all positions. New counter:
     `IndexStats::build_rows_read`. Test: it equals the table's visible rows for a seven-position
     build.
   - The prune runs per position, with its own cursor and keep-sets. An install publishes the one
     root.
3. **Reads over positions (ADR-0032 as extended).**
   - `FacetSelect` and `FacetRequest.counts` address `(index, position)`. `X = W ∪ ⋃ D_{i,p}`
     over every involved position, and `R` and `rows_fetched = |R − W|` are defined as in Phase
     24. Recheck rows are evaluated by band where the position is banded.
   - Property test over random histories, filters and selections on positions of one or two
     indexes (banded and unbanded), own writes included, on reference, LSM and column-primary
     storage: each count equals a scan oracle that computes bands **with its own bound search in
     the test**, not with `Bands::band_of`. The same holds for `bitmap_scan`, `facet_candidates`
     and the estimates' bounds.
   - **Planner:** an equality or `OR` of equalities on a column resolves to the lowest
     `(index id, position)` that holds the column **unbanded**. A banded position never answers a
     predicate on the raw column (known limit). The selectivity rule, its fractions (0.7 and 0.002,
     Phase 24 note 11) and its 1.25 × gate are unchanged.
   - **Band selections and counts in the query layer:** `FacetQuery::select_bands(column, bands)`
     and `count_bands(column)` resolve to the lowest `(index, position)` that bands that column.
     The `Bitmap`, `Fetch` and `Scan` facet paths give equal counts, with bands computed by
     `Bands::band_of` on the fetch and scan paths (property test against the oracle above).
     **Band counts report their definition** (review round 1 L5): `FacetCounts` gains
     `bands: Vec<Option<Bands>>`, one entry per counted column in request order, so a caller can
     map a band number to its bounds. `explain_facets` names positions and bands, with a golden
     for a non-first position (`products_facets[5] price bands(9)`).
4. **Format generation (ADR-0033 decision 5; carried rules M3 and L8).**
   - `MANIFEST_V5_MAGIC`, WAL `SEGMENT_FORMAT = 6` and record payload `FORMAT_VERSION = 5`, with
     the index file's magic `NXIDX\0\0\x02`. A v4 manifest or a format-5 segment is refused with
     `Unsupported` at open, and nothing is deleted (format-gate tests, as Phase 23 item 1;
     `FORMAT_5` joins the old-format list in `crates/rizzdb-log/src/wal.rs:112`).
   - **A version-1 index file under a v5 manifest** (review round 1 M1) cannot be written by
     this generation, so it is a derived file failing its checks: X1 `CheckpointCorrupted`, and
     the index is rebuilt by the handover (Phase 14 invariant P3), not `Unsupported`. Test: plant
     a v1 file under a v5 manifest; the open succeeds, reports the rebuild and gives equal counts.
   - **Newer formats** (review round 1 L1): a v6 manifest, a format-7 segment and payload format
     6 are refused with `Unsupported` (tests). A segment counts as a newer format only when its
     28-byte header (`HEADER_LEN`, `crates/rizzdb-log/src/wal.rs:44`) has a valid header CRC under
     the format-6 layout and its format byte is above 6. Any other header keeps today's torn/junk
     handling (`torn_header`, `:351`; review round 2 M1). Test: a torn last segment whose format
     byte is high and whose header CRC is invalid is handled as torn, not refused. Decision D2 means no downgrade: a Phase 24 binary
     refuses a v5 database by its unknown magic, and that is not tested here.
   - `CreateIndex` kind 1 (bitmap) is `count u8`, then per position `column u16 | band_count u8 |
     band_count × value (codec tagged)`. Kind 2 (ordered) is unchanged. Golden-bytes tests cover a
     one-column index, a seven-position index and a banded `Decimal`, `Date` and `Timestamp`
     position.
   - Index file body v2: header `written_at u64 | index u32 | table u32 | next_sequence u64 |
     schema_columns u32 | lower u64 | rows u64 | position_count u8`, then per position `column u32
     | type u8 | band_count u8 | bands | value_count u32 | values and bitmaps | dirty`. The footer
     `count` is the sum of the positions' `value_count`s (review round 1 M3). X5 and X6 for banded
     positions are under ["Data formats"](#data-formats). **Rule X11:** the positions, their
     columns, types and bands equal the definition. A corruption test covers each rule, X1–X11.
   - **Item 2 writes the full v2 body** with `position_count = 1` (review round 1 M2). The
     decoder refuses a count above 1 until item 6, which lifts only that rule.
   - **Persistence order** (M3): until item 5, `create_bitmap_index` refuses a multi-column or
     banded definition with `Unsupported` **before** the `CreateIndex` append. Only a test-only
     entry, which never logs, builds one. From item 5 until item 6, such an index is logged but
     unpersisted (review round 1 M4). No index file is written, and the checkpoint records the
     index in the manifest as the existing kind 4 `rebuild-required` entry
     (`crates/rizzdb-log/src/manifest.rs:49`, `DerivedState::RebuildRequired`, `:462`). That entry
     holds no WAL and makes recovery rebuild the index through the handover. **The decision
     input** (review round 2 M2): the capture's `Inputs` (`crates/rizzdb-txn/src/persist.rs`) gain
     `persistable: bool`, false for a multi-column or banded definition until item 6, and
     `decide_capture` (`:201`) returns `RebuildRequired` whenever it is false, for regular and
     help checkpoints alike, before `decide`'s rows. Test: create a multi-column index, commit,
     run a regular checkpoint and a help checkpoint, commit more, reopen. Both checkpoints leave
     the manifest entry as kind 4 and write no `.idx` file, and the rebuilt index's counts equal
     the oracle's. **Item 6 lifts both halves of the rule** (review round 2 L3): indexes with
     several positions, and banded one-position indexes, become persistable together, with the
     file's recovery tests. No persisted form exists before its recovery rule.
5. **E-shop** (gateway, suite `facets`, post median of three against pre median of three;
   ["Measurement"](#measurement)).
   - **Shape.** Pre (item 0) adds a stored `stock_band` column (the band of `stock` under `[1]`),
     patched by checkout and restock with `stock` (as `price_stock` already patches `price_band`
     with `price`), a seventh single-column index `f_stock_band`, and the **in-stock selection**
     (`stock_band = 1`, drawn in 50 % of facet queries, after the Phase 24 draws). **The load
     puts about 10 % of products out of stock** (stock 0, drawn per product from the load's seed;
     decision 12), in pre and post alike, so the selection removes rows. Post (item 10)
     has one index `products_facets` over brand, category, color, size, material, `price` banded
     at `price_band`'s nine bounds as `Decimal` values at `money_type()`'s scale
     (`Decimal(14, 2)`, `crates/rizzdb-bench/src/eshop.rs:226`: 10.00, 20.00, …, 500.00; review
     round 1 M6) and `stock` banded at `[1]`. It drops the derived columns
     `price_band` and `stock_band` from `products`, so the writers patch `price` or `stock` only.
     The facet asserts `FacetPath::Bitmap`.
   - **Workload change against Phase 24** (decision 12): the out-of-stock products, the stock
     band and the in-stock selection change the mix's work (checkouts skip lines of
     out-of-stock products, restocks bring them back), so Phase 24b's figures are compared only
     pre against post at Phase 24b's workload. Phase 24's post medians are listed in the results
     for context, not as a baseline.
   - **Schema difference** (decision 11): post's `products` lacks `price_band` and `stock_band`,
     so its rows are two `Int64` slots shorter and its price and stock patches one slot each.
     Dropping `price_band` shifts the definition position, and so the column id, of `stock` and
     every later column down by one (`stock` 8 → 7; review round 1 L7). The bench's `p` module
     follows. Every run loads a fresh database, so no data crosses the change.
     That is why every write-side gate below is per operation, and why WAL bytes are reported,
     not gated, with the difference stated.
   - **Deterministic, every post run:**
     - `facet roots captured/op` is exactly **1.0** (pre ≈ 6.0: category, color, size, material
       and price band always, brand and stock band in half the queries);
     - `index apply/commit` (applies per committed write transaction) post mean **≤ 0.2 ×** pre
       (cost model 1/7 ≈ 0.14: ≈ 0.36 products commits per commit, one apply each instead of
       seven);
     - `facet rows fetched/op` post mean **≤ 1.1 × pre + 0.5** (the same dirty rows, since D is
       per position as pre's per index; cost model 1.0 ×).
   - **Per operation, paced at 180 ops/s** (≥ 2 000 facet samples a run, as Phase 24):
     - price-position dirty inserts per `price_stock` price change **≤ 1.1 ×** pre's
       `price_band` per price change (the same band comparison; cost model 1.0 ×, ≈ 0.20 per
       change: 209 per 1 055 at `p24-post`);
     - stock-position dirty inserts per stock-changing commit (checkout or restock) **≤ 0.05** in
       every post run, and ≤ 1.1 × pre's `stock_band` per such commit + 0.005. Cost model
       0.01–0.02: a restock of an out-of-stock product crosses, and a decrement crosses only when
       it reaches exactly 0 (["Cost model of the stock band"](#cost-model-of-the-stock-band)). An
       unbanded stock index would take about one per change;
     - brand, category, color, size and material positions: **0** dirty inserts in every post
       run (no-regression);
     - `wal bytes/commit` is **reported, not gated** (decision 11), next to the schema
       difference; cost model 0.95–0.98 × (one slot fewer in every price and stock patch). Also
       reported per operation: WAL bytes per price change and per stock-changing commit.
   - **Latency, paced, service time:** facet p50 ≤ 1.1 × pre and p99 ≤ 1.25 × pre (cost model
     0.95–1.0 ×: one capture instead of about six, the same container work; Phase 24's p50 was
     0.90 ms); facet_global p50 ≤ 1.1 ×; checkout, cart and price_stock p50 ≤ 1.1 × (cost model
     0.97–1.0 ×: one apply instead of seven, one comparison per position); history p50 ≤ 1.1 ×.
   - **Closed loop:** ops/s ≥ 0.95 × pre; facet p99 ≤ 338 ms in every post run (P2 exit criterion
     3). Every count is reported per operation next to its absolute value.
   - **Reported:** facet `NotCovered` fallbacks per run (review round 2 L2; the e-shop asserts
     `FacetPath::Bitmap`, so a fallback aborts the run, and the count is the evidence that none
     occurred); post's band crossings next to pre's derived-column changes, per operation
     (price-position and stock-position dirty inserts against `f_price_band` and `f_stock_band`;
     review round 1 L3); the in-stock selection's selected fraction (cost model ≈ 0.9), the e-shop's
     load time (index builds: one scan instead of seven), the facet
     index's representation bytes against the seven single-column indexes', the section's
     index nodes and containers per commit, and the closed-loop per-operation dirty inserts.
6. **`facet-sel`, reused** (V3 rule on positions; exit 3's sweep from Phase 24).
   - **Harness fix in item 0, before the pre runs** (Phase 24 results, "Measurement note";
     retro): `SelQuery::run` (`crates/rizzdb-bench/src/experiments.rs:3700`) times
     `execute_traced` only. `ResultSet::to_rows` and the result check move outside the timed
     pass. Pre and post then time the same thing, so absolute figures compare again (not with
     Phase 24's post runs).
   - Item 0 adds a `--multi` variant flag. Post builds each table's three bitmap columns (`sel`,
     `half`, `f`) as one three-position index; pre has three single-column indexes (the pre code
     has no other form).
   - **Every post run runs `facet-sel` twice** (review round 1 M7): once without `--multi`
     (three single-column indexes, as pre) and once with it.
   - **Gates, every post run, on both:** the automatic choice's p50 ≤ 1.25 × the fastest forced
     path at every point on the row and column-primary tables (as Phase 24 exit 3). Forced
     `Bitmap` counts and the forced bitmap lookup p50 ≤ 1.15 × pre at every point (cost model
     1.0 ×). Without `--multi` this checks that the position refactor does not slow single-column
     indexes; with it, that positions do not slow the bitmap paths. The projection table is
     reported.
7. **Correctness:**
   - the full definition of done, including loom and `RIZZDB_LSM_TINY`;
   - **model differential:** the model's `lines` table gains a NOT NULL `Timestamp` column
     `placed` (review round 1 L4; `at` is nullable). The table also gains a facet index over
     `sku`, `qty` banded (`Int64`), `price` banded (`Decimal(12,2)`), `day` banded (`Date`) and
     `placed` banded (`Timestamp`). The column changes the generated histories, so **earlier model seeds no longer reproduce**
     earlier runs (accepted by the coordinator); a seed printed before item 9 is rerun at its
     own commit. The index is created
     and dropped by history ops (`CreateFacet`, `DropFacet`), next to the existing single-column
     `lines(sku)` and `lines(day)`. `FacetCounts` and `BitmapQuery` ops address positions. The
     model computes bands from its own rows with its own bound search. All three storages, and
     `RIZZDB_LSM_TINY`;
   - **crash loop:** in item 6 (review round 1 H3), the side table gains an `Int64` column `w`,
     and `side_v` becomes a two-position index `(v, w banded at [3, 10])`. After every recovery,
     the loaded-equals-fresh-build check runs **per position**: the recovered writer's bitmaps,
     D and latest codes at each position equal a fresh build's. Item 9 adds the facet-count
     check: `facet_counts_filtered` with a random filter on one position and a random band
     selection on the other equals the row store's counts. 200 seeds per storage, sync and 50 %
     async, in a `release-checked` campaign, with checkpoints writing v2 index files;
   - **loom:** the two-position variant of the per-row prune model (L5): a commit that changes
     position 0 and keeps position 1's band while position 1's prune installs. The superset rule
     and each position's exact-or-dirty state hold at every covered snapshot. Extended (review
     round 1 M5): a reader whose snapshot lies between the old and the new `lower` reads
     position 0, which the install did not prune. It has one of two outcomes (review round 2
     L1). If it captured the old root, the snapshot is covered and its counts are exact. If it
     captured the new root, the snapshot is below `lower`, so the read is `NotCovered`; never a
     wrong count;
   - **cross-check:** on a random history, a banded seven-position index and seven single-column
     indexes over client-maintained derived columns (the pre shape) give equal counts and equal
     per-position D after every commit.
8. **No regression** (same runs as exit 5): `lsm-reads` point by key cold and warm p50 ≤ 1.05 ×
   pre; key range of 100 blocks per op ≤ pre + 0.5; Phase 23 index kinds and Phase 24 fixed-cost
   kinds warm p50 ≤ 1.1 ×; `latency --storage lsm` commit p50 ≤ 1.1 ×; `explain` of Q1–Q3
   unchanged (golden).

## Scope

**In:** exits 1–8; ADR-0033; bands; multi-column bitmap indexes; per-position reads, planner
resolution and band selections; the format generation and index file v2; the e-shop's
`products_facets`, the in-stock selection and the removal of the derived columns; `facet-sel`'s
harness fix and multi-column variant; the model, crash-loop and loom extensions.

**Out:**
- **Range predicates on a banded column through its bands** (`price >= 1000 AND price < 3000`
  is the union of bands 1–2 when it is aligned to the bounds, and a superset with a recheck
  otherwise). That is planner work, left for P3's statistics and rewrite rules. Band selections
  are explicit in `FacetQuery`.
- **Bit-sliced or range-encoded numeric indexes** (arbitrary ranges without fixed bounds); see
  ADR-0033's alternatives.
- **Changing a definition's bounds in place.** A new definition is a drop and a create (a
  rebuild).
- Nullable facet columns, facets over ordered indexes, counts per value tuple (unchanged from
  Phase 24's scope).
- The query layer's fixed per-query cost and Phase 23's history p50 miss: Phase 25 and P3
  (decision 14 of Phase 24). Phase 24b reports history p50 and gates it for no regression.
- The kept-orphans disk leak (decision log row 22): Phase 25.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| Multi-column indexes, bands, stock band, in-stock selection, format generation | Phase 24 spec, "Deferred to Phase 24b"; decision 16 | Exits 1–5, items 1–10 |
| M3: no persisted form before its recovery rule | Phase 24 review round 1 | Exit 4, items 1, 5, 6 |
| M5: every site that reads an indexed value takes the band | Phase 24 review round 1 | Exit 1 (site table), items 3, 4b, 7, 8 |
| L5: the two-position loom variant | Phase 24 review round 1 | Exit 7, item 4c |
| L8: index-file type field and column width | Phase 24 review round 1 | Exit 4 (`column u32 \| type u8`) |
| `facet-sel` times `ResultSet::to_rows` in the timed pass | Phase 24 results, retro | Exit 6, item 0 |
| Count gates must name their normalization | Decision log row 23; Phase 24 retro | Every count gate of exit 5 is per operation or paced |
| Phase 23's paced history p50 miss | Decision log rows 18, 23 | Not carried: Phase 25 and P3; exit 5 keeps history p50 ≤ 1.1 × |

## Design

### Where the current code changes

| Today | Phase 24b | Notes |
| --- | --- | --- |
| `IndexKind::Bitmap { column }` (`crates/rizzdb-core/src/schema.rs:419`) | `IndexKind::Bitmap { columns: Vec<BitmapColumn> }`; `BitmapColumn { column, bands: Option<Bands> }`; `Bands` with `band_of` | About 20 match sites across five crates, which is mechanical |
| `put_index_def` / `get_index_def` (`crates/rizzdb-log/src/codec.rs:592`) | kind 1 with positions and bands; payload v5 | Exit 4 |
| `IndexRoot { bitmaps, dirty, dirty_by_ts, lower, rows }` (`index.rs:55`) | `IndexRoot { positions: Arc<[PositionRoot]>, lower, rows }`; `PositionRoot` is today's `bitmaps`, `dirty` and `dirty_by_ts` | One root cell, one capture |
| `IndexWriter { column, codes, latest, dirty_since, dirty_values, bits, expected_bits }` (`index.rs:477`) | the same fields per position in `PositionState`; the writer holds `Vec<PositionState>` plus the shared root and lifecycle | `apply_mutation` (`:677`), `unchanged` (`:957`), `names_column` (`:983`) loop over positions |
| `IndexShared::default: Value` (`:102`), `dirty_inserts`, `unchanged_skips` | per position: the default's band or value, and the counters | Measurement |
| Prune by index (`prune_index`, `:1721`; `PruneCursor`, `:547`) | prune by `(index, position)`; the cursor carries the position | One install publishes the one root |
| `index_file.rs` header (`:8–16`) | body v2 per position; rule X11; magic `NXIDX\0\0\x02` | Exit 4 |
| `FacetSelect { index, values }` (`crates/rizzdb-txn/src/facets.rs:27`), `counts: Vec<IndexId>` | `FacetSelect { index, position, values }`; `counts: Vec<IndexColumn>` | Captures keyed by index (`cardinality`, `:775`, keyed by position) |
| `plan.rs:273`: the lowest-id bitmap index on a column | the lowest `(index, position)`, unbanded | Banded positions never answer raw predicates |
| `rizzdb_query::FacetQuery` (`crates/rizzdb-query/src/facets.rs:38`) | plus `select_bands`, `count_bands`; `Fetch` and `Scan` evaluate bands | Exit 3 |
| E-shop: six `create_index` calls (`crates/rizzdb-bench/src/eshop.rs:550–562`); `price_band` patched by `price_stock` (`:719–722`) | item 0: plus `stock_band` and `f_stock_band`; item 10: one `products_facets`, derived columns gone | Exit 5 |
| `drop_column` refuses an indexed column (`crates/rizzdb-txn/src/ddl.rs:327–339`) | any position counts as indexed | Unchanged in kind |

### Types and interfaces

#### Core (`crates/rizzdb-core`)

```rust
/// Most columns of a bitmap index (ADR-0033 decision 1).
pub const MAX_BITMAP_COLUMNS: usize = 16;
/// Most bounds of a band definition: bands 0..=255 fit a u8.
pub const MAX_BAND_BOUNDS: usize = 255;

/// Strictly ascending bounds of one type (Int64, Decimal, Date or Timestamp; ADR-0033
/// decision 3). `Value` order is SQL order for these types (ADR-0026).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bands { bounds: Vec<Value> }

impl Bands {
    /// `InvalidSchema` unless 1..=255 strictly ascending bounds of `ty`, a bandable type, each
    /// with `ty.admits(bound)` (for `Decimal`: the column's scale, within its precision;
    /// review round 1 M6).
    pub fn new(ty: DataType, bounds: Vec<Value>) -> Result<Self>;
    pub fn bounds(&self) -> &[Value];
    /// The number of bounds `≤ v` (`partition_point`), `0..=len`.
    pub fn band_of(&self, v: &Value) -> u8;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapColumn { pub column: ColumnId, pub bands: Option<Bands> }

pub enum IndexKind {
    /// 1..=16 distinct live NOT NULL columns, each of a bitmap type (unbanded:
    /// `is_index_type`; banded: Int64, Decimal, Date, Timestamp).
    Bitmap { columns: Vec<BitmapColumn> },
    Ordered { columns: Vec<ColumnId>, unique: bool },
}
```

`IndexDef::bitmap(column)` builds today's one-column form, so tests and callers that build a
one-column index change in one place.

#### Engine and transaction API (`crates/rizzdb-txn`)

```rust
impl Engine {
    /// Today's form: one unbanded position.
    pub fn create_index(&self, name: &str, table: TableId, column: ColumnId)
        -> Result<(IndexId, Timestamp)>;
    /// Exit 2; refuses multi-column or banded definitions with `Unsupported` until item 5
    /// (carried rule M3).
    pub fn create_bitmap_index(&self, name: &str, table: TableId, columns: &[BitmapColumn])
        -> Result<(IndexId, Timestamp)>;
    /// Measurement, per position (`#[doc(hidden)]` as `index_dirty_inserts`).
    pub fn index_dirty_inserts_by_position(&self, i: IndexId) -> Option<Vec<u64>>;
    pub fn index_unchanged_skips_by_position(&self, i: IndexId) -> Option<Vec<u64>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IndexColumn { pub index: IndexId, pub position: u8 }

/// One position's condition: rows whose value (or band, for a banded position) is any of
/// `values`. For a banded position the values are `Value::Int64` band numbers.
pub struct FacetSelect { pub index: IndexId, pub position: u8, pub values: Vec<Value> }

pub struct FacetRequest {
    pub table: TableId,
    pub filters: Vec<FacetSelect>,
    pub selections: Vec<FacetSelect>,
    pub counts: Vec<IndexColumn>,
}
```

`BitmapScan`, `Estimate` and the `Txn` methods keep their Phase 24 signatures. `FacetCounts`
gains `pub bands: Vec<Option<Bands>>` (exit 3). A count over a banded position returns `(Value::Int64(band), rows)` in band order, without
zeros. Errors, in addition to Phase 24's: a position out of range, or a band number above the
position's band count, is `InvalidQuery`. Two selections on one position are `InvalidQuery`, and
so is a request that names one table column through two positions. In that last case two
positions bear on one column, as Phase 24's rule for two indexes on one column.

#### Query layer (`crates/rizzdb-query`)

```rust
impl FacetQuery {
    /// A selection of bands of a banded column (OR within, AND across, disjunctive).
    pub fn select_bands(self, column: &str, bands: Vec<u8>) -> Self;
    /// Count `column` by band.
    pub fn count_bands(self, column: &str) -> Self;
}
```

`select` and `count` resolve to the lowest `(index, position)` that holds the column unbanded.
`select_bands` and `count_bands` resolve to the lowest one that holds it banded. A column with
no such position makes the automatic choice `Scan` and a forced `Bitmap` or `Fetch` an
`InvalidQuery`. A band selection or count on a column that no index bands is `InvalidQuery`
on every path, because the scan path has no bounds to use. The `Scan` and `Fetch` paths compute
bands with the definition's `Bands::band_of`.

### Data formats

One format generation, gated as in Phases 22 and 23: `MANIFEST_V5_MAGIC`
(`crates/rizzdb-log/src/manifest.rs:32` is V4), WAL `SEGMENT_FORMAT = 6`
(`crates/rizzdb-log/src/wal.rs:26`), payload `FORMAT_VERSION = 5`
(`crates/rizzdb-log/src/codec.rs:19`), index file magic `NXIDX\0\0\x02`
(`crates/rizzdb-log/src/files.rs:80`). The previous generation is refused with `Unsupported`, and
nothing is deleted.

- **`CreateIndex`, kind 1:** `count u8` (1–16), then per position `column u16 | band_count u8
  (0 = unbanded) | band_count × value` (codec tagged, `put_value`). The decoder checks structure
  only (counts, tags). The catalog checks the semantics (distinct live columns, types,
  ascending bounds admitted by the column's type), as for kind 2. A logged `CreateIndex` that
  fails those checks at catalog replay is a corruption error of the log, as an invalid kind 2
  is today, not a skipped index (review round 1 M6; test).
- **Index file body v2:**

  ```text
  written_at u64 | index u32 | table u32 | next_sequence u64 | schema_columns u32
  lower u64 | rows u64 | position_count u8
  position_count × {
    column u32 | type u8 | band_count u8 | band_count × value
    value_count u32, then value_count × { value (codec tagged) | bitmap }   // ascending
    dirty bitmap
  }
  ```

  A banded position's values are `Int64` band numbers in `0..=band_count`. X1–X10 apply per
  position, with these changes (review round 1 M3):
  - **X2:** the footer `count` is `Σ value_count` over the positions.
  - **X5:** at a banded position every value has the `Int64` tag and lies in `0..=band_count`,
    strictly ascending.
  - **X6:** at a banded position `value_count ≤ min(code limit, band_count + 1)`.
  - **X11:** `position_count`, and each position's column, type and bands, equal the definition at
    the entry's catalog state.
- No other format changes: run headers, the manifest LSM entry and the WAL record framing stay
  as Phase 23 left them.

### Algorithms

#### Apply

For each mutation of the indexed table, in `IndexWriter::apply_mutation`:

1. A patch whose slots name none of the index's columns is unchanged at every position. No image
   is read.
2. Otherwise, per position `p`, in order (review round 1 H2):
   1. **A patch that does not name `p`'s column:** `p` is skipped. There is no comparison, no
      `dirty_since` refresh, no `dirty_by_ts` move and no skip counted. This holds whether or
      not the row is in `D_p`.
   2. Otherwise the new code is the after-image's value of `p`'s column, or its band if `p` is
      banded (`IndexShared::default[p]` for a short row). A delete has none. If the row is
      outside `D_p` and `latest_p(seq)` is known and equals the new code, `p` skips and counts an
      unchanged skip. Otherwise `p` applies as today.
3. The writer counts one apply per commit record, whatever its positions did. It publishes the
   root once per commit, copying only the touched positions' maps.

The exactness argument of ADR-0031 holds per position. The superset rule (ADR-0008) holds per
position over its codes. A band is a function of the visible value, so "the row's bit is
exactly its latest band" is the same statement as for a value.

#### Build, replay and settle

- The handover build (`IndexBuild`) scans the table once at `Tb` and inserts each row into every
  position. Its catch-up runs through `apply_mutation`.
- `replay_exact` and `settle_loaded` run per position. `replay_exact` applies step 2.1's test
  first (a patch that does not name `p`'s column leaves `p` untouched). Each resolves the patch
  slot or the stored value to a band where the position is banded (M5). A loaded writer's `UNKNOWN` latest values
  are per position.
- An exhausted code table at any position disconnects the whole index (one lifecycle). The
  rebuild then rebuilds every position (known limit).

#### Prune

The index task's size trigger is per position: `|D_p|` above `max(PRUNE_TRIGGER_MIN, rows / 8)`.
A prune pass works on one position. It selects that position's batch from its `dirty_by_ts`,
captures keep-sets whose retained values are mapped to that position's bands
(`row_keeps_bounded`), and installs into the one root. The cursor is `(position, PruneCursor)`.
Two positions' installs never interleave within one install. A commit between them publishes the
root with both positions' current state.

**`lower` and `pruned_at` are index-wide** (review round 1 M5). The root has one `lower`, and an
install of position `p` raises it for every position. That is sound: raising `lower` only
narrows coverage, and a position that was not pruned still holds a superset valid at every
snapshot at or above the new `lower`. The keep-sets' `pruned_at` (`index.rs:232`) is the
authority's prune point, which is one per table, so all positions of one index read it alike.

#### Reads

Phase 24's filtered-count, bitmap-scan and candidate algorithms are unchanged, with "index"
read as "position": `S_s` is the union of a position's value bitmaps. `X` is `W` and the union
of every involved position's D. A recheck evaluates each fetched or own row by band at banded
positions. Each index is captured once (`facet_root_captures` counts captures), so one request
over seven positions of one index makes one capture.

### Concurrency

There is no new lock or publication point. The writer stays in the commit section (ADR-0016),
and one root cell per index is published by the commit or a prune install. Readers capture each
involved index's root once, lock-free. Several positions in one root are always one commit's
state, which is stronger than Phase 24's per-index rule needs (ADR-0032 decision 3). The prune
of position `p` reads keep-sets outside the section as today, and installs `p` only, raising the
index-wide `lower`. The loom model of exit 7 checks that position `q ≠ p` is never changed by
`p`'s install, and that a reader whose snapshot lies between the old and the new `lower`
reads `q` exactly from the old root or gets `NotCovered` from the new one (review round 2 L1).

### Measurement

- **Item 0** (bench only, before the pre runs; no engine behaviour change):
  - the e-shop's `stock_band` column (appended after `attrs`, so the other column ids stay),
    patched by checkout and restock; about 10 % of products loaded with stock 0 (decision 12);
    the index `f_stock_band`; the in-stock selection in 50 % of
    facet queries (drawn after Phase 24's draws, so the earlier shape is kept). The emulation
    oracle test (`facet_emulation_equals_a_scan_oracle`) and the hand-computed test gain the
    selection;
  - report lines: `facet roots captured/op`, from a new measurement counter
    `IndexStats::facet_root_captures` (Relaxed; the one engine change, as Phase 24's
    `LsmStatus::row_blocks`); `facet dirty inserts per op`, giving price per price change and
    stock per stock-changing commit; the per-position dirty and skip lines (pre: one per
    index);
  - **the `facet-sel` harness fix** (exit 6), and the `--multi` flag (pre: refused, because the
    pre code has no multi-column index; the suite adds the `--multi` run only from
    `p24b-post-1`, through `RIZZDB_FACET_SEL_MULTI=1`);
  - the suite stays `facets` (`scripts/bench/gce-startup.sh:88`). With
    `RIZZDB_FACET_SEL_MULTI=1`, a sixth command runs `facet-sel --multi` into
    `facet-sel-multi.txt` after the unchanged `facet-sel`.
- **Runs:** `p24b-pre-1..3` at item 0's commit, with Phase 24b's workload (out-of-stock
  products, stock band, in-stock selection), and `p24b-post-1..3` at item 10's commit. Gated
  figures are medians of three against medians of three. The deterministic lines hold in each
  post run. A paced run with fewer than 2 000 facet or history samples is repeated with a longer
  `--seconds`.
- **Suite** (decisions 13–14): `facets` unchanged, with `facet-sel`, `lsm-reads` and
  `latency` kept.
- **Kernel:** recorded per run. If a post run's kernel differs from the pre runs', one control
  run of the pre commit is made before the gates are read (decision log row 16).
- **Cost:** Phase 24's runs took 14.6–17.1 minutes (`facet-sel` 4.6–6.8 of them). Pre runs
  `facet-sel` once, so expect 15–18 minutes and about $0.5. Post runs it twice (exit 6), so
  expect 22–25 minutes and about $0.65. Three pre and three post runs cost about $3.5, and one
  control run about $0.5. **Budget $4.0**, under the delegation's $5 at once. A run beyond the
  budget is stopped and asked about.
- **Results** go to `docs/archive/experiments/phase-24b-results.md`, with Phase 24's post medians
  alongside.

#### Cost model of the facet operation

Phase 24's post facet is 0.90 ms p50 paced: about 290 container `and_len`s, the filter and
selection operations, and about 3 rechecked rows. Phase 24b leaves that work as it is: the
same values per counted position and the same dirty rows. The bitmap of band 1 of `stock`
holds about 90 % of the rows (decision 12), so the in-stock selection costs about 4 chunk
intersections with bitmap containers, the same cost as Phase 24b pre's `f_stock_band`. It saves about five root captures
(an `Arc` load and a coverage check each, ≲ 0.2 µs) and five validations. Expected ratio 0.95–1.0
×. The gates (p50 1.1 ×, p99 1.25 ×) are no-regression gates.

#### Cost model of the applies and the WAL

`p24-post-1` paced: 2 127 checkouts and 1 055 price_stock in about 8 500 commits (71/s × 120 s),
so about 0.37 of commits touch `products`. Phase 24 reports 2.17 applies per commit with six
indexes (0.36 × 6). Pre adds a seventh index, for about 2.5. Post has one index, for about 0.36.
That is 0.14 ×, gate 0.2 ×. WAL: at `p24-post` a products patch slot of one `Int64` costs about 11
bytes (`column u16`, tag, 8 bytes). Pre adds a `stock_band` slot to every stock patch, and post
removes both derived slots. With about 1.4 stock or price patches per products commit, post
saves about 15 bytes a products commit, about 5–6 bytes a commit against 206 + pre's addition:
0.95–0.98 ×. Reported, not gated: the difference comes from the schema (decision 11).

#### Cost model of the stock band

Stock starts uniformly in 50–500 (`eshop.rs:305`) for about 90 % of products and at 0 for the
other 10 % (decision 12). A checkout decrements by 1–3 per line and skips a line whose quantity
exceeds the stock (`:640`), so an out-of-stock product is never decremented, and a decrement
crosses only when it reaches exactly 0. A restock (half of price_stock, +10–100) crosses when it
hits a product at 0. Products are drawn by Zipf 1.1 over 200 000 products for carts and restocks
alike. Restocks add more units than checkouts remove (about 2 units a line), so in-stock products
rarely reach 0. Paced at `p24-post`'s mix, a run makes about 530 restocks and 2 130 checkouts.
About 10 % of restocks hit an out-of-stock product early in the run, fewer later as hot ones are
restocked, so expect 30–55 crossings in about 2 650 stock-changing commits: **0.01–0.02 per
commit, gate 0.05**. An unbanded `stock` index would dirty on every stock change (≈ 1.0). The
in-stock selection keeps about 90 % of the rows.

#### Cost model of `facet-sel` on positions

A position's bitmaps, codes and D are today's per-index structures. Only the capture (one
instead of three) and the root's position indirection differ, which is negligible against the
fetches above 0.1 %. Expected 1.0 ×, gate 1.15 × on the forced bitmap paths.

### References

Read for this draft (not in `refs/`); the reviewer should check the citations:

- **Range facets with fixed bounds:** Lucene `LongRangeFacetCounts` and `RangeFacetCounts`
  (`lucene/facet/src/java/org/apache/lucene/facet/range/`); Elasticsearch's `range` aggregation;
  Solr's `facet.range`. All count values into predefined ranges at query time. Phase 24b
  materializes the range as the position's value, so the count is a bitmap length.
- **Bit-sliced indexes** (O'Neil and Quass, "Improved Query Performance with Variant Indexes",
  SIGMOD 1997), with Pilosa/FeatureBase's BSI fields as an implementation, as the alternative for
  arbitrary ranges (ADR-0033).
- Phase 23's format generation (`docs/archive/phases/phase-23-ordered-secondary-indexes.md`, "Data
  formats") as the pattern for the gate and its fixtures.

## Test plan

Each exit's tests are listed with the item that adds them. **Oracles are independent of the
implementation:** the scan oracles and the model compute bands with their own bound search, and
disjunctive counts with their own loops. The golden bytes are written by hand.

- **Core** (`rizzdb-core`, exit 1): `Bands::new` validation (empty, 256 bounds, unordered, equal,
  wrong type, `Float64`, `Text`, a `Decimal` bound of the wrong scale, one beyond the column's
  precision); `band_of` at, below and above every bound for each type
  (proptest against a linear search); `IndexDef` validation (0 or 17 columns, a duplicate, a
  nullable or dropped column, a banded `Text`).
- **Codec and formats** (`rizzdb-log`, exit 4): golden bytes of kind 1 with one, seven and banded
  positions; the decoder refusing a count of 0, 17 or an unknown band tag; format-gate tests
  for the v4 manifest and the format-5 segment (refused, nothing deleted); a v1 index file
  under a v5 manifest (X1, rebuilt); newer formats refused; catalog replay of a logged
  `CreateIndex` with bad bands (a corruption error).
- **Writer** (`crates/rizzdb-txn/src/index.rs` tests, exits 1–2): the dirty-on-change model per
  position and by band (proptest, three storages); `check_rules` per position after every
  commit; one apply per commit; the per-position patch rule (a stock patch on a price-dirty row
  leaves `D_price` and `dirty_since` unchanged, live and in replay); the M5 site table's tests;
  a cross-band patch replayed through a loaded writer equal to the live apply; a prune over band-crossing versions; per-position triggers; code exhaustion
  at one position disconnecting the index and its rebuild; `build_rows_read`.
- **Index file** (`index_file_tests.rs`, exit 4): a one-position v2 file round-trips (item 2);
  a seven-position banded file round-trips (item 6); the loaded writer settles to a fresh build;
  one corruption test per rule X1–X11, including the footer sum and the banded X5 and X6.
- **Engine, per storage** (`crates/rizzdb-txn/tests/facets.rs`, exit 3): the filtered-count
  property test over positions of one and two indexes with own writes, against the scan oracle;
  rows-fetched counter cases (a price crossing dirties only the price position);
  `facet_root_captures` equal to 1 for a seven-position request; errors; reopen with a v2 file;
  the persistence-order tests (refused before append; logged and unpersisted, kind 4 across a
  checkpoint and a reopen, rebuilt at open);
  the cross-check against single-column indexes over derived columns (exit 7).
- **Query** (`rizzdb-query`, exit 3): resolution to the lowest unbanded `(index, position)`; a
  banded position never answering a raw predicate; `select_bands` and `count_bands` on the three
  paths equal (property test, filters on counted columns included); `FacetCounts::bands`;
  `explain` and `explain_facets` goldens with positions, a non-first position included; Q1–Q3
  unchanged.
- **Model differential** (`tests/model`, exit 7): `CreateFacet` and `DropFacet` ops for the
  `lines` facet index (`sku`, `qty` banded, `price` banded, `day` banded, `placed` banded); `FacetCounts` and
  `BitmapQuery` over positions; the coverage count requires each kind at least 5 times on the
  fixed seed set (Phase 24 item 1's deterministic count).
- **Crash loop** (`crates/rizzdb-bench/src/crash.rs`, exit 7): item 6 adds the two-position
  `side_v` with `w` banded and the per-position loaded-equals-fresh-build check after every
  recovery; item 9 adds the facet-count check; the campaign as exit 7.
- **Loom** (exit 7): the two-position prune variant, with the reader between the old and the new
  `lower`.
- **If decision 10 cuts multi-column** (review round 1 L2): the test-only multi-column entry and
  the tests of items 4a–4c stay in CI, so the position code that ships with one position stays
  exercised with several.
- **E-shop** (`tests/eshop.rs`, exit 5): item 0's emulation with the in-stock selection against
  the scan oracle; item 10's engine call equal to the emulation (which computes bands from
  `price` and `stock` on the fetched rows); `check_stock`; a patch-size test of the post price
  and stock patches (one slot each).
- **`facet-sel`:** `facet_sel_completes_at_small_scale` with and without `--multi` (the post
  suite runs both, exit 6), and a check
  that the timed pass excludes `to_rows` (a counter of untimed conversions).

## Decisions

These are taken by agent judgment under the P2 delegation unless marked, and are to be
summarized in a P2 decision log row on approval.

1. **One root, one writer, one dirty set per position** (ADR-0033 decision 2), as the Phase 24
   stub says. A shared D would make every price change a recheck for color counts.
2. **Bands are the position's value** (ADR-0033 decision 3): band numbers are what the bitmaps,
   codes, D and counts hold. Rows are never stored with the band, and a band is recomputed from
   the column at every site that reads a value (M5).
3. **Bands answer only band selections and counts.** A raw predicate on a banded column is never
   answered by its bands (known limit; P3).
4. **Bands first, then positions** (work-item order). Items 1–3 land bands on one-position
   indexes, so the in-stock band and the e-shop's derived-column removal are reachable even if
   the multi-column items have to be cut (decision 10). The format generation (item 2)
   already carries `count` and per-position fields, so a cut needs no second generation: the
   decoder would refuse `count > 1` with `Unsupported`.
5. **The pre e-shop gets `stock_band` and the in-stock selection** (item 0), so pre and post do
   the same logical work: the derived-column pattern `price_band` already uses, against bands.
   Post drops both derived columns (decision 11).
6. **Count gates per operation or paced** (decision log row 23).
7. **`facet-sel` is reused**, with the harness fix before the pre runs and a multi-column variant
   in post. The planner's estimate and fetch code change to positions, and the e-shop has no
   lookup gate.
8. **`IndexKind::Bitmap { columns }` replaces `{ column }`** (one form; about 20 mechanical match
   sites), instead of a third kind. This follows the stub, and one code path serves single- and
   multi-column indexes.
9. **No other format changes**, and the generation pattern is Phase 23's.

10. **No split; a projected-total cut rule at the checkpoint after item 4c** (draft open question 1;
    coordinator, 2026-11-18; restated by review round 1 H1).
    - **Why no split:** a split needs a second pre/post pair (about $3 on GCP) and a second or
      staged format generation, so the phase is kept whole and measured once.
    - **The honest estimates** already include Phases 23–24's overrun: the non-mechanical
      estimates at the 2.9 × ratio, plus the mechanical lines at 1 × (about 100 for the
      `IndexKind::Bitmap` match sites in item 1 and about 200 for the format fixtures in item 2,
      after Phase 23 item 1's 189 inserted lines). Nothing is filtered from the count. Items 1–4c:
      ≈ 1 700 non-mechanical × 2.9 + 300 mechanical ≈ **5 230** inserted lines (review round 2
      H1; round 1's 4 400 miscounted the non-mechanical lines). Whole phase: ≈ 10 200–12 100,
      upper end **12 100**.
    - **The measurement**, at the review checkpoint after item 4c (the prune item, which the
      reviewer called "4b" before M8's split): `A` is the insertions in
      `git diff --shortstat <item 0's last commit>..<item 4c's last commit> -- crates/`, review
      fixes included. The projection is `A ÷ 5 230 × 12 100`.
    - **The rule:** if the projection exceeds 1.2 × 12 100, about **14 500**, multi-column support
      is cut and bands ship on single-column indexes (that is, if `A` exceeds about 6 270):
      - item 5 enables banded one-column DDL only, and multi-column definitions stay refused with
        `Unsupported` before the append;
      - the codec and the file decoder refuse `count > 1`;
      - item 7 keeps one capture per index;
      - item 9's model and crash-loop indexes stay one-column, banded;
      - item 10's e-shop post is seven single-column indexes with `price` and `stock` banded and
        the derived columns dropped.

      Exit 2's one-apply and one-capture gates and exit 5's `facet roots captured/op` and
      `index apply/commit` gates are then recorded as cut, not missed. The position code of items
      4a–4c stays, with its tests in CI (L2). The coordinator names the later phase in the
      decision log. At or below 14 500 the full scope continues. The count and the outcome go in
      an implementation note.
    - **Expected outcome, stated before the data:** at the expected 2.6–3.1 × ratio, `A` is about
      4 700–5 600, the projection about 10 900–13 000, and **the rule does not fire**. It guards
      against an overrun beyond Phase 23's: it fires only when items 1–4c run about 20 % past
      their honest estimate, about 3.5 × the non-mechanical estimate.
11. **Post drops the derived `price_band` and `stock_band` columns** (draft open question 2;
    coordinator). The schemas then differ by two `Int64` slots per row and one slot per price or
    stock patch. Every write-side gate is therefore per operation (dirty inserts per change,
    applies per commit), and WAL bytes per commit are reported, not gated, with the schema
    difference stated next to them.
12. **About 10 % of products load out of stock, in pre and post** (draft open question 3;
    coordinator). The in-stock selection then removes about 10 % of rows instead of almost none.
    Pre is measured at item 0's commit with this workload, so both sides match. It is a
    **workload change against Phase 24's figures** (and every earlier phase's e-shop), recorded in
    the results; no gate compares across it.
13. **`facet-sel` stays in the suite** (draft open question 4; coordinator), as exit 6.
14. **`lsm-reads` and `latency` stay in the suite** (draft open question 5; coordinator), as
    exit 8's no-regression record.

15. **Decision log row** (added as row 24 on approval) (review round 1 L7; draft): "24b / spec | Phase 24b
    spec approved after two agent review rounds; ADR-0033 accepted: bitmap indexes over 1–16
    columns with one root, one writer and one dirty set per position (patch rule per position);
    numeric bands as a position's value (Int64, Decimal, Date, Timestamp; 1–255 bounds); one
    format generation (manifest v5, segment 6, payload 5, index file v2); size above L, not
    split (a second pre/post pair ≈ $3); projected-total cut rule after item 4c (`A ÷ 5 230 × 12 100` above ≈ 14 500);
    e-shop pre gains `stock_band` and 10 % out-of-stock products, post one `products_facets`
    without derived columns; count gates per operation | … | Phase 24b spec, ADR-0033"."

## Open questions

None. The draft's five were decided by the coordinator on 2026-11-18 (decisions 10–14).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-24b/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately.
**Review rounds after items 0–1, 2–3, 4a–4c, 5–6, 7–8 and 9–10** (review round 1 M8), with
the correctness-critical items 4b, 4c and 6 at `ultra`. Phase 24's retro found that reviews
turned up coverage gaps more often than logic errors, so each round also checks that every
acceptance test exists and fails without the change.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Bench pre shape: about 10 % of products out of stock, `stock_band`, `f_stock_band`, in-stock selection, report lines per op, `IndexStats::facet_root_captures`; `facet-sel` harness fix and `--multi` flag (refused pre); runs `p24b-pre-1..3` | Emulation-vs-oracle and hand-computed tests with the selection; `facet_sel_completes_at_small_scale`; dry run of the suite; pre runs in the bucket with kernels; `check_stock` with out-of-stock products | Phase 24 closed | Implemented (note 1; pre runs pending) | |
| 1 | Core: `Bands` (with `admits`), `band_of`, `BitmapColumn`, `IndexKind::Bitmap { columns }` (about 100 mechanical lines, counted), `IndexDef` validation; `create_bitmap_index` refusing multi-column and banded definitions before the append (M3) | Core tests, Decimal scale and precision included; refusal-before-append test (the WAL holds no `CreateIndex`); full DoD | 0 | Implemented (note 2) | |
| 2 | Format generation: `MANIFEST_V5_MAGIC`, `SEGMENT_FORMAT = 6`, `FORMAT_VERSION = 5`, `NXIDX` v2 magic; kind 1 with positions and bands in the codec; **the full v2 index-file body with `position_count = 1`** (footer sum, X5, X6, X11; M2, M3); refusal of v4 and of newer formats (a newer segment only with a valid format-6 header CRC; round 2 M1, torn-header test); a v1 index file rebuilt (M1); catalog replay of bad bands as a corruption error; fixtures (about 200 lines, counted) | Golden bytes; format-gate tests (nothing deleted); v1-file rebuild test; one-position round trip and corruption tests; full DoD | 1 | Implemented (note 3) | |
| 3 | Bands in the writer, one position: every M5 site of the writer and its readers (exit 1's table), defaults by band, dirty on change by band; test-only entry | Exit 1's tests, one per site | 2 | Implemented (note 4) | |
| 4a | Positions in the root: `PositionRoot`, `IndexRoot { positions, lower, rows }`, readers adapted, index-wide `lower` | Every existing index test passes on the one-position root; root heap bytes per position | 3 | Implemented (note 5) | |
| 4b | Writer per position: `PositionState`, one apply, the per-position patch rule (H2) live and in `replay_exact`, per-position D and counters, one build scan; test-only multi-column entry | Exit 2's writer tests; the stock-patch-on-price-dirty-row test; `build_rows_read`; one apply per commit; `check_rules` per position | 4a | Implemented (note 6) | |
| 4c | Prune per position: triggers, cursor, keep-sets by band, install into the one root raising the index-wide `lower`; loom two-position variant with the reader between lowers (M5); **the cut checkpoint** (decision 10) | Per-position prune tests; band-crossing keep-sets; loom; the projected total and the outcome in a note | 4b | Implemented (note 7) | |
| 5 | DDL: multi-column and banded `create_bitmap_index` logged, unpersisted (`persistable = false`, so `decide_capture` returns `RebuildRequired`: kind 4 at checkpoints, no `.idx`), rebuilt at open (M4, round 2 M2); `drop_column` by any position | Regular and help checkpoint, then reopen (kind 4 entry, no file, counts equal); full DoD | 4c | Implemented (note 8) | |
| 6 | Index file v2 for several positions and banded positions: lift the one-position rule and `persistable` for both (round 2 L3); loaded writer per position; **crash loop: side table `w`, two-position `side_v`, per-position loaded-equals-fresh-build check after every recovery** (H3) | Seven-position round trip; settle equals a fresh build; X1–X11 corruption tests; recovery tests; a local campaign of the crash loop | 5 | Implemented (note 9) | |
| 7 | Reads over positions: `FacetSelect`/`IndexColumn`, one capture per index, band rechecks (`evaluate`/`meets`), `facet_plan` band validation, estimates by position, `FacetCounts::bands`; `Reader` methods | Exit 3's engine property test against the band oracle; capture counter; errors | 6 | Implemented (note 10) | |
| 8 | Query: `(index, position)` resolution, `select_bands`/`count_bands`, band evaluation in `Counter::fold` and on `Fetch`/`Scan`, `explain` (non-first position golden) | Exit 3's query tests; goldens; Q1–Q3 unchanged | 7 | Implemented (note 11) | |
| 9 | Model and crash loop: `lines.placed` and the `lines` facet index with four banded types, `CreateFacet`/`DropFacet`, position ops; the crash loop's facet-count check over `side_v`; cross-check test | Exit 7's differential and campaign (1 200 runs); cross-check | 8 | Implemented (note 12) | |
| 10 | E-shop post: `products_facets` with Decimal price bounds, derived columns dropped (column ids shifted), band selection and counts; the suite's `--multi` run | Post-equals-emulation; `check_stock`; patch-size test; exit 5's deterministic lines locally | 9 | Implemented (note 13) | |
| 11 | Measurement: `p24b-post-1..3` (and a control if the kernel changed); `docs/archive/experiments/phase-24b-results.md` | Exits 5, 6 and 8 met, or each miss recorded and taken back to design | 10 | Done (note 14; two misses recorded) | |

**Size.** Estimates, mechanical lines included: 0 about 300; 1 about 350 (100 mechanical); 2
about 550 (200 mechanical); 3 about 300; 4a about 250; 4b about 250; 4c about 300; 5 about 250;
6 about 400; 7 about 350; 8 about 300; 9 about 300; 10 about 200. That is ≈ 4 100 lines,
≈ 3 800 of them non-mechanical. Items 1, 2 and 6 run above the 500-line item guide only through
their mechanical lines or the crash-loop addition. Phase 23 inserted 10 432 lines in `crates/`
against ≈ 3 400 estimated (3.1 ×), and Phase 24's items (`9109f85..412cd30`) inserted about 7 400
against ≈ 2 900 (2.6 ×). At those ratios on the non-mechanical lines, plus the mechanical ones at
1 ×, Phase 24b inserts about **10 200–12 100 lines**, above L (decision log row 19's precedent;
decision 10). Most of the multiplier came from tests and review fixes, and this spec's test plan
is at least as large, so the lower ratio is not assumed.

## Risks

- **Size above L.** The bands-first order and decision 10's projected-total cut rule after 4c
  bound the damage; the rule fires only on an overrun beyond Phase 23's.
- **The writer refactor is correctness-critical.** The prune's keep-sets, `dirty_since` and the
  loaded writer's settle are the code that Phase 7c, 11 and 14 made exact. Items 4b, 4c and 6
  are reviewed at `ultra`, and the loom and model extensions land with them, not after.
- **Format churn.** A generation bump touches every fixture of Phases 22–23. Item 2 lands it
  alone, before any behaviour change.
- **No-regression noise.** Phase 24's warm point by key passed at 1.045 × against 1.05 × while
  untouched. A miss on an untouched path is checked against a control run before it is read as a
  regression.
- **The cache matters more than the model** (Phase 24, decision log row 20). A seven-position
  root is no larger than seven roots, but the index's representation bytes are reported in case
  one root's maps change the cache's behaviour.
- **Harness changes under a gate** (Phase 24 retro). The `facet-sel` fix lands in item 0,
  before pre, and is reviewed with it.

## Known limits

- A banded position does not answer equality or range predicates on the raw column, aligned or
  not (P3).
- Bounds are fixed per definition. A change is a drop and a create.
- In the e-shop, the in-stock selection keeps about 90 % of the rows (decision 12): it exercises
  the banded path and removes rows, but it is not selective.
- One lifecycle per index: a disconnect or code exhaustion at one position rebuilds every
  position. That costs one table scan, the same as today's single-column rebuild, but it takes
  every facet count off the bitmap path while it lasts.
- A column appears at most once per index, so a raw and a banded position on one column need two
  indexes.
- The selectivity estimate is still the smallest condition's cardinality (Phase 24).
- **`lower` is index-wide** (review round 2 L2). A prune of one position raises coverage's lower
  bound for every position, so an old snapshot can lose bitmap coverage of a position that was
  never pruned. It then falls back to the scan (or gets `NotCovered` on a forced path) earlier
  than with separate single-column indexes.
- `Float64`, `Text` and nullable columns are not bandable.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

1. **Item 0.** One engine change, a measurement counter; the rest is bench code.
   - **`IndexStats::facet_root_captures`** (Relaxed, `crates/rizzdb-txn/src/index.rs`): counted
     in `Txn::facet_sets` (`crates/rizzdb-txn/src/facets.rs`), once per involved index and
     call, after its capture. Every reader that builds facet sets counts:
     `facet_counts_filtered`, `bitmap_scan`, `facet_candidates` and their `try_` forms. The
     estimates' captures stay in `estimate_captures`, and `Txn::facet_counts` (the unfiltered
     single-index call) is not counted. Test: `bitmap_scans_and_candidates_equal_a_scan_oracle`
     (`crates/rizzdb-txn/tests/facets.rs`, three storages) checks two bitmap scans capture
     `2 ×` the distinct condition indexes and a facet request the distinct indexes of its
     filters, selections and counts.
   - **E-shop pre shape** (`crates/rizzdb-bench/src/eshop.rs`): `stock_band` (`Int64`) is
     appended after `attrs` as column 20, so `stock` stays column 8 and the other ids stay.
     It is the band of `stock` under `[1]` (`stock_band(stock) = stock ≥ 1`). Checkout and
     restock patch it with `stock`, always both slots, as `price_stock` always patches
     `price_band` with `price`. The checkout's stock patch is therefore 47 bytes, not 36
     (`the_stock_decrement_patch_is_36_bytes` checks both). The seventh index is
     `f_stock_band`, created last, so `Eshop::facet` is `[IndexId; 7]` and every per-index
     report line has seven entries, in the order brand, category, color, size, material,
     price_band, stock_band.
   - **Out of stock** (decision 12): each product is out of stock with probability 0.1, drawn
     from a generator of its own, `ChaCha8Rng::seed_from_u64(seed ^ 0x0057_0c4b)`, one draw
     per product in id order. `product_row` still makes its stock draw and then uses 0, so
     every other column has Phase 24's values for the same seed. Checkout skips such
     lines already (`stock < qty`). `check_stock` now also checks that no stock is negative
     and that `stock_band` is the band of `stock` for every product. The smoke test
     checks that 60–140 of 1 000 products load out of stock.
   - **In-stock selection:** `FacetDraw::in_stock`, drawn with probability 0.5 from a
     generator of its own per client, `ChaCha8Rng::seed_from_u64((seed ^ 0x0001_5700_c4b5) +
     client)` (`draw_facet` takes it as a third argument). Each client's main generator
     therefore makes Phase 24's draws and operation sequence for the same seed (review of
     item 0). `facet_of` adds `select("stock_band", [1])` after the other selections,
     and `facet_emulated` fetches `stock_band` too and drops out-of-stock rows before every
     count, since the selection is on no counted column. `facet_emulation_equals_a_scan_oracle`
     adds the selection to its oracle, with the band derived from `stock` (`stock ≥ 1`), and
     asserts that the stored `stock_band` agrees with it for every product. It checks two
     things: 100–200 of the 300 draws have
     it, and on more than 10 queries the selection lowers `matched`. Its every-selection
     queries set it. `facet_emulation_matches_hand_computed_counts` makes product 1 out of
     stock and checks literal counts for the same query with the selection.
   - **Report lines** (`render`), all over the measured window, as `commits`:
     - `facet dirty inserts per op: price_band P per price change (I of N), stock_band S per
       stock-changing commit (I of N)`. A *price change* is a committed `price_stock` that
       was not a restock. A *stock-changing commit* is a committed checkout (it sold at least
       one line) or a committed restock. Both are counted at commit, and their window
       deltas are sampled with the dirty-insert counters. Post (item 10) reads the price and
       stock positions' counters into this line.
     - `facet roots captured/op: R (C captures in the window, one per facet_global op taken
       off, over N facet ops)`: `(Δ facet_root_captures − facet_global ops) / facet ops`.
       `facet_global` counts one index (one capture) in pre and post. The counter is
       engine-wide, so an operation that straddles a window edge can be counted on one side
       only: at most one per client at each edge, out of thousands of operations.
       **Decision B (coordinator):** exit 5's "exactly 1.0" gate is read rounded to two
       decimals; the window-edge effect was about 0.3 % in a short paced run.
     - **`--ops` mode** (review of item 0): every counter is sampled before the clients start
       and after they are joined, so the window is the whole run. `EshopReport` gains
       `facet_roots_expected`, the indexes the recorded facet requests name (pre: five, plus
       brand and the stock band when drawn) plus one per `facet_global`. Test
       `ops_mode_counts_every_facet_root_capture` (`tests/eshop.rs`, 2 clients × 600
       operations) asserts the captures equal it exactly, the per-op value equals the exact
       quotient, and lies in 5.7–6.3 (6.035 on its seed). **Deviation from the review's
       wording:** the brand and in-stock draws are random, so 200 facet operations do not
       round to 6.00. The exact check is the equality with the named indexes.
     - `facet NotCovered fallbacks: 0 of N`: `facet_of` asserts `FacetPath::Bitmap`, so a
       fallback aborts the run. The line records the facet operations that ran without one
       (exit 5, round 2 L2). **For item 10:** the line holds only because `facet_of` asserts
       `FacetPath::Bitmap` and a client panic aborts the run, so item 10 must keep that
       assert.
     - `in-stock fraction (stock_band = 1 over products, after the run)`: band 1's count
       over both bands' counts, from `Txn::facet_counts` on `f_stock_band` after the window.
       This is the share of products the selection keeps (cost model ≈ 0.9). It is not
       measured per query. **For item 10:** `f_stock_band` goes away, so post counts the
       stock position's bands with the same definition (band 1 over band 0 + band 1).
   - **`facet-sel` harness fix** (exit 6, `crates/rizzdb-bench/src/experiments.rs`):
     `SelQuery::timed` times only `execute_traced` or `rizzdb_query::facets` and returns the
     elapsed time with the unconverted answer (`SelAnswer`). The timed and warm-up passes
     drop the answer without converting it. Review of item 0: each timed pass checks its
     answer's path after the elapsed time is recorded, outside the timed span (a forced path
     without a fallback; the automatic choice's path equal to its check pass's). Warm-up
     passes do not check. Only the three untimed check passes per sweep and point convert to
     rows
     (`SelAnswer::into_rows`, counted in `facet_sel_conversions`).
     `facet_sel_completes_at_small_scale` checks the count is exactly three per point. The
     run prints a `facet-sel timing:` line naming what is timed and the variant.
   - **`--multi`:** `facet_sel(rows, iterations, seed, multi)` returns `Unsupported` for
     `multi` before loading anything. `rizzdb-experiment facet-sel --multi` prints the error
     and exits 2. Test `facet_sel_multi_is_refused_before_multi_column_indexes`. Item 10
     builds the three-position index.
   - **Suite `facets`** (`scripts/bench/gce-startup.sh`): unchanged five commands. With
     `RIZZDB_FACET_SEL_MULTI=1`, a sixth runs `facet-sel --rows 1000000 --iterations 5 --multi`
     into `facet-sel-multi.txt`. The gateway (`scripts/bench/gateway/main.py`) passes only
     the commit, suite, run, bucket and repository to the VM as metadata, no environment.
     **Decision A (coordinator):** a suite `facets-multi` is `suite_facets` with the
     variable set inside the suite (`local RIZZDB_FACET_SEL_MULTI=1`). The pre runs use
     `facets` and the post runs `facets-multi`, with no gateway change. The paced overrides
     keep their defaults, pre and post. Dry runs of both suites checked.
   - **Developer-VM runs** (release build, 20 000 products, 10 s; not gated). Paced
     `eshop --rate 180`: `facet roots captured/op: 5.983` (3 979 captures, 650 facet ops),
     `price_band 0.4286 per price change (18 of 42)`, `stock_band 0.0260 per stock-changing
     commit (5 of 192)`, in-stock fraction 0.9019, `index apply/commit` 2.35 applies. Closed
     loop: 6.000 roots per facet op (30 447 ops), price_band 0.2131 per change (438 of
     2 055), stock_band 0.0070 per commit (54 of 7 687), in-stock fraction 0.9094, 2.19
     applies per commit. The cost model is for 200 000 products, where a restock rarely hits
     an out-of-stock product twice. `facet-sel --rows 100000 --iterations 2` completed.
2. **Item 1.** Core types and the refusal; no format or behaviour change.
   - **`rizzdb_core::bands`** (new module): `Bands { bounds }` with `new(ty, bounds)`
     (`InvalidSchema` unless `ty` is bandable, 1–255 bounds, each `ty.admits(bound)`,
     strictly ascending), `bounds`, `len`, `is_empty`, `admits(ty)` (the same checks against
     a column type, for the catalog's check of a decoded definition), `band_of` and
     `band_value` (the band as the `Value::Int64` a position stores).
     `DataType::is_bandable` (in `types.rs`, the type-dispatch point) names the four types. `MAX_BAND_BOUNDS = 255`.
   - **`rizzdb_core::schema`:** `BitmapColumn { column, bands }` with `plain(column)` and
     `code_of(v)` (the value, or its band), `MAX_BITMAP_COLUMNS = 16`, and
     `IndexKind::Bitmap { columns: Vec<BitmapColumn> }`. `IndexDef::bitmap` builds the
     one-position form. **Interface changes:** `IndexDef::columns()` returns `Vec<ColumnId>`
     instead of a slice (a bitmap index's positions are not stored as column ids; three
     callers), and `bitmap_column()` is the first position's column. New are
     `bitmap_positions()` and `is_plain_bitmap()` (one unbanded position).
     `IndexDef::validate`: 1–16 positions, no repeated column, each live and `NOT NULL`, an
     unbanded one of an index type, a banded one whose bands the column's type admits.
   - **Codec:** payload format 4 is unchanged. `put_index_def` asserts a one-position,
     unbanded bitmap index (an engine bug otherwise, since the engine refuses the rest before
     the append), and `get_index_def` decodes kind 1 into the one-position form. Item 2
     writes positions and bands.
   - **Engine:** `Engine::create_bitmap_index(name, table, &[BitmapColumn])` checks the
     definition, then refuses any index that is not one unbanded position with
     `Unsupported`, before the append (carried rule M3). `create_index` calls it with one
     plain position.
   - **Tests:** `bands::tests` (validation with empty, 256, unordered, equal, wrong-type,
     `Float64`, `Text`, `Bool`, Decimal wrong-scale and out-of-precision bounds; `band_of` at,
     below and above the bounds for each type; a proptest against a linear count for each
     type), `schema::tests::bitmap_index_rules` (0 and 17 positions, a repeated, nullable,
     dropped or out-of-range column, `Float64` unbanded, bands of another type on `Text`
     and `Date`, a Decimal bound of another scale), and
     `multi_column_and_banded_bitmap_indexes_are_refused_before_the_append`
     (`tests/index.rs`). After each refusal the WAL's appended bytes and `visible_ts` are
     unchanged and the index is absent, also after a reopen. Invalid definitions are
     `InvalidSchema` before the refusal.
   - **Mechanical:** the `IndexKind::Bitmap` literals in tests and fixtures (ten files)
     become `columns: vec![BitmapColumn::plain(..)]`.
   - **Review of item 1:** the refusal test asserts the index name in quotes and "not
     supported yet". `IndexDef::ordered_columns()` borrows an ordered index's columns again
     (`rizzdb-query`'s plan no longer allocates through `columns()`). `Bands::decoded` stays
     public (the codec is in `rizzdb-log`) and is documented as unchecked. `band_of` saturates
     at 255 instead of panicking, and `admits` refuses 300 or unordered decoded bounds
     (`bands::tests`); the catalog-replay corruption test (item 2) reaches `admits`. Nits:
     the `repeated` variable in `bitmap_index_rules`, no second sort in the proptest.
3. **Item 2.** The format generation; behaviour unchanged for one-position, unbanded indexes.
   - **Gates:** `MANIFEST_V5_MAGIC` (`NXMAN\0\0\x05`) is written and read. A CRC-valid
     format 4 manifest is `Unsupported` with `MANIFEST_V4_UNSUPPORTED` ("a database written
     before Phase 24b"), and `bootstrap` counts it as a database. WAL `SEGMENT_FORMAT = 6`.
     `FORMAT_5` joins the old formats (header parse, `record_format` → `PAYLOAD_FORMAT_4`, the
     disguised-format-1 check, `old_format_unsupported` with `FORMAT_5_UNSUPPORTED`, the legacy
     scan). Payload `FORMAT_VERSION = 5`, and `decode_record` refuses payload format 4.
     `databases_before_phase_24b_are_refused` (`tests/recovery_v2.rs`) runs Phase 23's gate
     test for the new generation: open is `Unsupported`, create is `DatabaseExists`, and no
     file changes. `format_5_segments_are_refused` covers the WAL reader.
   - **Newer formats** (round 1 L1, round 2 M1): `newer_segment_format` takes a segment as
     newer only if its 28-byte header has a valid CRC under format 6's layout and a format
     byte above 6. The reader then returns `Unsupported` ("WAL format 7, written by a newer
     binary") before the torn-header check. A frame whose CRC is valid and whose payload
     byte 0 is above `FORMAT_VERSION` is `Unsupported` ("record payload format 6") before the
     torn-group rule. A manifest of format 6 was already `Unsupported` ("manifest format 6",
     test updated). Test `newer_formats_are_refused_and_torn_headers_stay_torn`: a format 7
     header followed by zeros or junk is refused; a torn last segment with format byte 7 and a
     broken header CRC is a torn tail; payload format 6 is refused.
   - **Codec, kind 1:** `count u8`, then per position `column u16 | band_count u8 |
     band_count × value`. The decoder checks structure only: 1–16 positions, value tags.
     Bounds become `Bands::decoded` (no type check), and the catalog's `IndexDef::validate`
     checks them with `Bands::admits`, so a logged definition with bad bands fails
     `DurableState::validate` at replay, the log's corruption, as an invalid ordered index
     does (`indexes_are_validated_and_checkpointed`: a `Text` bound and descending bounds
     after an encode/decode round trip). Golden bytes, written by hand:
     `phase_24b_bitmap_positions_golden_bytes` (one position, seven positions with a banded
     last one, banded `Decimal`, `Date` and `Timestamp` positions; count 0 and 17 and an
     unknown bound tag refused). The codec proptest generates 1–16 positions with optional
     bounds. A logged definition with several positions or bands cannot be written yet (the
     engine refuses it before the append), and this binary does not refuse one at open: item
     5 makes them loggable.
   - **Index file v2** (`crates/rizzdb-txn/src/index_file.rs`): magic `NXIDX\0\0\x02`; the
     body of "Data formats" with `position_count = 1`; `IndexFileHeader::bands`. The decoder
     checks X3 (index, table, `schema_columns`) and X4, then **X11** (the position count
     equals the definition's and is 1, and the position's column, type and bands equal the
     definition's; the column and type check moved here from X3), then X2 as the sum of the
     positions' `value_count`s against the footer, X6 (for a banded position at most
     `band_count + 1` values), and per value X5 (a banded position's values are `Int64` in
     `0..=band_count`). A bound with an invalid tag is X11. **Side fix:** the body reader's
     value lengths gain tags 6, 7 and 8 (`Decimal`, `Date`, `Timestamp`). Before, a value of
     those types in an index file failed X5 ("invalid value tag"), so such indexes were
     always rebuilt at open instead of loaded. Bounds of those types need it.
   - **Tests:** the crafted-file tests use body v2 (`Craft` gains `position_count`,
     `type_extra` and `bounds`); `x11_positions_columns_types_and_bands`;
     `banded_positions_x5_x6_and_x11` (through `read_index_file` with a hand-built banded
     definition: a valid banded file, X5 band numbers out of range or of another type, X6,
     X11 bounds differing, missing or present, bounds of every bandable type, an unknown bound
     tag). A version-1 file under a v5 manifest: the case `version 1 .idx` of
     `every_fallback_rebuilds_with_its_reason_and_the_open_succeeds`
     (`tests/persisted_recovery.rs`) sets the file's magic to version 1. The open succeeds,
     reports the index rebuilt ("file check: … X1"), loads the projection, and the counts
     equal the row store's.
   - **Review of items 2–3:**
     - `segment_holds_data` is true for a newer segment (`newer_segment_format`), so
       `Engine::create` never deletes a CRC-valid newer segment that `read_wal` refuses
       (tested with `holds_data`).
     - The version-1 case asserts the reason names X1 and the header magic.
     - `date_decimal_and_timestamp_index_files_load_without_a_rebuild`
       (`tests/persisted_recovery.rs`): unbanded `Date`, `Decimal` and `Timestamp` indexes
       with rows of D load at open without a rebuild (the side fix's effect) and answer like
       the row store.
     - A logged bitmap `CreateIndex` of several positions is refused at open with
       `Unsupported` ("does not open indexes of several columns yet", until item 5) instead
       of being opened with position 0 only. `rizzdb_log::recovery::unopenable_index` checks
       the tail in replay (before the history takes the record) and the checkpoint's history
       in the engine's recovery (before the derived components load). Test
       `a_logged_bitmap_index_of_several_columns_is_refused_at_open` (`tests/recovery_v2.rs`):
       no file is removed or changed, and a second open refuses it again. **Deviation:**
       the refusal comes after the pre-replay lease, which adds a manifest, so "nothing
       changes" holds for the existing files, not for the directory listing.
     - `encode_record_as` documents that the format-gate fixtures of payload formats 2–4
       write this binary's layouts (they are refused by their format byte and never
       decoded).
4. **Item 3.** Bands in the writer and in `index.rs`'s readers, one position.
   - **`IndexShared`** gains `position` (the definition's one position until item 4a) and
     `default_code` (the code of the column's default: its band if banded; M5 site
     `IndexShared::default`), with `code_of(v)` and `row_code(row)` (borrowed when
     unbanded, the default's code for a short row). `default` stays the raw value: the
     authority's `retained_values` fills short rows with it.
   - **Writer sites:** `apply_mutation`, `unchanged`, the patch slot and the image of
     `replay_exact`, both settle paths of `settle_loaded`, and the handover build
     (`IndexBuild`) intern `row_code` or `code_of(slot)`. `row_keeps_bounded` maps every
     retained value and the latest value to its band, so the prune compares keep-sets with
     the position's codes. `from_loaded` needs no change: a file's values are the root's
     codes, and X5 checks them (item 2).
   - **Read sites in `index.rs`:** `dirty_matches`, `own_matches` (now taking the
     definition), the per-value `facet_counts` recheck and own-image corrections, and the
     scan paths `lookup_by_scan` and `facets_by_scan` compare or count by code.
     `index_query` admits only band numbers (`Int64` in `0..=len`) for a banded index,
     `TypeMismatch` otherwise.
   - **Test-only entry:** `Engine::create_bitmap_index_unlogged` (`#[doc(hidden)]`) publishes
     an index of one position, banded or not, at the current catalog version and
     `visible_ts`, with no record, no append and no new version (carried rule M3: it never
     logs). The handover builds it like any other. The engine must not checkpoint, reopen or
     create another index afterwards, since the durable catalog does not know it. Several
     positions stay `Unsupported` until item 4b. Review of items 2–3 (medium): it is
     `#[cfg(test)] pub(crate)`, compiled for the crate's tests only, so no other code can
     publish an unlogged index.
   - **Tests** (one per site of exit 1's table that this item owns):
     `dirty_on_change_by_band_matches_a_model_on_every_storage` (Phase 24's
     dirty-on-change model run with the index banded at `[1]`, the model comparing bands
     with its own `cat ≥ 1`: in-band puts and patches skipped and counted, crossings
     applied, pins and prunes, lookups by band equal a filtered scan; `apply_mutation`,
     `unchanged`, the build and the keep-sets, three storages);
     `banded_reads_and_prunes_take_the_band` (three storages: the build against a band
     oracle; a crossing dirties, an in-band change skips; a dirty row rechecked by band; own
     images, `facet_counts`, `lookup_by_scan` and `facets_by_scan` by band; non-band values
     refused; a prune under a pin keeps the bit of the band the retained version holds, and
     after the pin keeps only the latest band); `short_rows_take_the_default_s_band` (a
     column added with default 7 and banded at `[5]`: rows stored before the `ADD` are in
     band 1); `a_banded_index_file_round_trips_replays_and_settles` (`index_file_tests.rs`:
     a banded writer with rows of D written to a file and loaded back equal with band-number
     codes (`from_loaded`); replay of crossing and in-band patches without images, puts and
     deletes; the settle by every path equals a fresh build by band).
     `check_superset` and `check_writer` in `index.rs`'s tests compare by `row_code`.
   - **Sites left to later items, as the work items order them:** the facet request's
     validation (`facet_plan`) and its rechecks (`evaluate`, `meets`) are item 7, and
     `rizzdb-query`'s caller evaluation (`Counter::fold`, `Fetch`, `Scan`) and the planner's
     resolution are item 8. Until then only the unlogged test entry creates a banded index,
     and no test reads one through those paths.
5. **Item 4a.** The root holds positions; the writer and every reader use position 0.
   - **`PositionRoot { bitmaps, dirty, dirty_by_ts }`** (`index.rs`) is what one index's root
     held, with `heap_bytes`. **`IndexRoot { positions, lower, rows }`**: `positions` is a
     `std::sync::Arc<[PositionRoot]>`, not `crate::sync::Arc`. It is plain shared data and
     no synchronization point, and loom's `Arc` has no `make_mut` for slices. `lower` and
     `rows` stay index-wide. `IndexRoot::empty(n, lower)`, `position(p)`, and `heap_bytes` as
     the positions' sum; `position_mut(&mut positions, p)` (`Arc::make_mut`) is the writer's
     write access.
   - **Publication:** the writer still publishes `Arc::new(Root::Live(root.clone()))`, which
     now clones one `Arc`. Its first write after a publication copies the positions slice
     (each position's maps are persistent, so that is O(positions) `Arc` clones and one
     allocation) instead of the three maps' heads at the publication.
   - **Readers** (`facets.rs`, the lookups, counts and estimates of `index.rs`,
     `index_dirty_len`, the index file writer, the size trigger, `select_batch`) read
     `position(0)`. Items 4b, 4c and 7 make them per position. The writer creates its root
     with the definition's position count (one until item 4b).
   - **Test:** `root_heap_bytes_are_counted_per_position`. A root's heap bytes are its
     positions' sum, a two-position root counts both, and a published root keeps its bits
     after the writer's next commit (the copy on write). Every existing index test passes on
     the one-position root (the mechanical `root.position(0)` and `positions[0]` rewrites in
     `index.rs`, `facets.rs`, `accessors.rs`, `index_file.rs`, the loom read-guard model and
     the tests).
6. **Item 4b.** One writer with one state per position.
   - **`PositionState`** (`index.rs`) holds what the writer held for its one column: the
     column slot, codes, latest values, `dirty_since`, `dirty_values`, `bits` and
     `expected_bits`. `IndexWriter { shared, stats, table, root, positions }`. The row
     helpers (`set_bit`, `clear_bit`, `row_expected`, `touched`, `debug_check_row`,
     `codes_with_bits`, `names_column`, `code_limit`) take the position. `node_copies` and
     `tables_bytes` sum over the positions. The root's `rows` is index-wide: every position
     applies an insert and a delete, so their latest-value counts agree.
   - **Apply** (spec "Apply"): `apply_mutation` returns at once for a patch whose slots name
     none of the index's columns (no image read). Otherwise `apply_position(p, …)` runs per
     position: `unchanged(p, a)` skips a position whose column a patch does not name, with
     nothing compared, refreshed, moved or counted (review round 1 H2). Then the
     dirty-on-change test runs against `D_p` and `latest_p`, counting `unchanged_skips[p]`.
     The writer counts one `apply_commits` per commit record (unchanged), and publishes one
     root.
   - **Replay and settle:** `replay_exact` tests each position's column per mutation
     (`replay_position`). `settle_loaded` settles each position (`settle_position`, one
     authority pass per position), sums the report, and sets the index-wide `lower` and
     `rows`. `from_loaded` loads position 0 (a file holds one position until item 6).
   - **`IndexShared`:** `positions`, per-position `defaults` and `default_codes`, and
     per-position counters `dirty_inserts` and `unchanged_skips`. `IndexShared::of(def,
     table)` takes the defaults from the table. `code_of(p, v)`, `row_code(p, row)`. The
     engine's `index_dirty_inserts` and `index_unchanged_skips` are the sums.
     `index_dirty_inserts_by_position` and `index_unchanged_skips_by_position` are new
     (`#[doc(hidden)]`).
   - **Build:** the handover build reads each row once and loads every position
     (`IndexWriter::load(seq, row)`). New counter `IndexStats::build_rows_read`, one per row
     read.
   - **The prune** works on position 0 for now (`row_keeps_bounded(…, p, …)` and
     `install_prune(p, …)` take the position; the pass passes 0). Item 4c makes the trigger,
     the batch and the install per position. Readers still read position 0 (item 7).
     `index_dirty_len` is position 0's.
   - **Test-only entry:** `create_bitmap_index_unlogged` now takes any valid definition
     (several positions).
   - **Tests:** `two_positions_match_a_model_of_one_dirty_set_each` (three storages:
     `cat` banded at `[1]` and `w` unbanded; inserts, deletes, puts and patches of either
     column; a model of one D per position, one skip and insert counter per position,
     `dirty_since` of `D_1`, one apply per commit, `check_writer` and the superset rule per
     position, at pins; prunes of position 0). `seven_positions_one_scan_one_apply_and_the_patch_rule`
     (seven positions, price and stock banded: `build_rows_read` equals the 40 visible rows;
     a price crossing dirties only `D_price`, as one apply; a stock patch on that row leaves
     `D_price`, its `dirty_since`, `dirty_by_ts` and the price counters unchanged while stock
     counts its in-band skip; `replay_exact` of a stock patch leaves position price
     untouched and crosses stock). `check_writer` and `check_superset` (`index.rs` tests)
     check every position. **Deferred to item 7:** exit 2's "a facet request that counts
     color and filters on category fetches no row" needs reads over positions.
   - **Review of items 4a–4b:**
     - **Medium:** the `replay_exact` half of `seven_positions_one_scan_one_apply_and_the_patch_rule`
       now compares position price's whole image (bitmaps, D, dirty codes, latest values)
       and `dirty_since` before and after a replayed stock patch, for the row in `D_price`
       and for a row outside it, and checks stock's crossing for both. New
       `two_positions_replay_and_settle_equal_a_fresh_build`: a two-position writer built at
       `Tb`, then `replay_exact` of 60 later commits (patches of either column, without
       images) and the settle, equals a fresh build at both positions. Both tests fail with
       the mutant that replays every position whatever the patch names (checked).
     - `two_position_history` checks `dirty_since` at both positions (since item 4c).
     - `IndexRoot::heap_bytes` counts the positions slice's allocation.
     - The index-file writer asserts one position (debug) until item 6.
     - The seven-position test's comment reads "stock 1 → 8".
7. **Item 4c.** The prune per position, and the cut checkpoint.
   - **Trigger:** the index task's size trigger is per position (`|D_p| > max(4 096,
     rows / 8)`), and `maintain_index` prunes only the large positions (one `size_prunes`
     count per task step that prunes). GC's `prune_indexes` and `prune_index` run one pass
     per position, in order (`prune_position`).
   - **A pass of position `p`:** `select_batch(root, p, …)` from `D_p`'s order; keep-sets by
     `row_keeps_bounded(…, p, …)` (`p`'s column and default, mapped to its bands, item 3);
     `install_prune(p, …)` into the one root. The pass's cursor belongs to `p`, so two
     positions' installs never interleave within one install. An install raises the
     index-wide `lower` (`interpret_at`, unchanged), which only narrows coverage. The
     authority's prune point is per table, so every position reads the same `pruned_at`.
   - **Tests:** `prunes_run_per_position_with_their_own_trigger` (a two-position index,
     `w` banded at `[10]`: 4 200 rows cross bands in `w`, three change `cat`. A prune under
     a pin keeps both bands of a crossing row. At the version horizon the index task prunes
     only `D_w` (`D_cat` of three rows is below its trigger), leaving only the latest band,
     and the install raises the index-wide `lower`. GC's pass then empties both).
     `two_positions_match_a_model_of_one_dirty_set_each` (item 4b) now checks every
     position after each prune: `D_p` stays within the model's, keeps the rows changed after
     the horizon, empties without a pin, and its `dirty_since` equals the model's.
   - **Loom** (exit 7, round 1 L5 and M5, round 2 L1):
     `loom_two_positions_prune_one_while_a_commit_changes_the_other` (`cat`, `n` banded at
     `[10]`; row 0 in `D_1` with both bands). The prune of position 1 runs in parallel with a
     commit that changes position 0 and keeps position 1's band, and with a reader at
     snapshot 2, between the old and the new `lower`. The reader either gets a covering root
     where both positions are a superset at 2 and exact where clean, or `NotCovered` with a
     coverage `lower` above 2. Afterwards both positions are exact or dirty at 3 and 4, and
     each keeps its newest bit. The loom model's `setup` now builds through `setup_with`
     (columns, positions, first row), and `commit_row`, `prune_position` and `code_at` are
     its per-position steps.
   - **Review of item 4c:**
     - **Medium:** the loom test passed with a no-op install of position 1. After the joins it
       now asserts that position 1 has no bit for band 0, unless the batch selected nothing
       (commit 4 moved row 0 in `D_1`'s order first) or the install skipped row 0 (commit 4
       changed it after the keep-set capture). A row that keeps a stale bit, or was skipped,
       stays in `D_1`, and `lower` was raised unless nothing was selected.
       `Model::prune_position` returns the rows its batch selected. The coordinator's "band
       0 removed in every interleaving" does not hold for those two orders (both correct, the
       row stays dirty), so the assertion names them. The mutant that makes position 1's
       install a no-op now fails (checked). The reader's `root.lower <= at` (tautological) is
       now `root.lower == 2`: only the root before the install covers 2.
     - `prunes_run_per_position_with_their_own_trigger` asserts `check_superset` at the pin.
     - The doc comments of `maintain_index`, the idle-trigger test, `PRUNE_TRIGGER_MIN` and
       `IndexStats::size_prunes` say the trigger is per position, and `size_prunes` counts
       one per task step that prunes.
   - **Cut checkpoint (decision 10):** `A = git diff --shortstat 4e9fcd7..<item 4c's
     commit> -- crates/` = **3 427 insertions** (32 files, 650 deletions; review fixes: none
     yet, the review round after 4a–4c has not run). Per item, by commit: 1 560, 2 781, 3 559,
     4a 300, 4b 964, 4c 372 (3 536 in sum; the range counts lines rewritten by a later item
     once). Projection `A ÷ 5 230 × 12 100` = **≈ 7 930**, below 14 500 (and `A` below
     ≈ 6 270): **the rule does not fire, and the full scope continues.** `A` lies below the
     expected 4 700–5 600. Two reasons, both to read against at the next checkpoints: exit
     1's sites in `facets.rs` and `rizzdb-query` and their tests come in items 7 and 8 as the
     work items order them, and the review rounds of items 1–3 and 4a–4c, which Phase 24
     found to add the most lines, have not run yet.
8. **Item 5.** Multi-column and banded indexes are logged, unpersisted, and rebuilt at open.
   - **DDL:** `create_bitmap_index` takes any valid definition and logs it (payload format
     5). The refusal before the append is gone, and so is the test-only unlogged entry: the
     tests of items 3–4c create their banded and multi-column indexes through
     `create_bitmap_index` now. `DROP COLUMN` of any position's column is `ColumnInUse`
     (unchanged: `IndexDef::columns()` lists every position).
   - **Unpersisted** (M4, round 2 M2): `persist::Inputs` gains `persistable`, set by the
     capture to `def.is_plain_bitmap()` for indexes (true for projections). `decide_capture`
     returns `RebuildRequired` whenever it is false, before `decide`'s rows, for regular and
     help checkpoints. The manifest then holds the existing kind 4 entry, no `.idx` file is
     written, and recovery rebuilds the index through the handover ("rebuild-required").
   - **The transitional refusal at open is gone** (review of items 2–3, accepted as
     transitional): `rizzdb_log::recovery::unopenable_index`, its two call sites and its test
     `a_logged_bitmap_index_of_several_columns_is_refused_at_open` are removed; such an index
     now opens and is rebuilt.
   - **Tests:** `unpersistable_indexes_are_rebuild_required_at_every_checkpoint` (`index.rs`:
     a two-position index, `cat` banded and `w`, and a banded one-position index, attached.
     A regular, a flushing and a help checkpoint (`try_checkpoint`) each record both as kind
     4 with no `.idx` file, with commits between them. A crash reopen reports both rebuilt
     "rebuild-required", and the rebuilt writers equal the row store at every position
     (`check_writer`, `check_superset`)). `an_unpersistable_representation_is_always_rebuild_required`
     (`persist.rs`: every help, flushing and table-state combination).
     `multi_column_and_banded_bitmap_indexes_are_logged` (`tests/index.rs`, replaces item
     1's refusal test: invalid definitions are `InvalidSchema` with nothing appended; two
     columns, banded, and both are logged and survive a crash reopen; `DROP COLUMN` of the
     second position's column is `ColumnInUse`).
   - **Code review of items 5–6 (item 5's lows):** `multi_column_and_banded_index_files_load_at_open`
     says that its help step documents the rule and cannot fail (a help checkpoint writes no
     derived file, and the entry check accepts kept or released). The comments that still
     named "the unlogged test entry" (`index.rs`, `index_file_tests.rs`) name
     `create_bitmap_index`.
9. **Item 6.** Index files of several and of banded positions; the crash loop's two-position
   `side_v`.
   - **Index file v2 for every position** (`index_file.rs`): `IndexFileHeader::positions`
     (`PositionHeader { column, data_type, bands }`, built by `positions_of(def, table)`),
     `IndexFileExpect::data_types` (one per position) and `LoadedIndex::positions`
     (`LoadedPosition { values, dirty }`). The writer writes each position's header, values
     and D; the footer `count` is the sum. The reader checks X11 (the count, then each
     position's column, type and bands), X2 as the running sum against the footer (above it
     at any position, or unequal at the end), and X5, X6, X7 and X8 per position; the reasons
     name the position. `from_loaded` inverts each position (X6, X9, X10 per position). The
     one-position rule (item 2) and the writer's one-position assertion (review of 4a–4b)
     are lifted.
   - **Persistable** (round 2 L3): both halves lifted together. `persist::Inputs::persistable`
     and its check in `decide_capture` are removed, so multi-column and banded indexes are
     persisted like any other (help checkpoints still never write).
   - **Test support:** `testing::write_derived_file` writes every position by code
     (`index::exact_root_codes`), and `check_derived_files` checks every position of a
     loaded file by code. `WriterImage` and `IndexWriter::image_at` are compiled outside
     tests. `Engine::check_bitmap_index_fresh(i)` (`#[doc(hidden)]`) compares the attached
     writer with a fresh build at `visible_ts` at every position (bitmaps, D, latest codes).
   - **Crash loop** (round 1 H3; `crates/rizzdb-bench/src/crash.rs`): the side table is `(k,
     v, w)` with `w = k mod 13`, and `side_v` is `(v, w banded at [3, 10])`. After every
     recovery, `check_side_tables` runs `check_bitmap_index_fresh` on `side_v`
     (loaded-equals-fresh-build per position) before its lookups and filtered counts. The
     async crash loops' pinned seeds moved with the workload and were searched again from 0
     (`release-checked`, `crash --rows 300 --iterations 2 --async-percent 50`): reference 34,
     reference preallocated 13, LSM 75, LSM preallocated 26 (unchanged).
   - **Tests:** `two_position_files_and_their_rules` (`index_file_tests.rs`: a crafted two-
     position file, `tag` and `cat` banded at `[1]`, reads both positions; X2 with a footer
     below and above the sum; X11 with one position, position 1's column and bounds; X5 at
     position 1; X9 and X10 at position 1 in the inversion).
     `a_seven_position_index_file_round_trips_replays_and_settles` (seven positions, two
     banded, rows of D at three positions: the loaded writer equals the original at every
     position; replay of patches of single positions, puts, deletes and inserts, then the
     settle by every path, equals a fresh build at every position).
     `multi_column_and_banded_index_files_load_at_open` (`index.rs`, item 5's test with the
     rule lifted: a regular and a flushing checkpoint persist both indexes with rows of D at
     both positions; a help checkpoint writes no file; a crash reopen loads both without a
     rebuild, replays the tail, and equals the row store at every position).
   - **Campaign** (local, `release-checked`, `rizzdb-experiment crash --rows 300 --iterations
     2`): seeds 1000–1099 per storage (reference, LSM, column-primary), `--async-percent 0`
     and `50`: **600 runs, 0 failures**. Each recovery checks `side_v` against a fresh build
     at both positions; for example, seed 1000 loads persisted representations in both
     recoveries (4 loaded) on reference and LSM storage. Item 9's 1 200-run campaign follows
     with its facet-count check.
   - **Code review of items 5–6 (item 6's findings):**
     - **Side writes** (medium 1): a side commit now inserts a row (half of them), updates
       `w` alone, `v` alone or both (each value drawn anew, so `w` crosses the bounds 3 and
       10 in both directions), or deletes a live row. The oracle is `side_writes` (key → the
       last acknowledged or in-flight write, cut at the recovered timestamp), from which
       `side_state` derives the expected `(k, v, w)` rows. `CrashStats::side_updates` and
       `side_deletes` count them.
     - **`side_v` loaded** (medium 2): `CrashStats::side_v_loaded` counts the recoveries whose
       `derived_loaded` holds `side_v`; the pinned crash-loop tests assert it is at least 1
       (seed 31, `SEED_LSM`, the column-table test, and each async pin), together with side
       updates and deletes.
     - **Pins moved again** and were searched again by the documented searches: async
       reference 22, reference preallocated 9, LSM 62, LSM preallocated 32 (from 0, now also
       requiring `side_v_loaded > 0`); `SEED_LSM` 737 (seeds 597–736 miss a path; `crash --rows 5000 --iterations 8 --storage lsm`); seed 31 still covers both
       outcomes (6 at `A`, 2 at `A + 1`, 9 checkpoints, 8 recoveries loading `side_v`).
     - **`check_bitmap_index_fresh`** compares the same number of positions and, at each, the
       whole image except `lower` (bitmaps, D, the dirty rows' values, latest and unresolved
       codes, `rows`) and the bit counters (`bits`, `expected_bits`). Its doc states the
       precondition: D is exact only with no commit since the recovery (or the last full
       prune), which is where the crash loop calls it.
     - **X2 running check** has its own reason (`X2: value_count sum {n} at position {p} above
       footer count {f}`), tested with a footer below position 0's count alone (rejected
       before position 1 is read).
     - **Reader rules at position 1:** X6 (three values where the banded position allows
       two), X7 (an empty chunk), X8 (a value's row and a row of D at `next_sequence` or
       above), X5 (values out of order) and X11 (position 1's type) in
       `two_position_files_and_their_rules`.
     - **X10 across positions** (the slack): `from_loaded` also checks that a row clean with
       a bit at one position has a bit or is in D at every other (every position holds the
       same live rows; a per-position prune keeps a row in D where it was not pruned, so the
       check is one-sided). Set operations on whole containers (`Candidates`), so it costs
       O(chunks). Tested with `rows` 2, which fits each position's own X10 bounds.
     - **Campaign again** (the workload changed; local, `release-checked`, the same 600
       runs: seeds 1000–1099 × reference, LSM, column-primary × `--async-percent 0` and
       `50`): **600 runs, 0 failures**, every recovery checking the side rows and `side_v`
       against a fresh build with the stricter comparison. Seed 1000 without `Async`, for
       example: 135, 49 and 51 side updates, 84, 27 and 32 deletes, and `side_v` loaded at
       both recoveries, on reference, LSM and column-primary storage.
     - **DoD:** the first `cargo nextest run --workspace` failed one test outside these
       changes, `differential::ordered_index_histories_match_the_model_on_every_storage`:
       its coverage assertion (every kind at least 5 times over random seeds) saw
       `(Column, "index key conflict")` 3 times. The rerun passed (1 127 tests), as did
       the `RIZZDB_LSM_TINY` run of the same suite; the assertion is left as it is.
10. **Item 7.** Reads over positions (`crates/rizzdb-txn/src/facets.rs`).
    - **Types:** `IndexColumn { index, position: u8 }` (exported, with `From<IndexId>` for
      position 0), `FacetSelect { index, position, values }` (`FacetSelect::new`, `at()`),
      `FacetRequest::counts: Vec<IndexColumn>` and `FacetCounts::bands: Vec<Option<Bands>>`
      (one per counted position, request order). The call sites in `rizzdb-query`, the bench
      and the tests address position 0 (mechanical); item 8 resolves positions in the query
      layer.
    - **Plan:** `facet_plan` records every involved position's `BitmapColumn`. Errors
      (`InvalidQuery`): a position the index lacks; at a banded position a value that is not
      an `Int64` band number of `0..=len` (M5's `facet_plan` site); two selections on one
      position; one column through two positions (of two indexes; one index holds a column
      once). Two selections on two positions of one index are valid.
    - **Reads:** each involved index's root is captured once (`facet_root_captures`).
      `X = W ∪ ⋃ D` over the involved positions only, so a dirty row at an uninvolved
      position of an involved index is not rechecked. Clean counts, `F`, the selections'
      sets, `bitmap_scan`'s `D`, the candidates' "every row" set, `cardinality` and
      `rows_bound` (now the smallest total over every position of every captured root) read
      the addressed position. The recheck (`evaluate`) and `bitmap_scan`'s `meets` compare a
      row's code at each position (`BitmapColumn::code_of`: its band where banded), and the
      counts of rechecked and own rows are keyed by code (M5's recheck sites).
    - The one-index reads (`index_lookup`, `index_scan`, `facet_counts`) keep their Phase 24
      signatures and read position 0 (spec "Types and interfaces"); `Engine::index_dirty_len`
      reports position 0's D (documented).
    - **Tests** (`crates/rizzdb-txn/tests/facet_positions.rs`, three storages):
      `reads_over_positions_equal_a_band_oracle` (random histories with band-crossing and
      in-band patches, GC and maintenance, pinned, current and own-write snapshots; random
      requests over five positions of two indexes, three of them banded; counts, `matched`
      and `bands` equal an oracle with its own bound search; one capture per involved index;
      `bitmap_scan` rows, `facet_candidates`' superset and both estimates' bounds);
      `a_band_crossing_fetches_only_for_its_position` (5 crossings and 5 in-band patches of
      `w` put 5 rows in `D_w` only; counting `a` filtered on `c` fetches no row; counting `w`
      rechecks them and counts them in band 1; `bands` holds `[5, 12]`);
      `seven_positions_are_one_capture`; `invalid_position_requests_are_refused`.
    - **Coverage flake** (review of items 5–6, DoD finding):
      `differential::ordered_index_histories_match_the_model_on_every_storage` runs a fixed
      seed set (`fixed_seeds(300, 0x24b)` per storage; `RIZZDB_SEED` runs only that seed,
      without the coverage assertion). Its smallest count is 15 (`"index key conflict"` on
      each storage), so the ≥ 5 assertion holds on every run. The test no longer draws random
      seeds; the other differential tests still do.
11. **Item 8.** The query layer over positions and bands (`crates/rizzdb-query`).
    - **Resolution** (`plan.rs`): `bitmap_index_on` returns the lowest `(index id, position)`
      that holds the column **unbanded** (`position_on(indexes, c, banded)`), so a banded
      position never answers a raw predicate. `Scan::Bitmap::conds` is
      `Vec<BitmapCond { index, position, values }>` (exported; `BitmapCond::select` builds the
      engine's condition). The selectivity rule, its fractions and its gate are unchanged.
    - **Bands** (`facets.rs`): `FacetQuery::select_bands(column, bands)` and
      `count_bands(column)`. Each selection and count carries its mode (`FacetBy::Value` or
      `FacetBy::Band`; `FacetQuery::banded()` derives the band columns), and **one query
      uses a column in one mode only**: a mixed use is `InvalidQuery` on every path, since
      one request cannot name a column through two positions (review of items 7–8, M1;
      first implemented as a `banded` list that silently turned every use of the column into
      a band use). The column
      resolves to the lowest banded `(index, position)`; a column no position bands is
      `InvalidQuery` on every path, and so is a band number above the band count. A raw
      filter conjunct on a column addressed by band stays residual, so the forced `Bitmap`
      path refuses it and the automatic choice is `Fetch` or `Scan`. `Counter::fold`
      compares and counts such a column by `Bands::band_value` on the `Fetch` and `Scan`
      paths, and `FacetCounts::bands` is filled on every path.
    - **`explain`** names a condition's position as `name` for a one-column unbanded index
      (the Phase 24 goldens and Q1–Q3 unchanged) and `name[p] column` (with ` bands(n)`, the
      band count, when banded) otherwise. **`explain_facets`** does the same in `Conditions`,
      writes `column bands` for a band count and a band selection, and adds a `Positions`
      line (the selections' then the counts' positions) on the `Bitmap` and `Fetch` paths
      when one of them is not a one-column unbanded index.
    - **Tests** (`crates/rizzdb-query/tests/facet_bands.rs`):
      `band_queries_equal_the_oracle_on_every_path` (three storages; indexes `f = [a, price
      banded, stock banded]`, `g = [e, cat]`, `cat_i`, `price_i`; random raw filters on every
      column, including the band-counted ones, random value and band selections and counts,
      pinned and own-write snapshots; every path equals an oracle with its own bound search,
      `bands` included, and band queries are answered by all three paths);
      `a_column_resolves_to_the_lowest_unbanded_position` (`cat` → `g[1] cat`, raw `price` →
      `price_i`, raw `stock` no bitmap scan and a forced index path `AccessPathUnavailable`;
      the rows equal a filtered scan); `band_queries_without_a_banded_position_are_refused`;
      `explain_facets_names_positions_and_bands` (the golden with
      `products_facets[5] price bands(9)`).
    - **Review of items 7–8:** `a_column_used_by_value_and_by_band_is_refused` (the three
      mixed shapes, every path; a valid band query with a raw filter on its band-counted
      column equals the oracle). `explain_facets` on the `Scan` path adds a `Bands` line
      naming the positions whose bounds the band columns use. The path tests of
      `facet_bands.rs` and `facet_paths.rs` compute when a forced `Bitmap` or `Fetch` must
      refuse (a residual, a column without a position, a request naming no index) and require
      an answer otherwise. `a_band_crossing_fetches_only_for_its_position` asserts
      `rows_fetched == 5` (exactly `D_w`). The `BitmapScan` and `Estimate::rows` docs say
      "position". The pinned ordered-index differential also runs `n / 10` random seeds per
      storage, checked against the model and not counted.
    - **DoD** (items 7 and 8 together): the first `cargo nextest run --workspace` failed only
      the load-sensitive `projection::tests::swaps_install_under_saturation`; the rerun
      passed (1 145 tests), as did every other step, `RIZZDB_LSM_TINY` included. The crash
      loop's workload is unchanged (its facet request only gained `position: 0`), so no
      campaign was run.
12. **Item 9.** The model's `lines` facet index, the crash loop's band counts, the cross-check.
    - **Model** (`tests/model`): `lines` gains `placed Timestamp NOT NULL` (slot 7;
      `LineSpec::placed`, drawn like `at`; patches may name it). As accepted, earlier model
      seeds no longer reproduce. `FacetTable::LinesFacet` addresses the five positions of
      the `lines` facet index: `sku`, then `qty` (`Int64`, bounds 0, 5, 10), `price`
      (`Decimal(12, 2)`, 0.00, 50.00, 100.00), `day` (`Date`, days 0 and 7) and `placed`
      (`Timestamp`, 0 s and 50 s), all banded (`facet_bounds`). New DDL ops `CreateFacet`
      (create and wait for the index) and `DropFacet`, generated at `facet_ratio / 40` per
      step while `lines` is used. `FacetCounts` and `BitmapQuery` on `LinesFacet` carry band
      numbers `0..=len`. The model computes codes with its own linear search
      (`history::band_of`, never `Bands::band_of`). It predicts the engine's errors:
      `UnknownIndex` when the snapshot's catalog predates the latest facet index, and
      `NotCovered` once that index is dropped (`ModelTxn::facet_check`). While the index is
      live, half of the generated `lines` facet ops address it; after a drop, a tenth do.
    - **Engine target** (`crates/rizzdb-txn/tests/common/mod.rs`): `create_facet` builds the
      index from `facet_bounds` with `create_bitmap_index` and waits for it; `drop_facet`
      drops it. Requests address `(index, p)` (`facet_at`); a live index that does not cover
      an old snapshot falls back to the scan, as for the single-column indexes.
    - **Differential** (`facet_histories_match_the_model_on_every_storage`): counted over a
      fixed seed set (`fixed_seeds(150, 0x24b9)`), then 15 random seeds checked but not
      counted. Six new kinds, each ≥ 5: create facet (837), drop facet (600), facet counts
      with a banded position (45), facet bitmap scans with rows (45), reads after the drop
      (30), reads before the creation (33); the Phase 24 kinds stay ≥ 20. The other
      differential tests pass with the changed histories (the pinned ordered-index set's
      smallest count stays 15).
    - **Crash loop** (`check_side_band_counts`): after every recovery,
      `facet_counts_filtered` over `side_v` with a random filter on `v` (position 0) and a
      random band selection on `w` (position 1), counting both, equals the row store's
      counts with the check's own bound search, and `bands` holds `[3, 10]`. Its generator
      is seeded from the recovered timestamp, so the workload is unchanged (seed 31:
      4 446 commits, 395 side updates, as before) and the pins hold.
    - **Cross-check** (`crates/rizzdb-txn/tests/facet_cross_check.rs`, three storages): a
      seven-position index (brand, category, color, size, material, `price` `Decimal(14, 2)`
      banded at six bounds, `stock` banded at `[1]`) and seven single-column indexes over
      client-maintained `price_band` and `stock_band`. After every commit of a random history
      (inserts, updates, price, stock and plain patches, deletes; complete GC prunes now and
      then), each position's D equals the matching single index's D
      (`Engine::index_dirty_rows`, `#[doc(hidden)]`), and random requests give equal counts at
      the current and a pinned snapshot.
    - **Campaign** (local, `release-checked`, `crash --rows 300 --iterations 2`): seeds
      1000–1199 × reference, LSM, column-primary × `--async-percent 0` and `50`:
      **1 200 runs, 0 failures**, each recovery running the band-count check.
    - **Review of items 9–10:** the engine target counts the facet index's scan fallbacks
      apart (`facet_index_fallbacks`), and the facet differential requires 0 (M1): with the
      `row_keeps_bounded` keep-sets mutant (raw values instead of bands) the index is
      disconnected and rebuilt, 27 reads fell back to the model's banding, and the test now
      fails. The cross-check's non-vacuity check requires D at every position (L1), and it
      runs its D and count checks right after complete GC prunes, half of them with the
      pinned and an older snapshot kept (the horizon stays below them), the older snapshot
      also read across commits (L2).
13. **Item 10.** The e-shop's post shape (`crates/rizzdb-bench/src/eshop.rs`).
    - **Schema:** `products` drops `price_band` and `stock_band`; `stock` moves from slot 8
      to 7 and every later column down by one (`p::STOCK = 7`). One index
      `products_facets` (`create_bitmap_index`, one build scan): brand, category, color, size,
      material, `price` banded at `PRICE_BOUNDS` as `Decimal(14, 2)` values (10.00, 20.00,
      30.00, 50.00, 75.00, 100.00, 150.00, 250.00, 500.00) and `stock` banded at `[1]`
      (`eshop::position`). `Eshop::facet` is that index.
    - **Writes:** checkout and restock patch `stock` alone and price changes `price` alone
      (`stock_patch`, `price_patch`: one slot each).
    - **Reads:** `facet_of` selects price bands and the in-stock band with `select_bands`,
      counts `price` with `count_bands`, and asserts `FacetPath::Bitmap`. `facet_global`
      counts the color position; `in_stock_fraction` counts the stock position. The
      emulation scans one condition of the brand or category position (`bitmap_scan`),
      fetches `price` and `stock`, and bands them itself (`price_band`, `stock_band`).
    - **Report:** the per-facet arrays (dirty max, dirty inserts, unchanged skips) are per
      position of `products_facets`, in the pre shape's order; their labels are unchanged,
      so pre and post lines compare by name (`Engine::index_dirty_lens_by_position`,
      `#[doc(hidden)]`, samples the dirty max). A facet operation names one root.
    - **`facet-sel --multi`** builds each table's `sel`, `half` and `f` as one three-position
      index and addresses its positions. The suite `facets-multi` already runs it after the
      unchanged `facet-sel`.
    - **Tests:** `facet_emulation_equals_a_scan_oracle` (post equals the emulation and an
      oracle that bands `price` and `stock` itself), `facet_emulation_matches_hand_computed_counts`
      (prices and stocks set in their bands), `eshop_runs_every_operation_and_loses_no_stock_update`
      (`check_stock`), `ops_mode_counts_every_facet_root_capture` (exactly 1.0 capture per
      facet op), `the_stock_and_price_patches_are_one_slot` (the patch-size test: 36 bytes for
      the stock patch, both 11 bytes below the pre shape's two-slot patches), and
      `facet_sel_multi_completes_and_equals_single_column_indexes`.
    - **Exit 5's deterministic lines, locally** (`release-checked`, `eshop --rate 180
      --seconds 60` on the session's disk, one run; the gate runs are item 11's):
      `facet roots captured/op` **1.000** (pre 5.990); `index apply/commit` **0.36** (pre
      2.52: 0.14 ×, gate ≤ 0.2 ×); `facet rows fetched/op` mean **2.2** (pre 3.5; gate
      ≤ 1.1 × pre + 0.5); brand to material positions **0** dirty inserts; price position
      0.461 per price change (112 of 243; pre 0.430); stock position 0.0189 per
      stock-changing commit (24 of 1 269; gate ≤ 0.05, and ≤ 1.1 × 0.0144 + 0.005 = 0.0208);
      `wal bytes/commit` 198 (pre 209, reported); in-stock fraction 0.899; 0 `NotCovered`
      fallbacks. The pre figures are `p24b-pre-1`'s paced run (120 s on the gateway VM),
      so only the per-operation lines compare.
    - **Review of items 9–10:** per position, the engine counts prune installs and the rows
      they clean (`IndexShared::prune_installs`, `rows_cleaned`;
      `Engine::index_prunes_by_position`, `#[doc(hidden)]`). The e-shop report adds the change
      ratio per position (dirty inserts over dirty inserts plus unchanged skips), the prune
      installs and rows cleaned per position over the window, and a `facet positions json:`
      line with these figures (the e-shop report had no JSON before; reported, not gated; M2).
      `facet_sel_multi_completes_and_equals_single_column_indexes` asserts the shapes
      (`FacetSelPoint::bitmap_positions`: `[3]` with `--multi`, `[1, 1, 1]` without; the
      `multi && false` mutant fails; L3). `facet_bands_are_pinned_at_their_bounds` sets prices
      on bounds and one cent below (50.00 and 49.99, 10.00 and 9.99, 500.00 and 499.99) and
      stocks 0, 1, 2, with the counts written out; the stock bound `[2]` and `money(c + 1)`
      bound mutants fail (L4). The patch-size test pins the price patch at 37 bytes (L5).
    - **DoD** (items 9 and 10 together): every step passed on the first run, `RIZZDB_LSM_TINY`
      included (nextest 920 s, tiny 876 s).
14. **Item 11.** The measurement ([results](../experiments/phase-24b-results.md)).
    - **Runs:** `p24b-pre-1..3` (suite `facets`, `4e9fcd7`) and `p24b-post-1..3` (suite
      `facets-multi`, `2574915`), all status `ok`, kernel `6.1.0-56-cloud-amd64` in all six,
      so no control run. Medians of three against medians of three.
    - **Met:** every deterministic e-shop line in every post run (1.000 root captures per
      facet operation, index applies per commit 0.143 × pre, rows fetched per facet 3.5 as
      pre, 0 dirty inserts at the plain positions, the stock position at 0.0144 per
      stock-changing commit); the price position per price change (1.00 ×); the facet
      p50 and p99, the writers' and history's p50s; the closed loop's ops/s and facet p99;
      `facet-sel`'s automatic-choice gate at every point of both gated tables in every run of
      both variants; the forced `Bitmap` counts at every point of both variants; the forced
      bitmap lookup at every point with `--multi`; every exit 8 gate.
    - **Missed:** the paced `facet_global` p50, 39.1 against 34.4 µs (1.135 ×, gate
      ≤ 1.1 ×; one capture of a seven-position root in both shapes, cause not measured), and
      the forced bitmap lookup on the row table at 1 % without `--multi`, 17.41 against
      14.56 ms (1.196 ×, gate ≤ 1.15 ×; that point's single runs spread 14.4–18.8 ms, and
      the `--multi` variant is 0.775 × there). Neither gate is moved.
    - **M2's question answered by the runs:** no prune ran in any measured window (prune
      installs 0 at every position), so D only grows and a dirty insert is a row's first
      band change in the run. The price line is 209 of 486 on both sides by construction
      (the same band decision on a deterministic workload); it confirms the banded position
      decides exactly as the derived column did, but it cannot separate the shapes.

## Outcome

| Exit | Outcome |
| --- | --- |
| 1 Bands | Met: `Bands` validation and `band_of` tests, the dirty-on-change band model on three storages, one test per M5 site (items 1–3, notes 2–4). |
| 2 Multi-column indexes | Met: one writer and one apply per commit (`index apply/commit` 0.36 against 2.52 in the e-shop, cost model 1/7), the per-position patch rule live and in replay, per-position D and counters, one capture, one build scan (items 4a–4c, 5, notes 5–8). |
| 3 Reads over positions | Met: the band-oracle property tests of the engine and the query layer on three storages, the planner's lowest unbanded position, `select_bands` / `count_bands` on the three paths, `FacetCounts::bands`, the `explain_facets` golden (items 7–8, notes 10–11). |
| 4 Format generation | Met: the v5 manifest, format-6 segments, payload 5 and index file v2 with rules X1–X11, the format gates, the v1-file rebuild, multi-position and banded index files persisted and loaded (items 2, 5, 6, notes 3, 8, 9). |
| 5 E-shop | Met except the paced `facet_global` p50 (1.135 × pre, gate ≤ 1.1 ×), recorded as missed. Every deterministic line met in every post run ([results](../experiments/phase-24b-results.md#the-e-shop-exit-5)). |
| 6 `facet-sel` | The automatic-choice gate and the forced counts gate met in every run of both variants; the forced lookup gate met with `--multi` and at every point without it except the row table at 1 % (1.196 ×), recorded as missed. |
| 7 Correctness | Met: the full DoD with loom and `RIZZDB_LSM_TINY` at the measured commit, the model differential with the `lines` facet index, the crash-loop campaigns (600 and 1 200 runs, no failure), the loom two-position prune variant, the cross-check (items 6, 9, notes 9, 12). |
| 8 No regression | Met: every `lsm-reads` gate, the commit p50 (0.993 ×), `explain` of Q1–Q3 unchanged. |

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (H1, high) | Size above L by decision log row 19's precedent; the cut rule's measure was unclear | Size called above L, not split (coordinator): one measurement kept because a second pre/post pair costs about $3. Decision 10 replaced by a projected-total rule after item 4c (`A ÷ 4 400 × 12 100 > ≈ 14 500`, honest estimates at 2.9 ×, mechanical lines included at 1 ×). At the expected ratio it does not fire; it guards against an overrun beyond Phase 23's (restated by the coordinator after round 1; baseline corrected to 5 230 by round 2 H1). `docs/p2-plan.md` 24b row updated |
| spec | agent review round 1 (H2, high) | The patch-skip rule was per index; a patch of another column could refresh `dirty_since` of a dirty position | Apply step 2.1 and `replay_exact`: an unnamed position is skipped with no comparison, refresh, move or count. Test: a stock patch on a price-dirty row leaves `D_price` and `dirty_since` unchanged, live and in replay (exit 2, item 4b) |
| spec | agent review round 1 (H3, high) | The crash loop's two-position `side_v` came only in item 9, after the file format | Side table `w` and two-position `side_v` move to item 6, checked per position with the loaded-equals-fresh-build check; the facet-count check stays in item 9 (exit 7, items 6 and 9) |
| spec | agent review round 1 (M1, medium) | A v1 index file under a v5 manifest was said to be `Unsupported` | It is X1 `CheckpointCorrupted` and rebuilt (Phase 14 P3); test (exit 4, item 2) |
| spec | agent review round 1 (M2, medium) | Item 2 and item 6 split the file format unclearly | Item 2 writes the full v2 body with `position_count = 1`; item 6 only lifts the one-position rule (exit 4) |
| spec | agent review round 1 (M3, medium) | The footer count and X5/X6 for banded positions were unstated | Footer `count = Σ value_count`; X5 (Int64 band numbers `0..=band_count`, ascending) and X6 (`≤ min(limit, band_count + 1)`) for banded positions (Data formats) |
| spec | agent review round 1 (M4, medium) | The logged-unpersisted manifest form was unspecified | The checkpoint writes the existing kind 4 `rebuild-required` entry; checkpoint-then-reopen test (exit 4, item 5) |
| spec | agent review round 1 (M5, medium) | `lower` and `pruned_at` per position or per index was unstated | Both index-wide, with the soundness argument (Prune); loom extended with a reader between the old and new `lower` reading another position (exit 7, item 4c) |
| spec | agent review round 1 (M6, medium) | Decimal bounds could have the wrong scale; bad logged definitions were unhandled | `Bands::new` requires `ty.admits(bound)`; wrong-scale and out-of-precision tests; catalog replay of a bad logged `CreateIndex` is a corruption error; e-shop bounds are `Decimal(14, 2)` (exit 5, Types, Data formats) |
| spec | agent review round 1 (M7, medium) | Post `facet-sel` with `--multi` only could not separate the refactor's cost from the positions' | Each post run also runs `facet-sel` without `--multi`, gated at 1.15 × pre; post run time 22–25 min, total ≈ $3.5, budget $4.0 (exit 6, Measurement) |
| spec | agent review round 1 (M8, medium) | Item 4a and the last review round were too large | 4a split into 4a (root and positions) and 4b (writer apply and build), with the prune now 4c; rounds after 7–8 and 9–10 (Work items) |
| spec | agent review round 1 (M9, medium) | The M5 site list was incomplete | Site table in exit 1, with `apply_mutation`, `unchanged`, `from_loaded`, the `facet_plan` validation, the `evaluate`/`meets` rechecks and `rizzdb-query`'s `Counter::fold` added, a test each |
| spec | agent review round 1 (L1, low) | Newer-format refusals and the old-format list | Newer-format refusal tests; `FORMAT_5` in the old-format list; D2 means no downgrade (exit 4) |
| spec | agent review round 1 (L2, low) | After a cut, the multi-column test entry could leave CI | The test-only entry and items 4a–4c's tests stay in CI (Test plan, decision 10) |
| spec | agent review round 1 (L3, low) | Post's crossings should be reported next to pre's | Reported per operation against `f_price_band` and `f_stock_band` (exit 5) |
| spec | agent review round 1 (L4, low) | No banded `Timestamp` in the model (`at` is nullable) | `lines.placed` NOT NULL `Timestamp`, banded in the model's facet index (exit 7, item 9) |
| spec | agent review round 1 (L5, low) | Band counts did not carry their bounds; `explain` only for the first position | `FacetCounts::bands`; `explain_facets` golden for a non-first position (exit 3) |
| spec | agent review round 1 (L6, low) | ADR-0033 did not say what it amends; no schema-evolution note | ADR-0033 lists its amendments of ADR-0031 and ADR-0032 and a schema-evolution section |
| spec | agent review round 1 (L7, low) | Plan update, decision-log row, column-id shift | `docs/p2-plan.md` 24b row and section updated; the decision-log row drafted as decision 15 (added on approval); the post column-id shift stated (exit 5) |
| spec | agent review round 2 (H1, high) | Decision 10's baseline miscounted items 1–4c (1 700 non-mechanical + 300 mechanical, not 1 400) | Baseline ≈ 5 230; projection `A ÷ 5 230 × 12 100`, fires above ≈ 14 500, at `A` ≈ 6 270; expected `A` 4 700–5 600 and projection 10 900–13 000, so the rule does not fire (decision 10) |
| spec | agent review round 2 (M1, medium) | A newer WAL segment refusal could swallow torn or junk headers | Unsupported only with a valid 28-byte header CRC under the format-6 layout and a format byte above 6; otherwise the torn/junk handling; torn-header test with a high format byte (exit 4, item 2) |
| spec | agent review round 2 (M2, medium) | Nothing stopped a checkpoint (help or regular) from persisting an unpersistable index | `Inputs::persistable`; `decide_capture` returns `RebuildRequired` while it is false; item 5's test runs a regular and a help checkpoint (exit 4, item 5) |
| spec | agent review round 2 (L1, low) | The loom reader between lowers had one stated outcome | Both stated: exact from the old root, `NotCovered` from the new (exit 7, Concurrency) |
| spec | agent review round 2 (L2, low) | Index-wide `lower` narrowing coverage was not a limit; fallbacks unreported | Known limit added; e-shop reports facet `NotCovered` fallbacks (exit 5) |
| spec | agent review round 2 (L3, low) | Item 6 lifted only the multi-column half of the unpersisted rule | Item 6 lifts both: several positions and banded one-position indexes (exit 4, item 6) |
| spec | agent review round 2 (L4, low) | (no change requested) | No change |
| spec | agent review round 2 (ADR) | ADR-0033 decision 2 said only "own cursor and keep-sets" | Decision 2 now reads: each position has its own cursor and keep-sets; `lower` and the prune point are index-wide |
| 1 | agent review (low) | `tests/index.rs` refusal loop asserted `contains("m")` (vacuous) | Asserts `"m"` in quotes and "not supported yet" (note 2) |
| 1 | agent review (low) | `plan.rs:428` allocated an ordered index's columns through `columns()` | `IndexDef::ordered_columns()` borrows (note 2) |
| 1 | agent review (low) | `Bands::decoded` public and unchecked: `band_of` could panic past 255 bounds, wrong when unsorted | Documented unchecked, `band_of` saturates, `admits` tests with bad decoded bounds; replay test reaches `admits` (note 2) |
| 1 | agent review (nit) | `seven` held six positions; a redundant sort after a `BTreeSet` | Renamed `repeated`; sort removed (note 2) |
| 3 | agent review (medium) | `create_bitmap_index_unlogged` was `pub`, reachable through `Engine`'s deref | `#[cfg(test)] pub(crate)` (note 4) |
| 2 | agent review | `segment_holds_data` false for a newer segment: `Engine::create` could delete it | True for `newer_segment_format`; tested (note 3) |
| 2 | agent review | The version-1 `.idx` case checked only the "file check: " prefix | Asserts X1 and the magic (note 3) |
| 2 | agent review | No test of the value-tag side fix's effect | Unbanded `Date`, `Decimal`, `Timestamp` index files load without a rebuild (note 3) |
| 2 | agent review | A logged bitmap `CreateIndex` of several positions would open as position 0 only | Refused at open with `Unsupported` (tail and checkpoint history); files unchanged (note 3) |
| 2 | agent review | Payload-format-4 fixtures write format 5's kind-1 layout | Documented: fixtures of older formats are never decoded (note 3) |
| 4b | agent review (medium) | The replay half of the seven-position test could not detect a replay without H2 | Whole price image and `dirty_since` compared, a row outside `D_price` added, a two-position replay-and-settle test; both fail with the mutant (note 6) |
| 4b | agent review (low) | Position 0's `dirty_since` unchecked in `two_position_history` | Checked at both positions (note 6) |
| 4a | agent review (low) | `IndexRoot::heap_bytes` missed the positions slice | Counted (note 6) |
| 4a | agent review (low) | Nothing kept the index-file writer to one position | `debug_assert_eq!` until item 6 (note 6) |
| 4b | agent review (nit) | A comment said stock 9 → 8 | 1 → 8 (note 6) |
| 4c | agent review (medium) | The two-position loom test passed with a no-op install of position 1 | Asserts band 0's bit gone unless nothing was selected or the row was skipped (then it stays in `D_1`), and `lower` raised; the mutant fails (note 7) |
| 4c | agent review (low) | `check_superset` at the pin unasserted | `assert!` (note 7) |
| 4c | agent review (low) | Tautological `root.lower <= at` in the loom reader | `root.lower == 2` (note 7) |
| 4c | agent review (nit) | Doc comments still said one trigger per index; `size_prunes` doc | Per position; one per task step (note 7) |
| 5 | agent review (low) | The help step of item 5's test (now `multi_column_and_banded_index_files_load_at_open`) cannot fail | Said in a comment (note 8) |
| 5 | agent review (low) | Stale "the unlogged test entry" comments (`index.rs`, `index_file_tests.rs`) | Name `create_bitmap_index` (note 8) |
| 6 | agent review (medium) | The crash loop's side commits only inserted: `w` never crossed a bound, no side update or delete | Side updates of `w`, `v` or both and deletes; `side_writes` oracle; pins searched again (note 9) |
| 6 | agent review (medium) | Nothing asserted that a recovery loaded `side_v` from its file | `CrashStats::side_v_loaded`, asserted ≥ 1 in the pinned tests (note 9) |
| 6 | agent review (low) | `check_bitmap_index_fresh` compared only bitmaps, D and latest; its precondition was too broad | Whole image minus `lower`, bit counters, position count; precondition stated (note 9) |
| 6 | agent review (low) | The long `PIN_LSM_PREALLOCATED` comment line | Wrapped (note 9) |
| 6 | agent review (low) | The running X2 check shared the end check's message, untested alone | Distinct reason, tested at position 0 (note 9) |
| 6 | agent review (low) | No crafted X5–X8 or X11 cases at position 1 | X6, X7, X8 (value and D), X5 order, X11 type at position 1 (note 9) |
| 6 | agent review (low) | X10's per-position bounds leave slack across positions | Cross-position check in `from_loaded`, tested (note 9) |
| 6 | DoD (review fixes of items 5–6) | `ordered_index_histories_match_the_model_on_every_storage` asserted ≥ 5 per outcome over random seeds; one run saw 3 | Fixed seed set, smallest count 15 (note 10) |
| 8 | agent review (medium) | One mode per column was not enforced: a raw selection read as bands next to a band count, a raw count counted bands, a raw and a band count counted twice | Mode per selection and count (`FacetBy`), `banded()` derived; a mixed use is `InvalidQuery` on every path; test of the three shapes (note 11) |
| 7 | agent review (low) | `rows_fetched >= 5` in the band-crossing test | `== 5`, exactly `D_w` (note 11) |
| 8 | agent review (low) | Forced `Bitmap`/`Fetch` could refuse any query in the path tests | Expected refusals computed by the tests' own rule, an answer required otherwise (`facet_bands.rs`, `facet_paths.rs`; note 11) |
| 7 | agent review (low) | `BitmapScan` and `Estimate::rows` docs said "index" | "Position" (note 11) |
| 8 | agent review (low, optional) | `explain_facets` on `Scan` did not name the band columns' positions | `Bands` line (note 11) |
| 7 | agent review (low, optional) | The pinned differential lost its random seeds | `n / 10` random seeds per storage, not counted (note 11) |
| 9 | implementation (deviation) | Facet reads after a drop need ops generated while the index is dropped | After a `DropFacet`, a tenth of the `lines` facet ops still address the facet index (all targets answer `NotCovered`); the facet differential counts over a fixed seed set (note 12) |
| 10 | implementation (deviation) | The emulation's `index_scan` read single-column indexes the post shape drops | One-condition `bitmap_scan` of the brand or category position, bands computed by the client; report labels kept, entries per position (note 13) |
| 9 | agent review (medium) | Facet-index reads could pass through the scan fallback unseen (a keep-sets mutant passed) | Facet-index fallbacks counted apart and required 0; the mutant fails (note 12) |
| 10 | agent review (medium) | The price-position dirty-insert line partly measures the prune cadence | Change ratio, prune installs and rows cleaned per position in the report, text and a JSON line; the gate unchanged (note 13) |
| 9 | agent review (low) | The cross-check's non-vacuity check was vacuous | D required at every position (note 12) |
| 9 | agent review (low) | The cross-check never checked right after a prune with snapshots kept | Checks after complete prunes, half with the pinned and an older snapshot kept (note 12) |
| 10 | agent review (low) | `--multi`'s shape was not asserted | `FacetSelPoint::bitmap_positions` asserted; mutant fails (note 13) |
| 10 | agent review (low) | The e-shop tests did not pin the bands' bounds | Hand-computed rows on and one cent below bounds, stock 1; both bound mutants fail (note 13) |
| 10 | agent review (low) | The price patch's size was not pinned | 37 bytes (note 13) |

## Retro

- **Equal counts are not a gate.** The price- and stock-position lines met their gates by
  construction: no prune ran in the e-shop's windows, so D only grew and a dirty insert was a
  row's first band change, the same on both sides. The lines prove the banded position decides
  exactly as the derived column did, which is what the cost model said. They could not have
  shown a regression. A dirty-set gate should say whether prunes run in its window, and the
  report now carries the change ratio and the prune installs to show it (M2).
- **What the shape changed, it changed as modelled.** One capture per facet operation (from
  six), one apply per products commit (0.143 × applies per commit), one build scan (load
  0.85 ×), WAL bytes 0.957 ×; each of these with a cost model is within it (applies 1/7, WAL
  0.95–0.98 ×), and the deterministic ones are equal in every run. The facet itself stayed at
  1.01 × p50, within the latency cost model's 0.95–1.0 × (one capture, the same container
  work) up to the runs' spread.
- **Two latency gates missed at small absolute size.** The `facet_global` p50 rose by about
  5 µs on a 35 µs operation that the shape change touches only through its plan. The 1 % row
  lookup's runs spread more widely than its 15 % margin, while the same point with `--multi`
  was faster than pre. Microsecond gates on small operations need either more samples or a
  margin set from the pre runs' own spread; that is input for the next phase's specs, not a
  reason to move these.
- **Reviews kept finding test oracles that could not fail.** The rounds after items 5–6, 7–8
  and 9–10 each found a check that passed by construction (an aggregate fallback count, a
  vacuous non-vacuity assertion, forced paths allowed to refuse anything, bounds no test
  pinned), and one rule that read a mixed raw and band use silently. Each was fixed with a
  mutant shown to fail. Asking "which mutant
  would this catch?" in the item itself would have saved those rounds.
- **For next phases:** time the e-shop's microsecond operations over more samples, or gate them
  on the closed loop's p50 as well; give the e-shop a prune cadence in its window if a phase
  needs to measure crossings rather than first entries.
