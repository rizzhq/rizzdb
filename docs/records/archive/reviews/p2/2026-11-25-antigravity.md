# P2 independent review — process, architecture and component quality (Antigravity)

- **Date:** 2026-11-25
- **Reviewer:** Antigravity (independent review agent; code, specs, ADRs, decision log and raw GCP outputs inspected directly, nothing built or run)
- **Commit reviewed:** `7f1abbfe45d39bed0f3ebbeca9b6e8d202894f0b` (Phase 27 close)
- **Scope:** P2 development process (Phases 18–27, `docs/development-process.md`, `docs/specs/phase-18..27*`, ADR-0023–ADR-0040, `docs/p2-decision-log.md`) and full-codebase architecture and component quality (`crates/*`, `tests/model`, `scripts/`).

---

## 1. Executive verdict

**P2 is a strong engineering milestone.** Over roughly 10 calendar days (2026-11-14 to 2026-11-24; 11 phases, 340 commits, 18 ADRs), RizzDB moved from a single-threaded prototype bottlenecked by `fsync` inside a global commit mutex to a genuine HTAP storage engine measured on honest NVMe hardware:

| Metric (`c3-standard-4-lssd`, NVMe) | Phase 18 baseline | Phase 27 final | Improvement |
| --- | --- | --- | --- |
| E-shop closed-loop commits/s | 36 | **1,341** | **37×** |
| E-shop half-load checkout p99 (scheduled) | 884 ms | **4.51 ms** | **196×** |
| Group commit W16 / W1 (NVMe / pd) | 0.94× / 0.90× (max 206 ms) | **4.47× / 6.79×** (max 38.6 ms) | met |
| Filtered facet p99 (+ 5 unrelated facets) | 1,015 ms (1,534 dirty) | **14.64 ms (0 dirty)** | **69×** |
| Analytics 10 M warm vs DuckDB (1 thread) | Q2 53×, Q3 60× | **Q2 2.77×, Q3 2.37×** | **~20–25×** |
| Analytics 50 M warm vs DuckDB (1 thread) | unmeasured | **Q2 2.84×, Q3 2.43×** | met |
| Write amplification (100 commits/s, equal work) | 58.4× (40.7× pre) | **4.16×** (rate ratio 0.9995×) | **~10–14×** |

All seven P2 exit criteria are reported met (criteria 6 and 7 with recorded narrowings or proxies). Zero `unsafe` blocks and zero `.unwrap()` calls exist in production engine code (only `crates/rizzdb-bench/src/peak.rs` uses `unsafe`, enforced by workspace lints and `scripts/check-disallowed.sh`).

However, inspecting the code, specs, and raw measurement logs directly reveals **three structural debts** that [p2-review-brief.md](../../p2-review-brief.md) either omits or understates:

1. **Process drift and artifact bloat:** phase specs grew 14× (from 279 lines in Phase 18 to **3,997 lines** in Phase 25), documented rules diverged from actual practice, a mandatory `ultra` code review on a trust-boundary change (`27a/2`, commit `0766432`) was silently skipped, and raw benchmark outputs in `docs/experiments/raw/` added **1,127 files / 240,968 lines / 8.78 MB** to git (53% of all lines and 75% of all files in the repository).
2. **Broken crate boundaries:** `rizzdb-txn` grew into a monolithic whole-engine crate (**47,469 LOC in `src/`**, ~32,800 prod LOC; 75,606 LOC including `tests/`), absorbing ~6,500 prod LOC of LSM/colscan code and ~7,900 prod LOC of bitmap/facet/index code, while `rizzdb-column` shrank to a 1,258-LOC shell holding only the row-tree memtable. Phase 19 split the *file* `lib.rs`, but `EngineInner` remains a 48-field god object with 15 `impl EngineInner` blocks across 14 files.
3. **Concrete bugs, hot-path allocations, and an explainable checkout tail:** direct inspection found an OOB panic vector in `DataType::Decimal`, an unsigned underflow race in `SpareMaker::make`, a `checkpoint_wal_mark` race in `storage.rs`, a heap `Vec<u8>` allocation on *every* `BlockCache` access, full `serde_json` parsing on every `NULL` in `Json` columns, and strong evidence explaining both the 184 ms half-load checkout tail and an unreported **2.35–2.45 s** closed-loop tail in `eshop-nvme.txt`.

---

## 2. Process review (Phases 18–27)

### 2.1 Quantitative summary

- **Window & cadence:** `2026-11-14T20:51Z` → `2026-11-24T15:53Z` (9.8 calendar days), **340 commits** on `main` (~34.7/day).
- **Fix/review churn:** **99 commits (29.1%)** are fix or review-fix commits (`58` start with `fix`; `82` explicitly reference `review`). **49 commits (14.4%)**, including all of Phase 27, do not follow Conventional Commits (`docs/development-process.md:131`).
- **Specs & ADRs:** 11 P2 specs total **15,934 lines** (1.36 MB), ranging from 279 lines (Phase 18) to 3,997 lines (Phase 25) and 2,400 lines (Phase 26). P2 added **18 ADRs** (0023–0040).
- **Review activity:** **21 spec review rounds** (302 findings) and **245+ logged code-review rows**.
- **Repository footprint growth (`2797dbc` → `7f1abbf`):**
  - `crates/`: +64% (3.73 MB → 6.12 MB; 158,644 lines)
  - `docs/specs/`: +109% (1.22 MB → 2.55 MB)
  - `docs/experiments/raw/`: **0 → 1,127 files / 240,968 lines / 8.78 MB** (53.4% of total repository lines, 75.2% of total files)

### 2.2 What worked well (keep for P3)

1. **Independent agent reviews caught severe correctness and durability bugs that passed all tests:**
   - *Spec reviews:* Phase 20 round 2 caught a durability-leader vs. drainer deadlock and a torn-group bit-rot hole (driving WAL format 3 `synced_through`; `phase-20-commit-pipeline.md:414-416`). Phase 22 round 1 caught silent patch-replay base corruption (`base_ts`; `phase-22-keys-and-types.md:1393`). Phase 23 round 1 caught missing deltas for pre-`T0` writers (`index_version`) and tombstone elision during backfill (`phase-23-ordered-secondary-indexes.md:1396-1397`). Phase 26 round 3 caught a close-barrier deadlock across `stop_tasks` (`phase-26-operations-base.md:2328`).
   - *Batched code reviews:* Phase 20 caught concurrent `fdatasync` error swallowing (`errseq`; `phase-20-commit-pipeline.md:422`). Phase 23 caught 3 high/must-fix bugs including an open refusal after drop+flush+crash and an equality-prefix scan silently dropping `NULL` rows (`phase-23-ordered-secondary-indexes.md:1423,1430-1431`). Phase 25a caught quadratic `GroupBuilder::estimate` (6.46 s → 0.115 s; `phase-25-...md:3900`), 7 untested `read_chunk` corruption rules (`:3913`), a release-mode `usize::MAX` overflow dropping scan rows (`:3947`), a refused-open manifest leak (`B2`, `:3953`), and deletion of manifestless Phase 25a WALs (`B4`, `:3960`). Phase 26 caught an infinite compaction loop at `l0_trigger = 1` (`phase-26-operations-base.md:2340`) and a per-thread-not-per-engine close gate bug (`:2343`).
   - *Key lesson (Phase 23 retro):* Reviewing **batches of 3–4 related items** caught cross-item interaction bugs (drop meeting flush, failed create meeting flush) that single-item reviews miss.
2. **Strict pre-registration of targets (decision log row 6):** Not a single gate was moved after seeing measurements — even when Phase 25a's Q3 landed at 3.02× (within DuckDB's 1 ms print resolution). That discipline directly forced the clean, targeted Q3 fix in Phase 27a.
3. **Deterministic counter gates and host-calibrated prediction:** Counter gates (`rows_fetched`, `dirty_inserts`, `values_checked_fused`, `wal bytes/commit`) removed VM timing noise. Phase 27a's GCP prediction rule (applying local fractional savings to GCP per-step times before writing code) predicted **2.40×** and measured **2.41×** (`phase-27-p2-measurements.md:539-541`).
4. **Mutation-checked tests:** Adopted after Phase 24b exposed vacuous test oracles (`phase-24b-...md:1702-1707`); Phases 25–27 demonstrated strong mutant-kill rates (e.g., 16/16 caught in 25a A7 and A9).
5. **Cloud Run GCP gateway & staged measurement:** Ephemeral Spot VMs with self-cleanup, reading run 1 before launching runs 2–3 (`phase-27-p2-measurements.md:695-696`), mid-phase diagnostic runs (`p26a-check-1`), kernel recording + pre control runs on image drift (`p22-pre-4`), and pre-registered reuse rules (Phase 27 decision 17 saved ~$1.6 and ~6 h).
6. **Self-verifying mechanical invariants:** `scripts/check-disallowed.sh` tests its own fixtures to guarantee that rules for `Vfs`/`Clock`/`Executor`, `Row::slot`, `TableProbe`, single type dispatch (ADR-0026), `unsafe` confinement (ADR-0028), and deleted projection identifiers (ADR-0035) actually fire.

### 2.3 What did NOT work or caused waste and risk

1. **Spec bloat and review-round explosion:**
   - `docs/development-process.md:39-40` states *"One round is the rule."* P2 averaged 1.9 rounds/spec and spiraled on large phases: **Phase 25 took 4 spec rounds (84 findings, 3,997 lines / 361 KB)**; **Phase 26 took 3 rounds (45 findings, 2,400 lines / 203 KB)**.
   - Half of every large spec is an append-only execution diary (`Implementation notes`: 1,511 lines in Phase 25, 922 in Phase 24, 909 in Phase 26), making specs impractical to read as design contracts.
2. **Process-vs.-reality drift and silent skips:**
   - **Mandatory `ultra` code review skipped on a trust-boundary change:** `phase-27-p2-measurements.md:169,462-464` explicitly required `/code-review` at `ultra` if `27a/2` moved ADR-0034's fused check into a code-domain loop. Commit `0766432` did exactly that (`encoding.rs` `unpack_for` / `select_i64`), yet **no code review is recorded** in Phase 27's Review log (`:634-661`) or the decision log (`p2-decision-log.md:59`). Phase 25b/B5 also skipped agent review (`p2-decision-log.md:54`), and Phase 25a/A3 (`203cdb6`) was accidentally pushed unreviewed (`p2-decision-log.md:43`).
   - **Unused `Reviewed` status & fragmented review logs:** Only 14 of 139 work items across P2 were updated to `Reviewed` in their spec tables (9 of 11 specs left items permanently at `Implemented`). Phase 24 placed all 5 code-review rounds inside `Implementation notes`, leaving 0 code rows in `Review log`.
   - **ADR immutability violated in practice:** `docs/development-process.md:13` says accepted ADRs are never edited, yet at least 12 accepted ADRs (`0002`, `0012`, `0014–0019`, `0023–0024`, `0032`, `0034–0035`, `0037`) received `Amendment note` sections or inline edits; only ADR-0007 was formally superseded.
   - **Unregulated phase pipelining:** Phases 22–23 started before prior phases' measurements finished, pushing regressions across multiple phases.
3. **Systematic 2.1×–3.7× size underestimates and flawed LOC cut rules:**
   - Complex phases routinely overran line estimates by 2.1×–3.7× (heavily driven by review-mandated tests: 6,132 of 12,973 insertions in 25a A1–A6b and ~2,300 of 6,027 in 26a/2–3 were tests).
   - Because cut rules counted raw `crates/` insertions (including tests), **thorough testing penalized production features** (cutting RLE in 25a and hard-linked backups in 26a). Cut-rule formulas also contained bugs (e.g., Phase 26a listed `manifest-install`, already completed in `26a/0`, on its cut list).
4. **The 50-consecutive-workspace-runs rule (~10 h) and local DoD fragility:**
   - Proving one replaced load-sensitive test with 50 consecutive full workspace runs cost ~10 hours per series in Phase 25b/B5 (`p2-decision-log.md:51`).
   - Un-timeouted full DoD runs hit a 30-minute default tool limit in Phase 27 (`phase-27-p2-measurements.md:701-703`), and overlapping `nextest` runs collided on shared `CARGO_TARGET_TMPDIR` in Phase 25a (`phase-25-...md:3949`).
5. **Local vs. GCP mismatch and benchmark methodology traps:**
   - The developer VM lacks a PMU (`perf`) and exhibits ±20–50% noise: local Q3 was 2.34× while GCP was 3.02×; Phase 23 item 13b's callgrind gains did not move GCP warm point reads.
   - Gate & harness traps encountered: unnormalized closed-loop counts when throughput jumped 3.6×–8.2× (Phases 21, 24); a single `pre` run for a 1.2× latency gate (Phase 26); an unpinned GCE OS image shifting untouched latencies 10–18% (Phase 22); `rizzdb-memory` exiting `0` on `BOUND EXCEEDED` (Phase 27); missing `ulimit -n` check losing a 50-minute 50 M load to `EMFILE` (Phase 25a).
6. **Delegation blind spots and broken spend tracking:**
   - Uncalibrated $1/hr guesses made spend claims ~7× too high ($18.5 claimed vs. $3.4 actual on 2026-11-17, `p2-decision-log.md:39`).
   - Only 2 of 46 decision-log rows stopped for the user (rows 33(a) and 38). Autonomy delivered high velocity, but accumulated 5 narrowings/proxies, 7 deferred liveness/resource bounds, and the silent skip of `27a/2`'s `ultra` review.
7. **Git bloat from raw experiment dumps:**
   - Committing raw `.txt`/`.time`/`.json` dumps under `docs/experiments/raw/` added 240,968 lines / 1,127 files (8.78 MB) to `main`, polluting `rg` searches, `git log --stat`, and GitHub compare diffs.

---

## 3. Architecture & component quality review

### 3.1 Workspace layout & production vs. test LOC

| Crate | Total `src/` LOC | Prod LOC | Inline test/loom LOC | External `tests/` LOC | Assessment |
| --- | ---: | ---: | ---: | ---: | --- |
| `rizzdb-core` | 7,789 | ~4,687 | ~3,102 | — | Solid core; `query.rs` (899 prod LOC) misplaced here; a few API footguns |
| `rizzdb-log` | 24,339 | ~13,251 | ~11,088 | ~1,555 | High-quality durability core; heavy legacy-format archaeology |
| `rizzdb-column` | 2,305 | ~1,258 (+221 oracle) | ~826 | — | **Unjustified crate & misnomer**; dead projection code still runs on push |
| `rizzdb-lsm` | 12,733 | ~10,845 | ~1,888 | ~6,566 | Excellent format v2 & compaction; monolithic `run.rs`, `BlockCache` alloc bug, no fd bound or general compression |
| `rizzdb-txn` | **47,469** | **~32,800** | **~14,670** | **~28,137** | **Whole-engine monolith:** holds LSM authority/colscan (~6.5k prod) + entire index/facet stack (~7.9k prod) + `EngineInner` god object |
| `rizzdb-query` | 4,309 | ~3,315 | ~994 | ~4,443 | P0/P2 prototype due for P3 rebuild; keep kernels/facets/diff-tests, replace planner/exec; leaky `rizzdb-txn` coupling |
| `rizzdb-bench` | 14,799 | ~14,461 | ~338 | ~2,383 | 19 hand-parsed CLI subcommands mixing verification harnesses with benchmarks |
| `tests/model` | 6,509 | — | — | 6,509 | **Primary asset** — pure MVCC oracle keeping refactors safe |

### 3.2 Component-by-component evaluation

#### A. `crates/rizzdb-core`
- **Strengths:** Single type-dispatch point (`types.rs`, ADR-0026) works cleanly and is lint-enforced; small-buffer memcomparable `Key` (`key.rs:76-152`, 22 B inline, 8 B BE fast-path compare, total decoder); strongly-typed IDs (`ids.rs`); clean `ValueRange::i64_bounds` (`batch.rs:597-638`).
- **Weaknesses & bugs:**
  1. **OOB panic vector in `DataType::Decimal` (`types.rs:49-54`):** Public struct fields `precision: u8, scale: u8` bypass `DataType::decimal(p, s)`. Constructing `precision > 18` panics on `POW10[precision as usize]` (`types.rs:31, 460, 520, 639`). Wrap in a validated newtype.
  2. **Expensive `NULL` push in `Column::push` (`batch.rs:238, 248-250`):** Every `NULL` in a `Text` column allocates `Arc::from("")`, and every `NULL` in a `Json` column runs a **full `serde_json` parse** via `Json::parse("null")`. Use shared static empty `Arc<str>` / `Json` singletons.
  3. **Broken encapsulation in `Column` (`batch.rs:107-114, 145-158`):** `data_type` is private to stay synced with `data`, yet `pub data` and `pub validity` are public; `Column::new` silently tags `ColumnVec::Int64` as `DataType::Int64` (a footgun for `Decimal`/`Date`/`Timestamp`).
  4. **`query.rs` (899 prod LOC, 19% of the crate) does not belong in `rizzdb-core`:** Kept there only for `tests/model` and `Error::AccessPathUnavailable`. Also defines `impl From<...> for Value` inside `query.rs:98-120` instead of `value.rs` (omitting `Decimal`/`Date`/`TimestampMicros`), and hardcodes `DataType::Json` at `query.rs:365, 456` instead of `is_orderable()`.
  5. **`Bands::decoded` (`bands.rs:36-38`)** is `pub` without validating sort order or the 255-bound limit.

#### B. `crates/rizzdb-log`
- **Strengths:** `WalShared::sync` (`wal.rs:940-1063`) serializes `fdatasync` specifically against Linux `errseq` error swallowing; `synced_through` torn-group recovery (`wal.rs:427-467`); Manifest v8 salted edit log with sequential `seq`, hole checking, and O(edit) in-place `EditUndo` rollback (`manifest/edit.rs:224-337`); zero-listing runtime `Checkpointer` with `FileHold` (`checkpoint.rs:697-1194`); `StdVfs::lock` combining in-process canonical-path tracking + `flock` (`vfs.rs:291-318`); CoW-paged `SimVfs` (`sim.rs`); total codecs guarded by `Reader::count(min_size)` (`codec.rs`).
- **Weaknesses & bugs:**
  1. **Unsigned underflow race in `SpareMaker::make` (`wal.rs:1484-1486`):** `if spare_skip.load(Relaxed) > 0 { spare_skip.fetch_sub(1, Relaxed); }` is non-atomic; two concurrent callers seeing `1` wrap `spare_skip` to `u64::MAX`, permanently disabling spare preallocation. Use `fetch_update` or guard under the `spare` mutex.
  2. **Legacy format archaeology:** ~200+ prod lines of WAL format 1–5 refusal/framing code and stale doc comments (`wal.rs:65-68, 96, 111, 327, 1558`); dead single-variant enum `AnyManifest { V2(ManifestV2) }` (`manifest.rs:538-541`); residual `Option<FileRef>` on `SystemEntry`/`FullStateEntry` (`manifest.rs:174, 189`); brittle string parsing (`split_once(": ")`) of `Error::Unsupported` messages in `bootstrap` (`checkpoint.rs:1318-1324`).
  3. **Dead required `Vfs::local_dir()` method (`vfs.rs:105`) and unused `ExportMode`/`Exported::Linked`:** Hard-link export was cut in Phase 26, leaving `local_dir()` with zero non-test callers while forcing boilerplate across 10+ `Vfs` implementations.
  4. **Monolithic `manifest.rs` (1,777 prod LOC):** Should be split into types, snapshot codec, validation, and `ComponentEdit::apply` (matching `manifest/edit.rs`). Minor duplication in `Checkpointer::install` (`checkpoint.rs:956-1021`) and WAL segment double-counting in `try_cleanup` (`checkpoint.rs:1187-1192`).

#### C. `crates/rizzdb-column` — retire and fold into `rizzdb-lsm`
- After Phase 25b retired resident projections (ADR-0035), `rizzdb-column` holds only **~1,258 real prod LOC** (row-tree memtable `DeltaWriter`/`DeltaRoot`/`DeltaCursor`, `Arena`, `SetOnce`, `MemSchema`) plus 221 LOC of the P0 test oracle (`oracle::DeltaStore`).
- It is now a misnomer: on-disk columnar storage lives in `rizzdb-lsm`, columnar scanning lives in `rizzdb-txn`, and the other memtable (`keylog.rs`) already lives in `rizzdb-lsm` and imports `Arena`/`SetOnce` back from `rizzdb-column`.
- **Dead projection code still runs in production:** `Chunk.shadows`, `DeltaWriter.shadow_prefix`, `shadows_open`, `DeltaRoot::reclaimable_at`, and `entries_at_or_below` have zero production callers, yet every `DeltaWriter::push` (`log.rs:567-577`) still updates the bitset and clones `shadow_prefix` at every chunk boundary.

#### D. `crates/rizzdb-lsm`
- **Strengths:** Column Format v2 (`group.rs`, `encoding.rs`) is genuinely well engineered: per-chunk CRC32C (`G1`), dense O(1) sequence addressing, clean-group timestamp/kind elision, `FusedCheck` (`encoding.rs:454-592`) verifying structural/canonicality/zone rules in one pass with decoding, scan-resistant `BlockCache::peek_chunk`, and exact heap-byte accounting verified via `stats_alloc`. `compact.rs` has clean ADR-0037 tiered intra-L0 + overlap-ratio L0→L1 picking with an explicit termination proof.
- **Weaknesses & bugs:**
  1. **Heap `Vec<u8>` allocation on EVERY `BlockCache` access (`cache.rs:232-236`):** `BlockCache::shard` hashes `&[key.0.get().to_le_bytes(), key.1.to_le_bytes()].concat()` instead of a stack `[u8; 16]`. Also uses a `BTreeMap` LRU, fixed 16 shards that silently refuse to cache chunks larger than `capacity / 16` (`cache.rs:321`), and per-chunk shard re-locking in `Drop for RunHandle` (`run.rs:3097-3101`).
  2. **Unbounded open file descriptors (`run.rs:1720`):** Each `RunHandle` permanently owns `Box<dyn VfsReadFile>` (~24 fds per million lines; hit `EMFILE` during the 50 M load). Needs an fd/table cache or small-run coalescing (tracked for Phase 29).
  3. **Monolithic `run.rs` (3,319 prod LOC, 0 inline tests):** Combines format-0 and format-2 codecs, `RunWriter`, `Block`, `RunHandle`, `RunCursor`, and unconditional production `thread_local!` counters (`ROWS_MATERIALIZED` incremented in release `Block::value` at `run.rs:1576`). Split into `run/{format,writer,block,handle,cursor}.rs`.
  4. **No general-purpose compression & wasteful encoding selection:** Zero LZ4/Zstd support; `Encoding::Rle = 6` (`encoding.rs:16, 62, 89`) is an unimplemented stub; `candidates()` (`encoding.rs:1435-1496`) eagerly materializes *every* candidate encoding (including full dict sort/dedup and cloning `Vec<Value>` even for high-cardinality text/JSON) just to discard the losing buffers.

#### E. `crates/rizzdb-txn`
- **Strengths:**
  - **Commit pipeline (`pipeline.rs`):** Very clean, loom-tested flat-combining group commit with three watermarks, unwind-safe `LeaderGuard`, and `lowest_pending_sync` preventing `Async` commits ahead of `Sync` commits from stalling on `fsync`.
  - **Lock-rank enforcement (`locks.rs`):** 10 debug-checked ranks (`GATE=0` → `LEAF=10`) plus `assert_outside_commit_section` and `assert_not_held(&[COMMIT, AUTHORITY])` on manifest locks.
  - **Close barrier & owned sessions (`close.rs`, `accessors.rs`, `txn.rs:90-142`):** Loom-tested per-engine re-entrant `CloseState`, zero code duplication between `Txn<'e>` and `OwnedTxn` via `EngineRef<'e>`, and disciplined drop ordering (`dir_lock` and `engine` declared last).
  - **Online backup (`backup.rs`, 260 LOC):** Crisp 7-step protocol, unlocked exports, manifest written last and removed first on error cleanup.
- **Structural weaknesses:**
  1. **Monolithic crate boundaries:** `rizzdb-txn` contains ~6,500 prod LOC of LSM authority & columnar scanning (`lsm.rs` 4,011 prod LOC with a 36-field / 12-mutex `LsmAuthority` and a 1,776-line `impl` block; `lsm/colscan.rs` 1,591 prod LOC with **zero transaction dependencies**; `merge_all.rs` 557 prod LOC of a **test oracle compiled into production**) plus ~7,900 prod LOC of indexing & facets (`index.rs` 2,740 prod + 3,018 inline test LOC mixing 6 concerns; `index_file.rs`, `facets.rs`, `pbitmap.rs`, `pmap.rs`, `synchronous.rs`, `handover.rs`, `build.rs`, `ordered.rs`). That is why `rizzdb-txn` depends directly on `roaring` and lacks a dedicated `rizzdb-index` crate.
  2. **Phase 19 split the file, not the god object:** `EngineInner` (`lib.rs:389-515`) still has **48 flat fields** (including 5 test-only hook mutexes), accessed directly by **15 `impl EngineInner` blocks across 14 files**, with `Engine: Deref<Target = EngineInner>` exposing dozens of `#[doc(hidden)]` hooks.
  3. **Trait bloat & leftover downcasts:** Phase 23 added 8 ordered-index methods onto `ApplySink` (`table.rs:379-440`), including overlapping pairs (`index_backfilled`/`index_is_backfilled` vs. `set_index_complete`/`index_complete`). `TableStorage` (25 methods) and `LsmProbe` (10 methods) have a single implementation (`LsmAuthority`). `SyncWriter::as_any_mut` (`synchronous.rs:63`, `index.rs:2072, 2081, 2278`) still downcasts to `IndexWriter` even though `IndexWriter` is the sole remaining implementation after Phase 25b.
- **Concrete bugs & performance/API gaps:**
  1. **Double commit-mutex acquisition on `Durability::Async` (`txn.rs:1564-1579`):** `sequence()` queues the commit and drops the commit mutex without calling `publish_ready`, then `await_visible` immediately re-acquires `sequence_section()`.
  2. **Undersized `ConflictTable::prune_budget` (`conflict.rs:16-18`):** `batch.max(writes * 2)` does not account for Phase 23 unique secondary index entries (`taken` + `freed` per unique index).
  3. **Race in `checkpoint_step` (`storage.rs:599-614`):** Reads `checkpoint_wal_mark` before acquiring `checkpoint_run`; on error after a concurrent explicit checkpoint succeeded, line 614 overwrites `checkpoint_wal_mark` backwards.
  4. **No explicit fallible `Engine::close(self) -> Result<()>`:** Close runs only in `Drop for Engine` (`lib.rs:260-274`), where `seal_on_close()` silently discards errors (`let _ = section.durable.seal_wal();` at `lib.rs:809`). `Session` also omits `read_at(ts)`.
  5. **Hot-loop heap allocations in `lsm/colscan.rs`:** `LsmColumnScan::next_chunk` (`colscan.rs:1515-1559`) allocates `heads` and `holders` `Vec`s on every merge-loop iteration (`sources.len() <= 21`), and `slice()` (`colscan.rs:1376-1377`) allocates `puts` and `positions` `Vec`s for trivial contiguous ranges `p..q` on the bulk fast path.
  6. **Busy-spin in `wait_until_covered` (`maintenance.rs:294-300`):** Spins on `thread::yield_now()` instead of waiting on a condvar.

#### F. `crates/rizzdb-query`
- **Keep / evolve for P3:** 8-lane typed aggregation `Kernel` (`kernels.rs:629-956`), `cmp_slots`/`cmp_typed` (dict binary search), 3-path disjunctive facets (`facets.rs`), zero-copy `emit` (`exec.rs:141-178`), and the 4,443-LOC differential test suite.
- **Replace in P3:** `plan.rs` (hardcoded single-table rules, single-column PK point lookup only, single pushdown predicate, hardcoded `0.7`/`0.35` crossover constants) and `exec.rs` (materializes non-aggregate batches in `Acc::Many`, re-sorts ordered-index output by `RowId` only to sort again in `order_rows`, fallback `Aggregator` allocates `Vec<Value>` per row into a `BTreeMap`).
- **Coupling & hygiene:** `Reader` (`reader.rs:14-178`, 22 methods) mirrors `Txn` 1:1 and embeds concrete `rizzdb-txn` types (`IndexKeep`, `BitmapScan`, `FacetRequest`, etc.). Both `kernels.rs` (`:402-627`) and `experiments.rs` (`:1986-2085`) have `#[cfg(test)] mod tests` stranded in the middle of the file. Production hot paths unconditionally increment `thread_local!` counters (`FETCHED`, `GROUP_KEY_VALUES`, `KERNEL_ROWS`).

#### G. `crates/rizzdb-bench` & diagnosis of the "unexplained" checkout tail
- **Maintainability:** 14,461 prod LOC across 19 hand-parsed CLI subcommands mixing verification harnesses (`crash.rs`, `ltm.rs`, `shadow.rs`) with performance benchmarks (`eshop.rs`, `experiments.rs`, `scan_costs.rs`, `disk.rs`). `timed_queries` (`eshop.rs:2372-2390`) runs Q1–Q3 after a single `drop_caches()`, so Q2/Q3 "cold" timings share warmed handles/page cache from Q1.
- **Diagnosis of the checkout tail from raw `p27-p2-1` logs:**
  - `p2-findings.md` lists the half-load checkout tail (p99.9 38–87 ms, max 179–193 ms) as unexplained and does not mention the closed-loop maxima in `docs/experiments/raw/p27-p2-1/eshop-nvme.txt:22-24` (**`checkout` max 2.349 s, `price_stock` max 2.445 s**).
  - In `docs/experiments/raw/p27-p2-1/eshop-half-nvme.txt:32-39`, **service-time maxima** isolate the spike exclusively to **`checkout` (184.6 ms)** and **`price_stock` (173.8 ms)** — the exact two operations that write to the `products` table (while `cart` max is 20.4 ms, `history` 9.4 ms, `facet_global` 0.3 ms).
  - Because `eshop` follows Phase 18's protocol **without a background `Executor` and without WAL preallocation**, whenever `products`'s memtable freezes (or a WAL segment rolls over), a synchronous help-flush (run write + fsync + manifest edit) runs inline on the client thread inside `checkout` or `price_stock`. On a paced client, that ~180 ms stall delays subsequent scheduled operations (`cart`, `facet`, `history`) by ~174–180 ms (coordinated omission), while under closed-loop contention + conflict retries it climbs to 2.35–2.45 s.
  - **Action for Phase 28:** Add an `eshop` run with `ThreadExecutor` + default WAL preallocation alongside the Phase 18 compatibility run to confirm the tail disappears under realistic deployment settings.

---

## 4. Prioritized recommendations before P3

### 4.1 Process updates (`docs/development-process.md`)

1. **Cap spec length and separate execution diaries:** Keep phase specs ≤ ~800 lines (design contract, interfaces, formats, invariants, gates, work items); move `Implementation notes` exceeding ~200 lines into `docs/archive/phases/logs/phase-N-log.md`. Cap spec review at 2 rounds — if round 2 still yields blocking design defects, split the phase or run a spike instead of iterating 200 KB of prose.
2. **Codify batched code reviews with zero silent skips:** Pre-declare review checkpoints in each spec (every 2–4 items / ~1,000–1,500 non-test lines; `ultra` for WAL, recovery, MVCC, compaction, and format trust boundaries). Every `crates/` diff (including bounded fixes like `27a/2`) must have a `Review log` entry or an explicit waiver in the decision log before phase close. Make `Review log` the single canonical record (never bury code reviews in `Implementation notes`).
3. **Align ADR lifecycle with reality:** Formally distinguish `Supersedes` (reversing a decision → new ADR) from dated `Amendment notes` (clarifications or bounded follow-ups on an accepted ADR).
4. **Separate prod LOC from test LOC in sizing and cut rules:** Never let review-mandated tests trigger cuts of production features; validate that every cut-list item lies strictly after the cut checkpoint.
5. **Remove `docs/experiments/raw/` from git going forward:** Keep raw outputs immutable in the GCS bench bucket (keyed by run ID and commit SHA); commit only `docs/archive/experiments/phase-N-results.md` and a compact `run-manifest.json`.
6. **Codify benchmarking rules & replace the 50-run rule:** Require ≥ 2 `pre` runs for latency gates ≤ 1.25×, a pinned GCE image (or automatic control run on kernel drift), per-op normalized gates, non-zero exit codes on verdict failure in `rizzdb-memory`/`recovery`, and keep Phase 27a's GCP prediction rule + "read run 1 first". Replace 50 consecutive workspace runs (~10 h) with **100× targeted test runs under synthetic load + 3–5 full workspace runs**.
7. **Tighten delegation stop-and-ask triggers:** Stop for the user on (a) any narrowing/proxy/restatement of a milestone exit criterion, (b) skipping a required `ultra` review, or (c) deferring a liveness or resource-bound defect (`EMFILE`, unbounded catch-up) to the next milestone.

### 4.2 Code & architecture cleanup (before Phase 30)

1. **Retroactive `ultra` review of `27a/2` (`0766432`):** 389 changed lines on the `FusedCheck` trust boundary; close this process gap before formally closing P2.
2. **Targeted bug & hot-path fixes (small pre-P3 or Phase 29 slice):**
   - Fix `BlockCache::shard` heap allocation (`[u8; 16]` on stack) + per-shard batched `evict_file`.
   - Protect `DataType::Decimal` behind a validated newtype.
   - Replace `NULL` allocations in `Column::push` (`Arc::from("")`, `Json::parse("null")`) with shared static singletons.
   - Fix `SpareMaker::make` `spare_skip` underflow race (`fetch_update`) and `storage.rs` `checkpoint_wal_mark` race.
   - Call `publish_ready` inside `sequence()` for `Durability::Async` (1 commit-mutex hold instead of 2).
   - Include unique secondary index entries in `ConflictTable::prune_budget`.
   - Add fallible `Engine::close(self) -> Result<()>` (alongside `Drop`) and `Session::read_at(ts)`.
3. **Realign crate boundaries before building the P3 query engine:**
   - **Fold `rizzdb-column` into `rizzdb-lsm`** and delete dead `shadows`/`shadow_prefix` tracking from `DeltaWriter`.
   - **Move `lsm/colscan.rs` into `rizzdb-lsm`** (gating `merge_all.rs` under test/testing features) and remove per-iteration `Vec` allocations (`heads`, `holders`, `puts`, `positions`).
   - **Extract `rizzdb-index` from `rizzdb-txn`** (`pbitmap`, `pmap`, `index_file`, bitmap/facet structures and shared request/result types), removing `roaring` from `rizzdb-txn` and breaking `rizzdb-query`'s concrete dependency on `rizzdb-txn`.
   - **Decompose remaining monoliths:** encapsulate `EngineInner`'s 48 fields into cohesive sub-structs (`CommitPipeline`, `TaskManager`, `MaintenanceState`, `TestHookSet`), and split `rizzdb-lsm/src/run.rs` (3,319 LOC), `rizzdb-txn/src/lsm.rs` (4,011 LOC), and `rizzdb-txn/src/index.rs` (5,758 LOC).
   - **Gate test/bench instrumentation** (`thread_local!` hot-path counters, `pub mod testing`) behind a feature flag.
4. **Scope [p3-plan.md](../../p3-plan.md) cleanly:**
   - Combining engine bounds, crate cleanup, a from-scratch query engine, hash join, SQL frontend, server/wire protocol, replication, *and* partitions into one 10-phase P3 risks repeating Phase 25's complexity overload. Recommend scoping **P3 to Phases 28–34 (bounds, cleanup, query engine, SQL, server)** and moving **replication (35) and partitions (36) to P4**.
