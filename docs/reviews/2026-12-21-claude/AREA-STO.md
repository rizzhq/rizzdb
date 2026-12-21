# STO — storage engine and derived indexes: findings

Reviewer area: `crates/rizzdb-lsm`, `crates/rizzdb-store`, `crates/rizzdb-index`, key/value
encoding in `crates/rizzdb-core`, plus the derived-index stores in `crates/rizzdb-txn`
(`bitmap_segments.rs`, `json_bitmap.rs`, `fts.rs`) where they touch storage.
Binary under test: `/home/user/rizzdb/target/release/rizzdb-server` (release build of the reviewed tree).
All reproducers and evidence: `/home/user/rizzdb/docs/reviews/2026-12-21-claude/STO_*`.

**Bottom line:** I found no data-correctness defect in the storage engine. Every differential,
metamorphic, concurrency, old-snapshot and corruption probe passed (0 wrong answers, 0 crashes).
The two confirmed findings are both P2: the integrity checker reports failures on healthy
databases, and one documented index syntax does not parse.

---

## Findings (most severe first)

### STO-1 — P2 — `VERIFY DATABASE` / `rizzdb-server verify` report `FAILED [index_mismatch]` on a healthy database

- **Area:** `crates/rizzdb-txn/src/verify.rs` (index sampling checks for FTS and JSON-bitmap indexes).
- **Status:** CONFIRMED.
- **Evidence (code):**
  - FTS: the expected per-term document count is built only from `Value::Text` slots
    (`verify.rs:1249-1264`, `if let Value::Text(s) = row.slot(table_def, cid)`), but a FULLTEXT
    index may cover JSON columns (`USING FULLTEXT (name, brand, specs)` is the example in
    `README.md:65` and `docs/user-guide.md:146`), and the index does contain the JSON string
    tokens. The check then calls `fts_search(.., want_cnt + 4)` and compares
    `hits.ids.len() != want_cnt` (`verify.rs:1415-1426`), so any term that also occurs in a JSON
    value is flagged. (Side effect: the reported "is N" is capped at expected+4, so the message
    understates the real hit count.)
  - JSON bitmap: the expected count for a sampled `(path, Text("2"))` comes from
    `json_flatten_scalars` (`verify.rs:1228-1243`) and counts only string values, while
    `json_bitmap_eval` (`verify.rs:1388-1403`) returns rows where the path holds the number `2`
    as well as the string `"2"` (the index is a candidate superset for `->>` text semantics, which
    is what SQL needs).
- **Failure scenario:** any database with a FULLTEXT index over a JSON column whose values share
  a token with the indexed text columns, or a JSON bitmap index where a path holds a number and
  the same digits as a string. The online `VERIFY DATABASE` returns `FAILED`; the offline
  `rizzdb-server verify --data <dir>` exits with code 1. An operator who trusts the scrub will
  believe the indexes are corrupt (and any automation gating on the exit code fails), while
  queries are in fact correct.
- **Reproduction:** `docs/reviews/2026-12-21-claude/STO_verify_false_positive.sql` (3 rows per
  table), output in `STO_verify_false_positive.out.txt`:
  ```
  FAILED|…|[index_mismatch] vf.vf_ft: FTS hit count for term "oled" is 2, expected 1
  [index_mismatch] vj.vj_jb: JSON bitmap count for n=Text("2") is 2, expected 1
  ```
  The queries themselves are right (`fts_match('oled')` → ids 1, 3; `j->>'n' = '2'` → ids 1, 2).
  At scale (differential harness data dir, 8.3k rows): offline verify printed
  `VERIFY FAILED (34 finding(s))`, `exit=1`. I checked that these are not stale postings: for
  `alpha`/`beta`/`brown`, every `fts_match` hit contains the term in `t` or in `j`
  (0 unexplained hits), and the "expected" number equals exactly the rows with the term in the
  text column only (e.g. 1047 for `alpha`; real hit count 1241).
- **Known?** No matching issue in `docs/issues/` (searched for `index_mismatch`, "false positive",
  the message texts).

### STO-2 — P2 — Documented JSON-path bitmap index syntax does not parse; a JSON column cannot be combined with other bitmap columns

- **Area:** `crates/rizzdb-sql/src/parser.rs` (~2529, each index column is a bare `parse_ident`),
  `crates/rizzdb-query/src/sql/ddl.rs:480-483` (a *single* JSON column becomes
  `IndexKind::JsonBitmap`); docs `docs/user-guide.md:131-136`, `docs/postgresql-compatibility.md:80`.
- **Status:** CONFIRMED.
- **Evidence:** the user guide shows
  `CREATE INDEX … USING BITMAP (category_id, brand, price_cents BANDS (…), specs.color)` and the
  compatibility table lists `json_col.path`. The server answers
  `ERROR: invalid query: expected RParen, found Some(Dot)` (last line of
  `STO_verify_false_positive.out.txt`, statement `CREATE INDEX vj_doc ON vj USING BITMAP (j.n)`).
  The only working form is `USING BITMAP (json_col)` on its own, which indexes all paths.
- **Failure scenario:** a user copying the user-guide example gets a parse error. Docs and
  implementation disagree about a public capability; which side is wrong is a product decision.
- **Known?** No matching issue found in `docs/issues/` (searched `specs.color`, `json_col.path`).

---

## Observations (not counted as findings; some belong to other areas)

- **Silent rebuild of a damaged `.seg` at open.** A bit flip in a derived-index segment that
  fails validation at open makes the server delete the file and rebuild the index from the table
  (confirmed: `…083.seg` flipped → replaced by a new `…2053.seg`, `VERIFY` OK, answers correct).
  This is the designed behaviour (`crates/rizzdb-txn/src/recovery.rs:406-408`) and it is safe, but
  nothing is printed on the server's stdout/stderr, so media corruption under a derived index
  heals without the operator ever learning of it. Worth a log line.
- **pgwire message cap vs blob size (server reviewer's area).** `MAX_MESSAGE_LEN = 16 MiB`
  (`crates/rizzdb-server/src/wire.rs:19`); a single INSERT carrying ~60 MiB of parameters closes
  the connection (server stays up). Values near the documented 1 GiB blob limit are therefore not
  reachable through one SQL statement.
- **JSON number text form.** `'{"n":1e2}'::jsonb ->> 'n'` returns `1e+2` (PostgreSQL: `100`).
  Identical across row and column storage, so it is a SQL-compatibility matter, not storage.
- **Bands are not used by SQL plans.** Range predicates on a `BANDS` column planned as
  `TableColumnsScan`; bands serve the facet API. Results were equal to an unindexed twin.
- **Documented limits met during probing (not defects):** indexed TEXT over 16 KiB encoded key is
  rejected; bitmap-indexed columns must be `NOT NULL`; band bounds on DATE/TIMESTAMP need typed
  literals (`DATE '…'`).

---

## What I covered and what passed

Black-box probes (release binary; scripts in `docs/reviews/2026-12-21-claude/`, summary of
outputs in `STO_probe_results.txt`):

| Probe | Scope | Result |
|---|---|---|
| `STO_diff_storage.py` seeds 1, 2, 3 (up to 14 rounds, ~8.3k rows) | row vs column, with/without ordered + bitmap + JSON-bitmap + FTS indexes; random insert/update/delete with edge values (NULL, NaN, ±0.0, ±Inf, i64 min/max, 38-digit decimals, empty/long/blob-sized strings, Unicode, mixed-type JSON); CHECKPOINT / COMPACT / clean restart / kill -9 between rounds; ~700 queries per round | 0 divergences across tables, 0 answers changed by maintenance or restart |
| `STO_concurrent_invariants.py`, 240 s each on row and column | 4 writers preserving sum/count invariants, 4 readers checking them on every access path, CHECKPOINT+COMPACT loop | 0 violations (row: 55,541 commits, 206,787 reads, 894 maintenance cycles; column: 46,921 / 149,313 / 883); VERIFY OK |
| `STO_old_snapshot.py` (column 8 rounds, row 6 rounds) | an open transaction re-reads a query battery (incl. blobs) while another session churns and compacts | 0 changed answers |
| `STO_online_index_build.py` (column, 10 cycles, 54,727 writes) | indexes created/dropped under writes + maintenance; index answers vs non-indexable predicate forms | 0 mismatches of 480 checks |
| `STO_ordered_bounds.py` seeds 1–3 | composite ASC/DESC nullable ordered indexes vs unindexed twin; random range / IN / ORDER BY LIMIT; ~1,500 `OrderedIndex` plans per seed | 0 divergences of 2,500 queries each |
| `STO_fts_metamorphic.py` | table with update/delete history vs fresh table holding the same live rows: match sets and BM25 scores | 0 diffs (4,311 live rows) |
| `STO_corrupt_probe.py` | 300 single-bit flips in `.run` / `.seg` / `.blb` / `.sys`, restart, query battery, VERIFY | 0 wrong answers, 0 crashes; every flip ended as refuse-to-start, query error, VERIFY-detected, or (for `.seg`) silent rebuild |
| ad-hoc SQL (scratch only) | schema evolution (ADD COLUMN DEFAULT on old runs, drop + re-add same name with another type); 150k-row encoding extremes; JSON shredding round-trip (6,000 mixed-type docs); JSON-path predicates over 35 edge docs; band boundaries for all bandable types; blob sizes around 4 KiB and 1 MiB chunk boundaries up to 5 MiB with partial reads | all identical row vs column and before/after flush+compact+restart |

Code read with no defect found: order-preserving key encoding (`rizzdb-core/src/key.rs`: ints,
floats incl. NaN/−0, text escape/terminator, NULL markers, DESC inversion, composite tuples);
compaction picker, drop rule at the version horizon, `at_base` tombstone rule, trivial moves and
stale-install handling (`rizzdb-lsm/src/compact.rs`, `rizzdb-store/src/lsm/compact.rs`);
`MergeCursor` bounds, prefix scans and duplicate `(key, ts)` detection (`rizzdb-lsm/src/iter.rs`);
`probe_prefix` MVCC logic; zone maps (`colblock.rs`: NaN total order, 16-byte text truncation with
round-up, NULL counts); LZ4 decoder bounds; `RunFiles` eviction; BlockCache keys (file ids are
monotonic, never reused); BlobCatalog and blob GC liveness (`blobs.rs`, `retained.rs`,
`rizzdb-txn/src/retention.rs`); bitmap delta cancellation and `dirty_by_ts` persistence
(`rizzdb-index/src/segment/delta.rs`, `merge.rs`, `rizzdb-txn/src/bitmap_segments.rs`).

## What I did not cover

- No throwaway Rust property tests were run (nothing reached P0/P1 candidate status that needed
  one); key encoding and encoders were checked by reading plus SQL-level probes only.
- FSST and the typed column encoders/decoders on adversarial input **with a valid CRC** (I read
  only the LZ4 decoder; the bit-flip probe exercises CRC detection, not decoder robustness
  behind it).
- Memtable / KeyLog internals; colscan group/slice code line by line; roaring `pmap`/`pbitmap`
  internals; FTS segment format, WAND evaluator and tokenizer code (black-box only).
- Facet API and banded positions through the Rust API (SQL does not use them); bulk-load / COPY
  path; snapshot-pin revocation / "snapshot too old" paths.
- Crash-interrupted compaction and manifest/WAL recovery (other reviewer); transaction isolation
  logic (other reviewer).
- Blobs above 5 MiB (the pgwire message cap prevents larger single statements); the 1 GiB limit
  itself was not exercised.
- Concurrency runs were 4 minutes each on a shared, loaded host — long enough to cycle ~900
  checkpoints/compactions, not a soak.

## Housekeeping

- All servers I started are stopped (no process left on ports 55300–55399).
- `git status` shows only the untracked `docs/reviews/2026-12-21-claude/` directory; my files
  there are the 12 `STO_*` files. No tracked file was modified, no Rust test was added.
