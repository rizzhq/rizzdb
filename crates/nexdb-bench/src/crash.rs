//! The crash loop (Phase 7 spec, "Crash loop"): a deterministic single driver runs transactions
//! and maintenance until a halt, the file system crashes, the engine recovers and continues.
//! Each recovery must land on the last acknowledged commit `A`, or on `A + 1` when the commit in
//! flight had an unknown outcome; contents are compared by key (RowIds of lost inserts may
//! differ), and the rebuilt index must answer like the row store (Phase 25b: the projection
//! `items_p` is deleted; the forced table-columns aggregate is checked instead, and a second
//! bitmap index, `items_id` banded on `id`, is the second persisted representation of `items`:
//! it equals a fresh build and its band counts equal the recovered keys').
//!
//! With `--storage lsm` (Phase 13b exit criterion 3) the table is an LSM table with tiny
//! settings (memtable 4 KiB, run target 16 KiB, L0 trigger 2), the driver also runs storage
//! steps (`maintain`, `maintain_storage`; commits and GC land between flush and compaction
//! steps), and after **every install** (each new durable manifest: flushes, compactions,
//! lease extensions, checkpoints, re-persists) the content check reads what a crash keeps:
//! every table's rows from its component alone (a full-state file, or an LSM entry's runs
//! without memtable or WAL) at its replay point must equal the shadow validator's state there
//! (`ShadowValidator::state_at`).
//!
//! Phase 21 (ADR 0024: a commit applies only to the tables it touches): besides `items`, the
//! database has a hot side table that about a third of the driver's commits also write (a
//! multi-table transaction, one row keyed by the commit's timestamp), with an index of its
//! own, and a cold table written once at setup and never again. Every recovery checks both:
//! the side table holds exactly the side rows of the recovered prefix (keys and values), its
//! index answers like them, the cold table holds its one row; the install and checkpoint
//! content checks compare every table.
//!
//! Phase 22 (item 8d): half of the driver's `items` updates are patches
//! (`Txn::update_columns` of the changed slots), and a fifth of its commits write the
//! `lines` table, keyed `(order, line)` with `Decimal`, `Date` and `Timestamp` columns: two
//! lines keyed by the commit's timestamp, or a patch of an earlier line. Every recovery checks
//! `lines` by key order, point reads and a prefix range against the recovered prefix of those
//! writes (Phase 25b: no representation is rebuilt at a patch in its derived-only replay; the
//! projection that was, decision 10, is deleted).
//!
//! Phase 23 (item 11): the setup adds a non-unique ordered `items(category, value)` and a unique
//! `lines(price)`, and a separate stream creates and drops a run-time ordered index (one of
//! three, a unique build that fails among them) whose builds advance in `maintain()`. After
//! every recovery each ready ordered index equals a fresh build of its recovered table.
//! [`build_crash_points`] halts at every operation of one build (each build step), recovers and
//! checks the resumed build and the orphan scan.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexdb_core::query::{AccessPath, Query};
use nexdb_core::{Error, Timestamp, Value};
use nexdb_log::checkpoint::manifest_name;
use nexdb_log::files::file_name;
use nexdb_log::{DurableState, SimVfs, Vfs};
use nexdb_query::execute;
use nexdb_txn::testing::{ShadowValidator, manifest_contents};
use nexdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, TestHooks};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::data::{ITEMS, Zipf, gen_row};
use crate::shadow::{Change, Commit, change_of};
use crate::workload::{INDEX, engine_config, setup};

/// Outcomes of a crash loop.
#[derive(Debug, Default)]
pub struct CrashStats {
    /// Installs whose durable content was checked: new manifests with at least one table
    /// compared (agent code review of 13b item 7: checks that compared nothing are counted
    /// in `installs_not_compared`).
    pub installs_checked: usize,
    /// New manifests whose every table's replay point was below the validator's history (no
    /// table compared).
    pub installs_not_compared: usize,
    /// Installed LSM components checked against the validator (runs read at `replay_from`):
    /// the LSM crash loop's headline metric.
    pub lsm_components_checked: usize,
    /// Flushes and compactions (LSM storage only).
    pub flushes: u64,
    /// Compactions installed (LSM storage only).
    pub compactions: u64,
    /// Phase 26 (review of 26a/4): of `compactions`, intra-L0 merges (ADR 0037 rules 2 and 3).
    pub intra_l0_merges: u64,
    /// Crash/recover iterations.
    pub iterations: usize,
    /// Recoveries that landed on the last acknowledged commit.
    pub at_acknowledged: usize,
    /// Recoveries that included the in-flight commit (`A + 1`).
    pub with_in_flight: usize,
    /// Commits with an unknown outcome when the halt hit.
    pub unknown_outcomes: usize,
    /// Commits acknowledged across all iterations.
    pub commits: usize,
    /// Checkpoints written before a halt.
    pub checkpoints: usize,
    /// Commits made between the chunk reads of a checkpoint.
    pub interleaved_commits: usize,
    /// Recoveries that re-persisted (each checked for content equality like a checkpoint).
    pub repersists: usize,
    /// Phase 14 content equality (exit criterion 2): persisted index files decoded
    /// and checked against the shadow state at their `written_at`, after every checkpoint and
    /// every recovery (the files it loaded or its re-persist wrote).
    pub derived_files_checked: usize,
    /// Recoveries whose chosen manifest had persisted derived entries; each loaded exactly
    /// those representations and attached them at open (exit criterion 5, asserted).
    pub recoveries_loading: usize,
    /// Representations loaded at those recoveries.
    pub representations_loaded: usize,
    /// Phase 20: commits acknowledged as `Durability::Async`.
    pub async_commits: usize,
    /// Phase 20: recoveries below the last acknowledged commit (acknowledged `Async` commits
    /// lost, only together with every later one).
    pub async_lost: usize,
    /// Phase 20: recoveries that found a torn group (valid frames after the tear).
    pub torn_groups: usize,
    /// Phase 22: `lines` rows checked after recoveries (composite keys, new types, patches).
    pub lines_checked: usize,
    /// Phase 22: acknowledged `items` patches (`Txn::update_columns`).
    pub item_patches: usize,
    /// Phase 22: acknowledged commits that inserted `lines` rows.
    pub line_inserts: usize,
    /// Phase 22: acknowledged `lines` patches.
    pub line_patches: usize,
    /// Phase 23 (item 11): ordered-index creates and drops the driver committed during the
    /// run (`DDL_NAME`), and unique builds that failed over duplicates.
    pub index_creates: usize,
    /// Phase 23: drops of the driver's run-time index.
    pub index_drops: usize,
    /// Phase 23: unique builds that ended in `UniqueViolation` (and dropped the index).
    pub unique_build_failures: usize,
    /// Phase 23: halts that hit a maintenance round while a build was in each step (0 start,
    /// 1 scan with its chunk spills, 2 install with the merge, 3 flag, 4 validation, 5
    /// `IndexReady`), counted once per building index.
    pub build_halts: [usize; 6],
    /// Phase 23: builds a recovery found unfinished (resumed by `start_index_builds`).
    pub builds_resumed: usize,
    /// Phase 23: side inserts refused by a building unique `side(v)` (`UniqueViolation`).
    pub unique_refusals: usize,
    /// Phase 24b (review of items 5–6): acknowledged side updates (of `v`, of `w`, or both)
    /// and deletes, so codes change at both positions of `side_v` and `w` crosses bands.
    pub side_updates: usize,
    /// Side deletes acknowledged.
    pub side_deletes: usize,
    /// Recoveries that loaded `side_v` (two positions, one banded) from its index file.
    pub side_v_loaded: usize,
    /// Phase 25b (review of items B1–B2): recoveries that loaded both representations of
    /// `items` (`items_category` and `items_id`) from their files.
    pub items_both_loaded: usize,
    /// Phase 23: ready ordered indexes checked against a fresh build after recoveries.
    pub ordered_checked: usize,
    /// Phase 23: entries of those indexes checked.
    pub ordered_entries_checked: usize,
    /// Phase 26 (item 26b/5): backups the driver started (the backup stream).
    pub backups: usize,
    /// Backups whose destination, crashed, opened as a complete backup and recovered to `T`
    /// with the model's state at `T` (rows, indexes, side and `lines` tables).
    pub backups_restored: usize,
    /// Backups whose crashed destination `open` refused (`ManifestMissing` or `NotADatabase`:
    /// an interrupted backup).
    pub backups_refused: usize,
    /// Halts that hit a backup: on the source (the driver's halt) and on the destination (the
    /// stream's own halt).
    pub backup_halts: [usize; 2],
}

/// Shadow states at the `written_at` of persisted files the validator's history no longer
/// covers (a file kept or raised across a recovery predates the new validator).
type FileStates = BTreeMap<Timestamp, BTreeMap<nexdb_core::TableId, nexdb_txn::testing::TableRows>>;

/// Phase 14 content equality after a checkpoint or a re-persist: every persisted derived file
/// of the durable manifest decodes to the shadow state at its `written_at`
/// ([`nexdb_txn::testing::check_derived_files_with`]); the states of the files it holds are
/// kept for later checks.
fn check_derived(
    vfs: &SimVfs,
    validator: &ShadowValidator,
    previous: Option<&ShadowValidator>,
    states: &mut FileStates,
    stats: &mut CrashStats,
) {
    let shared: Arc<dyn Vfs> = Arc::new(vfs.crash(0));
    let rows_at = |ts| {
        validator
            .state_at(ts)
            .or_else(|| previous.and_then(|p| p.state_at(ts)))
            .or_else(|| states.get(&ts).cloned())
    };
    let mutated_in = |t, id, after, upto| validator.mutated_in(t, id, after, upto);
    let checked = nexdb_txn::testing::check_derived_files_with(&shared, &rows_at, &mutated_in)
        .unwrap_or_else(|e| panic!("content equality of a derived file: {e}"));
    let held: BTreeSet<Timestamp> = checked.iter().map(|(_, at, _)| *at).collect();
    for at in &held {
        if !states.contains_key(at)
            && let Some(state) = validator
                .state_at(*at)
                .or_else(|| previous.and_then(|p| p.state_at(*at)))
        {
            states.insert(*at, state);
        }
    }
    states.retain(|at, _| held.contains(at));
    stats.derived_files_checked += checked.len();
}

/// The durable manifest of `vfs` a recovery starts from, and the representations it
/// persisted (kind 5 entries).
fn recovered_entries(
    vfs: &SimVfs,
) -> (
    nexdb_txn::testing::RecoveredManifest,
    BTreeSet<nexdb_log::manifest::RepKey>,
) {
    let recovered =
        nexdb_txn::testing::recovered_manifest(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>))
            .expect("durable manifest");
    let persisted = recovered
        .manifest
        .derived
        .iter()
        .filter(|(_, d)| matches!(d, nexdb_log::manifest::DerivedState::Persisted(_)))
        .map(|(k, _)| *k)
        .collect();
    (recovered, persisted)
}

/// Exit criterion 5's forbidden fallbacks ([`nexdb_txn::testing::CONTENT_FALLBACKS`]).
fn assert_no_content_fallback(engine: &Engine) {
    let fallbacks = nexdb_txn::testing::content_fallbacks(engine.recovery_report());
    assert!(fallbacks.is_empty(), "rebuilt after a crash: {fallbacks:?}");
}

type Contents = HashMap<i64, (Arc<str>, Option<i64>)>;

/// What a backup's restore must hold (Phase 26, item 26b/5): the model at `T`.
struct BackupModel<'a> {
    ts: Timestamp,
    contents: Contents,
    side: BTreeMap<i64, (i64, i64)>,
    lines: &'a BTreeMap<i64, LineWrite>,
}

/// The crash loop's tables a restore is checked on.
#[derive(Clone, Copy)]
struct LoopTables<'a> {
    rows: i64,
    items_id: nexdb_core::IndexId,
    side: SideTables,
    lines: nexdb_core::TableId,
    ddl: &'a [nexdb_core::TableId],
    ordered: &'a [nexdb_core::IndexId],
}

/// Phase 26 (item 26b/5, exit 8's crash safety): crashes `dest` and opens it. It is refused as
/// an interrupted backup (`ManifestMissing` or `NotADatabase`; only if the backup failed), or
/// it is a complete backup: recovered to exactly `T`, with the model's rows, representations,
/// side and `lines` tables, and ready ordered indexes equal to fresh builds.
fn check_backup_restore(
    dest: &SimVfs,
    crash_seed: u64,
    config: impl Fn(&SimVfs) -> EngineConfig,
    succeeded: bool,
    model: &BackupModel<'_>,
    t: LoopTables<'_>,
    stats: &mut CrashStats,
) {
    let crashed = dest.crash(crash_seed);
    let restored = match Engine::open(Arc::new(crashed.clone()), config(&crashed)) {
        Ok(engine) => engine,
        Err(Error::ManifestMissing | Error::NotADatabase) if !succeeded => {
            stats.backups_refused += 1;
            return;
        }
        Err(e) => panic!("open of a backup (succeeded: {succeeded}): {e:?}"),
    };
    assert_eq!(restored.visible_ts(), model.ts, "the restore recovers T");
    assert_no_content_fallback(&restored);
    assert_eq!(
        engine_contents(&restored),
        model.contents,
        "restore at {}",
        model.ts
    );
    check_representations(&restored, &model.contents);
    check_items_id_index(&restored, t.items_id, t.rows, &model.contents);
    check_side_tables(&restored, t.side, &model.side);
    check_lines(&restored, t.lines, model.lines);
    let (n, _) = check_ordered_indexes(&restored, t.ddl);
    assert!(
        n >= t.ordered.len()
            && t.ordered
                .iter()
                .all(|i| restored.begin_read_only().index_readable(*i)),
        "the setup's ordered indexes are ready in the restore"
    );
    stats.backups_restored += 1;
}

fn apply(contents: &mut Contents, changes: &[Change]) {
    for (key, change) in changes {
        match change {
            Some(row) => contents.insert(*key, row.clone()),
            None => contents.remove(key),
        };
    }
}

fn engine_contents(engine: &Engine) -> Contents {
    engine
        .begin()
        .scan(ITEMS)
        .expect("scan")
        .into_iter()
        .map(|(_, row)| {
            let (key, change) = change_of(&row);
            (key, change.expect("a row"))
        })
        .collect()
}

/// Checks the rebuilt representations against the expected contents.
fn check_representations(engine: &Engine, expected: &Contents) {
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(60);
    assert!(engine.wait_for_index(INDEX, ts, wait), "index rebuilt");
    // Per category: count, SUM(value) (`None` if all values are NULL), keys.
    let mut per_category: BTreeMap<Arc<str>, (i64, Option<i64>, BTreeSet<i64>)> = BTreeMap::new();
    for (key, (cat, value)) in expected {
        let e = per_category.entry(cat.clone()).or_default();
        e.0 += 1;
        if let Some(v) = value {
            e.1 = Some(e.1.unwrap_or(0) + v);
        }
        e.2.insert(*key);
    }
    let tx = engine.begin();
    let q = Query::table("items")
        .group_by(["category"])
        .agg(nexdb_core::query::count_star())
        .agg(nexdb_core::query::sum("value"))
        .force_access_path(AccessPath::TableColumns);
    let aggregates: BTreeMap<Arc<str>, (i64, Option<i64>)> = execute(&tx, &q)
        .expect("column aggregate")
        .rows()
        .map(|r| {
            let (Value::Text(c), Value::Int64(n)) = (r.get(0), r.get(1)) else {
                panic!("shape")
            };
            let sum = match r.get(2) {
                Value::Int64(s) => Some(s),
                _ => None,
            };
            (c, (n, sum))
        })
        .collect();
    let expected_aggregates: BTreeMap<Arc<str>, (i64, Option<i64>)> = per_category
        .iter()
        .map(|(c, (n, s, _))| (c.clone(), (*n, *s)))
        .collect();
    assert_eq!(
        aggregates, expected_aggregates,
        "column-path COUNT and SUM after recovery"
    );
    for (cat, (_, _, keys)) in &per_category {
        let found: BTreeSet<i64> = tx
            .index_lookup(INDEX, &Value::Text(cat.clone()))
            .expect("index lookup")
            .iter()
            .map(|(_, row)| change_of(row).0)
            .collect();
        assert_eq!(&found, keys, "index lookup of {cat} after recovery");
    }
    // Phase 24 item 7 (exit 6): filtered counts over the category index.
    let mut values: Vec<Value> = per_category
        .keys()
        .map(|c| Value::Text(c.clone()))
        .collect();
    values.push(Value::text("absent"));
    check_filtered_counts(&tx, ITEMS, INDEX, 1, &values, ts.get());
}

/// Phase 24 item 7 (exit 6): after a recovery, `facet_counts_filtered` over `index` (on slot
/// `column` of `table`) with a random filter and a random selection on that index, each of
/// 1–3 of `values` (seeded by `seed`), equals counting the row store's rows at the same
/// snapshot: `matched` under both, and the index's counts under the filter alone (its own
/// selection is excluded).
fn check_filtered_counts(
    tx: &nexdb_txn::Txn<'_>,
    table: nexdb_core::TableId,
    index: nexdb_core::IndexId,
    column: usize,
    values: &[Value],
    seed: u64,
) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let pick = |rng: &mut ChaCha8Rng| -> Vec<Value> {
        (0..rng.random_range(1..=3))
            .map(|_| values[rng.random_range(0..values.len())].clone())
            .collect()
    };
    let filter = pick(&mut rng);
    let selection = pick(&mut rng);
    let got = tx
        .facet_counts_filtered(&nexdb_txn::FacetRequest {
            table,
            filters: vec![nexdb_txn::FacetSelect::new(index, 0, filter.clone())],
            selections: vec![nexdb_txn::FacetSelect::new(index, 0, selection.clone())],
            counts: vec![index.into()],
        })
        .expect("filtered counts after recovery");
    let rows = tx.scan(table).expect("scan");
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    let mut matched = 0;
    for (_, row) in &rows {
        let v = &row.values()[column];
        if filter.contains(v) {
            *counts.entry(v.clone()).or_default() += 1;
            matched += usize::from(selection.contains(v));
        }
    }
    assert_eq!(
        (got.matched, got.columns),
        (matched, vec![counts.into_iter().collect::<Vec<_>>()]),
        "filtered counts of index {index:?} after recovery: filter {filter:?}, selection {selection:?}"
    );
}

/// The crash driver's write-stall timeout (review of items B1–B2): a stall before the halt is
/// waited out this long on the real clock, so help steps slowed by a loaded machine no longer
/// end a run in `WriteStalled` (LSM seed 808 did with one second), while a stall that never
/// clears still fails the run. After the halt [`HaltClock`] runs [`HALT_SPEEDUP`] times as fast.
const DRIVER_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How much faster the [`HaltClock`] runs after the halt: a stalled commit then times out in
/// 0.3 s of real time (before, the one-second timeout did), and the read-write pin limit (15
/// minutes) is 4.5 s away, far beyond a run's last operations after its halt.
const HALT_SPEEDUP: u64 = 200;

/// The crash driver's clock (review of items B1–B2): the system clock until the engine's
/// device halts, then [`HALT_SPEEDUP`] times as fast from the moment it first saw the halt
/// (so it never goes back). After the halt every help step of a stalled commit fails for
/// good, and the commit would wait out the whole timeout (an engine is poisoned only once it
/// writes the WAL); nothing after the halt is durable.
struct HaltClock {
    system: nexdb_txn::SystemClock,
    vfs: SimVfs,
    halted_at: std::sync::OnceLock<nexdb_txn::MonoTime>,
}

impl std::fmt::Debug for HaltClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HaltClock")
            .field("halted_at", &self.halted_at)
            .finish_non_exhaustive()
    }
}

impl nexdb_txn::Clock for HaltClock {
    fn now(&self) -> nexdb_txn::MonoTime {
        let now = self.system.now();
        let at = match self.halted_at.get() {
            Some(at) => *at,
            None if self.vfs.halted() => *self.halted_at.get_or_init(|| now),
            None => return now,
        };
        let since = now.0.saturating_sub(at.0);
        nexdb_txn::MonoTime(at.0.saturating_add(since.saturating_mul(HALT_SPEEDUP)))
    }
}

/// The crash loop's engine over `vfs`: small WAL segments, so rollovers (and segment deletions
/// by checkpoint cleanup) happen often, and checkpoints read in chunks of 64 rows, so commits
/// interleave with them (Phase 10 spec, checkpoint/WAL interleaving); the [`HaltClock`] of
/// `vfs`.
fn crash_config(storage: RowStorage, preallocate: bool, vfs: &SimVfs) -> EngineConfig {
    let mut config = engine_config(None);
    config.clock = Arc::new(HaltClock {
        system: nexdb_txn::SystemClock::new(),
        vfs: vfs.clone(),
        halted_at: std::sync::OnceLock::new(),
    });
    // Phase 20 exit 6: preallocated (zero-filled) WAL segments.
    config.wal_preallocation = if preallocate {
        nexdb_txn::WalPreallocation::On
    } else {
        nexdb_txn::WalPreallocation::Off
    };
    config.durable.segment_size = 16 << 10;
    config.test.work_batch = 64;
    config.row_storage = storage;
    config.lsm = LsmConfig {
        run_target_bytes: 16 << 10,
        l0_trigger: 2,
        memtable_bytes: Some(4 << 10),
        // After the halt every help step fails (`Io`) and is waited out until the timeout,
        // which the `HaltClock` then runs through fast (a `WriteStalled` ends the run like a
        // failed commit).
        stall_timeout: DRIVER_STALL_TIMEOUT,
        // Phase 23: a small sort buffer, so builds over `items` spill chunks.
        backfill_buffer_bytes: 4 << 10,
        // Not `default()`: the tuned seeds stay valid under `NEXDB_LSM_TINY=1`.
        ..LsmConfig::standard()
    };
    config
}

/// The side and cold tables (Phase 21): two `Int64` columns, primary key `k`.
fn small_table(name: &str) -> nexdb_core::TableDefInput {
    let col = |name: &str| nexdb_core::ColumnDef {
        name: name.to_owned(),
        data_type: nexdb_core::DataType::Int64,
        nullable: false,
    };
    nexdb_core::TableDefInput {
        name: name.to_owned(),
        columns: vec![col("k"), col("v")],
        primary_key: vec![nexdb_core::ColumnId::ZERO],
    }
}

/// Phase 25b (review of items B1–B2): the second persisted representation of `items`, in
/// place of the projection `items_p`: a bitmap index on `id` banded at [`items_id_bounds`], so
/// a checkpoint decides two representations of one table again.
const ITEMS_ID_INDEX: &str = "items_id";

/// The bounds of `items_id`'s bands for a loop over `rows` loaded rows (four bands: the first
/// and second quarter, the rest of the load, the driver's inserts above it).
fn items_id_bounds(rows: i64) -> [i64; 3] {
    let r = rows.max(4);
    [r / 4, r / 2, r]
}

/// Creates `items_id` and waits until it is built.
fn setup_items_id_index(engine: &Engine, rows: i64) -> nexdb_core::IndexId {
    let bands = nexdb_core::Bands::new(
        nexdb_core::DataType::Int64,
        items_id_bounds(rows)
            .iter()
            .map(|b| Value::Int64(*b))
            .collect(),
    )
    .expect("items_id bands");
    let (index, _) = engine
        .create_bitmap_index(
            ITEMS_ID_INDEX,
            ITEMS,
            &[nexdb_core::BitmapColumn {
                column: nexdb_core::ColumnId::ZERO,
                bands: Some(bands),
            }],
        )
        .expect("items_id index");
    assert!(
        engine.wait_for_index(index, engine.visible_ts(), Duration::from_secs(600)),
        "items_id built"
    );
    index
}

/// `items_id` after a recovery (with no commit since): it equals a fresh build
/// (`Engine::check_bitmap_index_fresh`), and its band counts equal `expected`'s keys counted
/// by band.
fn check_items_id_index(
    engine: &Engine,
    index: nexdb_core::IndexId,
    rows: i64,
    expected: &Contents,
) {
    let ts = engine.visible_ts();
    assert!(
        engine.wait_for_index(index, ts, Duration::from_secs(60)),
        "items_id rebuilt"
    );
    if let Err(e) = engine.check_bitmap_index_fresh(index) {
        panic!("items_id after the recovery at {ts}: {e}");
    }
    let bounds = items_id_bounds(rows);
    let mut want: BTreeMap<i64, usize> = BTreeMap::new();
    for key in expected.keys() {
        let band = bounds.iter().filter(|b| **b <= *key).count();
        *want
            .entry(i64::try_from(band).expect("band fits i64"))
            .or_insert(0) += 1;
    }
    let got = engine
        .begin_read_only()
        .facet_counts_filtered(&nexdb_txn::FacetRequest {
            table: ITEMS,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![nexdb_txn::IndexColumn::new(index, 0)],
        })
        .expect("items_id band counts after recovery");
    let want: Vec<(Value, usize)> = want
        .into_iter()
        .map(|(b, n)| (Value::Int64(b), n))
        .collect();
    assert_eq!(
        (got.matched, got.columns),
        (expected.len(), vec![want]),
        "items_id band counts at {ts}"
    );
}

/// The side and cold tables and the side table's index (Phase 21).
#[derive(Clone, Copy)]
struct SideTables {
    side: nexdb_core::TableId,
    cold: nexdb_core::TableId,
    side_index: nexdb_core::IndexId,
}

/// Values of the side table's indexed column `v`: the key modulo this.
const SIDE_VALUES: i64 = 7;
/// Phase 24b item 6: values of the side table's `w`, the key modulo this, banded at
/// [`SIDE_W_BOUNDS`] in `side_v`'s second position.
const SIDE_W_VALUES: i64 = 13;
/// The bounds of `w`'s bands in `side_v` (bands 0, 1, 2).
const SIDE_W_BOUNDS: [i64; 2] = [3, 10];

/// The side table's row of `key` (written by the commit at timestamp `key`): `(k, v, w)`.
fn side_row(key: i64) -> nexdb_core::Row {
    nexdb_core::Row::new(vec![
        Value::Int64(key),
        Value::Int64(key % SIDE_VALUES),
        Value::Int64(key % SIDE_W_VALUES),
    ])
}

/// A commit timestamp as the side table's key.
fn ts_key(ts: nexdb_core::Timestamp) -> i64 {
    i64::try_from(ts.get()).expect("timestamp fits i64")
}

/// Phase 24b (review of items 5–6): one commit's side write, by commit timestamp: an insert of
/// [`side_row`] of the timestamp, an update of an earlier key (`v`, `w` or both; `None`: kept),
/// or its delete.
#[derive(Clone, Copy, Debug)]
enum SideWrite {
    Insert,
    Update(i64, Option<i64>, Option<i64>),
    Delete(i64),
}

/// The side table's live rows `key → (v, w)` after `writes` (by commit timestamp).
fn side_state(writes: &BTreeMap<i64, SideWrite>) -> BTreeMap<i64, (i64, i64)> {
    let mut rows = BTreeMap::new();
    for (ts, w) in writes {
        match *w {
            SideWrite::Insert => {
                rows.insert(*ts, (ts % SIDE_VALUES, ts % SIDE_W_VALUES));
            }
            SideWrite::Update(k, v, w) => {
                let row = rows.get_mut(&k).expect("an update of a live side row");
                row.0 = v.unwrap_or(row.0);
                row.1 = w.unwrap_or(row.1);
            }
            SideWrite::Delete(k) => {
                rows.remove(&k);
            }
        }
    }
    rows
}

/// Phase 24b item 6: the side table, `(k, v, w)`.
fn side_table() -> nexdb_core::TableDefInput {
    let mut def = small_table("side");
    def.columns.push(nexdb_core::ColumnDef {
        name: "w".to_owned(),
        data_type: nexdb_core::DataType::Int64,
        nullable: false,
    });
    def
}

/// Creates the side and cold tables and the side index, and writes the cold table's only row
/// (Phase 21).
fn setup_side_tables(engine: &Engine) -> SideTables {
    let (side, _) = engine.create_table(side_table()).expect("side table");
    let (cold, _) = engine
        .create_table(small_table("cold"))
        .expect("cold table");
    // Phase 24b item 6: two positions, `v` and `w` banded.
    let bands = nexdb_core::Bands::new(
        nexdb_core::DataType::Int64,
        SIDE_W_BOUNDS.iter().map(|b| Value::Int64(*b)).collect(),
    )
    .expect("side bands");
    let (side_index, _) = engine
        .create_bitmap_index(
            "side_v",
            side,
            &[
                nexdb_core::BitmapColumn::plain(nexdb_core::ColumnId::new(1)),
                nexdb_core::BitmapColumn {
                    column: nexdb_core::ColumnId::new(2),
                    bands: Some(bands),
                },
            ],
        )
        .expect("side index");
    let mut tx = engine.begin();
    tx.insert(cold, cold_row()).expect("cold row");
    tx.commit().expect("cold commit");
    assert!(
        engine.wait_for_index(side_index, engine.visible_ts(), Duration::from_secs(600)),
        "side index built"
    );
    SideTables {
        side,
        cold,
        side_index,
    }
}

fn cold_row() -> nexdb_core::Row {
    nexdb_core::Row::new(vec![Value::Int64(0), Value::Int64(7)])
}

/// The side table's rows and index, and the cold table's rows, after a recovery. Phase 24b
/// item 6: the recovered `side_v` equals a fresh build at both positions (its whole image
/// but `lower`, and its bit counters; `Engine::check_bitmap_index_fresh`). `side` is the
/// expected live rows `k → (v, w)` ([`side_state`]).
fn check_side_tables(engine: &Engine, t: SideTables, side: &BTreeMap<i64, (i64, i64)>) {
    let ts = engine.visible_ts();
    assert!(
        engine.wait_for_index(t.side_index, ts, Duration::from_secs(60)),
        "side index rebuilt"
    );
    if let Err(e) = engine.check_bitmap_index_fresh(t.side_index) {
        panic!("side_v after the recovery at {ts}: {e}");
    }
    let tx = engine.begin();
    let mut rows: Vec<nexdb_core::Row> = tx
        .scan(t.side)
        .expect("side scan")
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    rows.sort_by(|a, b| a.values()[0].cmp(&b.values()[0]));
    let expected: Vec<nexdb_core::Row> = side
        .iter()
        .map(|(k, (v, w))| {
            nexdb_core::Row::new(vec![Value::Int64(*k), Value::Int64(*v), Value::Int64(*w)])
        })
        .collect();
    assert_eq!(rows, expected, "side table at {ts}");
    for v in 0..SIDE_VALUES {
        let found: BTreeSet<i64> = tx
            .index_lookup(t.side_index, &Value::Int64(v))
            .expect("side index lookup")
            .iter()
            .map(|(_, row)| match row.values().first() {
                Some(Value::Int64(k)) => *k,
                other => panic!("side key {other:?}"),
            })
            .collect();
        let want: BTreeSet<i64> = side
            .iter()
            .filter(|(_, (sv, _))| *sv == v)
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(found, want, "side index lookup of {v} at {ts}");
    }
    // Phase 24 item 7 (exit 6): filtered counts over `side_v` (one value no row holds).
    let values: Vec<Value> = (0..=SIDE_VALUES).map(Value::Int64).collect();
    check_filtered_counts(&tx, t.side, t.side_index, 1, &values, ts.get() ^ 0x5eed);
    check_side_band_counts(&tx, t, ts.get() ^ 0xba4d);
    let rows: Vec<nexdb_core::Row> = tx
        .scan(t.cold)
        .expect("cold scan")
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    assert_eq!(rows, vec![cold_row()], "cold table at {ts}");
}

/// Phase 24b item 9 (exit 7): after a recovery, `facet_counts_filtered` over both positions
/// of `side_v`, with a random filter on `v` (position 0; 1–3 values, one may hold no row) and a
/// random band selection on `w` (position 1; 1–2 of bands 0..=2), counting both positions,
/// equals counting the row store's rows at the same snapshot, with bands from the check's own
/// bound search; `FacetCounts::bands` gives `w`'s bounds.
fn check_side_band_counts(tx: &nexdb_txn::Txn<'_>, t: SideTables, seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let filter: Vec<i64> = (0..rng.random_range(1..=3))
        .map(|_| rng.random_range(0..=SIDE_VALUES))
        .collect();
    let bands: Vec<i64> = (0..rng.random_range(1..=2))
        .map(|_| rng.random_range(0..=2))
        .collect();
    let ints = |vs: &[i64]| vs.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>();
    let i = t.side_index;
    let got = tx
        .facet_counts_filtered(&nexdb_txn::FacetRequest {
            table: t.side,
            filters: vec![nexdb_txn::FacetSelect::new(i, 0, ints(&filter))],
            selections: vec![nexdb_txn::FacetSelect::new(i, 1, ints(&bands))],
            counts: vec![
                nexdb_txn::IndexColumn::new(i, 0),
                nexdb_txn::IndexColumn::new(i, 1),
            ],
        })
        .expect("band counts after recovery");
    let band = |w: i64| {
        let mut n = 0;
        for b in SIDE_W_BOUNDS {
            if b <= w {
                n += 1;
            }
        }
        n
    };
    let (mut matched, mut by_v, mut by_band) = (0, BTreeMap::new(), BTreeMap::new());
    for (_, row) in tx.scan(t.side).expect("side scan") {
        let (Value::Int64(v), Value::Int64(w)) = (&row.values()[1], &row.values()[2]) else {
            panic!("side row {row:?}")
        };
        if !filter.contains(v) {
            continue;
        }
        let selected = bands.contains(&band(*w));
        // Each position's counts leave out its own selection (disjunctive).
        *by_band.entry(Value::Int64(band(*w))).or_insert(0_usize) += 1;
        if selected {
            matched += 1;
            *by_v.entry(Value::Int64(*v)).or_insert(0_usize) += 1;
        }
    }
    assert_eq!(
        (got.matched, got.columns),
        (
            matched,
            vec![by_v.into_iter().collect(), by_band.into_iter().collect()]
        ),
        "side_v band counts after recovery: filter v {filter:?}, bands of w {bands:?}"
    );
    assert_eq!(
        got.bands[1].as_ref().map(|b| b.bounds().to_vec()),
        Some(ints(&SIDE_W_BOUNDS)),
        "side_v's w bounds"
    );
}

/// Phase 22 item 8d: the order-lines table `lines(order Int64, line Int64, price Decimal(12,2),
/// day Date, at Timestamp NULL)` keyed `(order, line)` (a composite key of new types' table),
/// which about a fifth of the driver's commits write: two lines keyed by the commit's timestamp
/// and, from another fifth, a patch of an earlier line's price and timestamp.
fn lines_table() -> nexdb_core::TableDefInput {
    let col = |name: &str, data_type, nullable| nexdb_core::ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    nexdb_core::TableDefInput {
        name: "lines".to_owned(),
        columns: vec![
            col("order", nexdb_core::DataType::Int64, false),
            col("line", nexdb_core::DataType::Int64, false),
            col(
                "price",
                nexdb_core::DataType::decimal(12, 2).expect("decimal type"),
                false,
            ),
            col("day", nexdb_core::DataType::Date, false),
            col("at", nexdb_core::DataType::Timestamp, true),
        ],
        primary_key: vec![nexdb_core::ColumnId::ZERO, nexdb_core::ColumnId::new(1)],
    }
}

/// The line `(order, line)` as its insert writes it.
fn line_row(order: i64, line: i64) -> nexdb_core::Row {
    nexdb_core::Row::new(vec![
        Value::Int64(order),
        Value::Int64(line),
        Value::decimal(order * 100 + line, 2).expect("decimal"),
        Value::date_days(i32::try_from(order % 1_000).expect("day")).expect("date"),
        if line == 0 {
            Value::Null
        } else {
            Value::timestamp_micros(order * 1_000_000).expect("timestamp")
        },
    ])
}

/// The slots a line patch at commit `ts` writes: price and timestamp.
fn line_patch(ts: i64) -> [(nexdb_core::ColumnId, Value); 2] {
    [
        (
            nexdb_core::ColumnId::new(2),
            Value::decimal(-ts, 2).expect("decimal"),
        ),
        (
            nexdb_core::ColumnId::new(4),
            Value::timestamp_micros(ts).expect("timestamp"),
        ),
    ]
}

/// What a commit did to `lines`: inserted the lines of its own timestamp, or patched a line.
#[derive(Clone, Copy, Debug)]
enum LineWrite {
    Insert,
    Patch(i64, i64),
}

/// The expected `lines` rows after the commits of `writes` (by commit timestamp).
fn expected_lines(writes: &BTreeMap<i64, LineWrite>) -> BTreeMap<(i64, i64), nexdb_core::Row> {
    let mut rows = BTreeMap::new();
    for (ts, w) in writes {
        match w {
            LineWrite::Insert => {
                for line in 0..2 {
                    rows.insert((*ts, line), line_row(*ts, line));
                }
            }
            LineWrite::Patch(order, line) => {
                let row: &mut nexdb_core::Row =
                    rows.get_mut(&(*order, *line)).expect("patched line");
                let mut values = row.values().to_vec();
                for (c, v) in line_patch(*ts) {
                    values[c.index()] = v;
                }
                *row = nexdb_core::Row::new(values);
            }
        }
    }
    rows
}

/// The `lines` table after a recovery: its rows in key order (the composite key's order is the
/// tuple order), point reads by key, and a prefix range of one order.
fn check_lines(
    engine: &Engine,
    t: nexdb_core::TableId,
    writes: &BTreeMap<i64, LineWrite>,
) -> usize {
    let ts = engine.visible_ts();
    let want = expected_lines(writes);
    let tx = engine.begin();
    let all = tx
        .scan_range(t, &nexdb_core::KeyRange::all())
        .expect("lines range");
    let got: Vec<nexdb_core::Row> = all.into_iter().map(|(_, r)| r).collect();
    assert_eq!(
        got,
        want.values().cloned().collect::<Vec<_>>(),
        "lines at {ts}"
    );
    let def = tx.table_def(t).expect("lines def");
    for ((order, line), row) in &want {
        let key = [Value::Int64(*order), Value::Int64(*line)];
        let (_, found) = tx.get_by_pk(t, &key).expect("line read").expect("line");
        assert_eq!(&found, row, "line ({order}, {line}) at {ts}");
    }
    if let Some((order, _)) = want.keys().next_back() {
        let prefix = nexdb_core::KeyRange::prefix(&def, &[Value::Int64(*order)]).expect("prefix");
        let got: Vec<nexdb_core::Row> = tx
            .scan_range(t, &prefix)
            .expect("prefix range")
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let lines: Vec<nexdb_core::Row> =
            (0..2).map(|line| want[&(*order, line)].clone()).collect();
        assert_eq!(got, lines, "lines of order {order} at {ts}");
    }
    want.len()
}

/// Phase 23 (item 11): the name of the driver's run-time ordered index (created and dropped
/// during the run on one of [`DDL_TARGETS`]).
const DDL_NAME: &str = "run_time";

/// Phase 23: the run-time index's choices: the table (0 `items`, 1 `side`, 2 `lines`), its
/// columns and uniqueness. A unique `lines(order, price)` always holds (prices never
/// repeat); a unique `side(v)` fails its build once two side rows share `v` (the key modulo
/// 7): the failure path of a unique build in the loop.
const DDL_TARGETS: [(u8, &[u16], bool); 3] =
    [(0, &[2], false), (2, &[0, 2], true), (1, &[1], true)];

/// Phase 23: the ordered indexes of the setup: a non-unique `items(category, value)` (with
/// NULL values) and a unique `lines(price)` (prices of inserts and patches never repeat).
fn setup_ordered_indexes(engine: &Engine, lines: nexdb_core::TableId) -> Vec<nexdb_core::IndexId> {
    use nexdb_core::ColumnId;
    let wait = Duration::from_secs(600);
    let mut ids = Vec::new();
    for (name, table, columns, unique) in [
        (
            "items_cv",
            ITEMS,
            vec![ColumnId::new(1), ColumnId::new(2)],
            false,
        ),
        ("lines_price", lines, vec![ColumnId::new(2)], true),
    ] {
        let (i, _) = engine
            .create_ordered_index(name, table, columns, unique)
            .expect("ordered index");
        engine
            .wait_index_ready(i, wait)
            .expect("ordered index built");
        ids.push(i);
    }
    ids
}

/// Phase 23: the run-time index after a recovery (its create may have had an unknown
/// outcome, its unique build may have failed): the live index named [`DDL_NAME`], if any.
fn find_run_time_index(
    engine: &Engine,
    tables: &[nexdb_core::TableId],
) -> Option<nexdb_core::IndexId> {
    let tx = engine.begin_read_only();
    tables
        .iter()
        .flat_map(|t| tx.indexes_of(*t))
        .find(|d| d.name == DDL_NAME)
        .map(|d| d.id)
}

/// Phase 23 (spec "Crash loop"): every ordered index of `tables` ready at the current
/// snapshot equals a fresh build of its table: the multiset of `(tuple, RowId)` entries
/// (NULL components included), and no repeated non-NULL tuple in a unique index. Returns the
/// indexes and entries checked.
fn check_ordered_indexes(engine: &Engine, tables: &[nexdb_core::TableId]) -> (usize, usize) {
    let tx = engine.begin_read_only();
    let (mut indexes, mut entries) = (0, 0);
    for &t in tables {
        let rows = tx.scan(t).expect("scan");
        for def in tx.indexes_of(t) {
            let nexdb_core::IndexKind::Ordered { columns, unique } = &def.kind else {
                continue;
            };
            if !tx.index_readable(def.id) {
                continue;
            }
            let mut want: Vec<(Vec<Value>, nexdb_core::RowId)> = rows
                .iter()
                .map(|(id, row)| {
                    let tuple = columns
                        .iter()
                        .map(|c| row.values()[c.index()].clone())
                        .collect();
                    (tuple, *id)
                })
                .collect();
            want.sort();
            let mut got = tx
                .index_entries(def.id, &nexdb_core::KeyRange::all(), None)
                .unwrap_or_else(|e| panic!("entries of {}: {e:?}", def.name));
            got.sort();
            assert_eq!(got, want, "index {} equals a fresh build", def.name);
            if *unique {
                let tuples: Vec<_> = got
                    .iter()
                    .filter(|(t, _)| !t.iter().any(|v| matches!(v, Value::Null)))
                    .map(|(t, _)| t)
                    .collect();
                assert!(
                    tuples.windows(2).all(|w| w[0] != w[1]),
                    "unique index {} holds a repeated tuple",
                    def.name
                );
            }
            indexes += 1;
            entries += got.len();
        }
    }
    (indexes, entries)
}

/// Phase 23: the commits that are not the driver's (index DDL, a build's `IndexReady`, the
/// drop of a failed unique build) up to `visible_ts`, as commits that change no row, so the
/// prefix bookkeeping stays dense.
fn catch_up(
    engine: &Engine,
    acknowledged: &mut Timestamp,
    unsynced: &mut Unsynced,
    contents: &mut Contents,
) {
    let visible = engine.visible_ts();
    while *acknowledged < visible {
        *acknowledged = acknowledged.next();
        unsynced.0.push(Commit {
            ts: *acknowledged,
            changes: Vec::new(),
        });
    }
    unsynced.fold(contents, engine.durable_ts());
}

/// Phase 23: the steps of the builds in progress among `ids`
/// (`EngineInner::index_build_state`).
fn build_phases(engine: &Engine, ids: impl IntoIterator<Item = nexdb_core::IndexId>) -> Vec<u8> {
    ids.into_iter()
        .filter_map(|i| engine.index_build_state(i))
        .map(|s| s.phase)
        .collect()
}

/// What the checkpoint hook committed while a checkpoint read its chunks.
#[derive(Default)]
struct Interleaved {
    /// Acknowledged commits, in order.
    acknowledged: Vec<Commit>,
    /// A commit with an unknown outcome (the engine is poisoned afterwards).
    in_flight: Option<Commit>,
}

/// A checkpoint hook that, before some chunk reads, commits a single-row update of a random
/// existing key below `keys` (Phase 10 spec: commits between a checkpoint's chunks, and WAL
/// rollovers while its cleanup runs).
fn interleaving_hook(
    keys: i64,
    seed: u64,
    out: Arc<std::sync::Mutex<Interleaved>>,
    vfs: SimVfs,
) -> nexdb_txn::CheckpointHook {
    let rng = std::sync::Mutex::new(ChaCha8Rng::seed_from_u64(seed));
    Arc::new(move |engine: &EngineInner| {
        let mut rng = rng.lock().expect("rng");
        let mut out = out.lock().expect("interleaved");
        if out.in_flight.is_some() || engine.poisoned() || !rng.random_bool(0.2) {
            return;
        }
        let key = rng.random_range(0..keys);
        let mut tx = engine.begin();
        // An LSM table's run read after a halt fails with `Io`: no interleaved commit then.
        // Any other error, or an `Io` before the halt (a lost or deleted run file), is a bug.
        let (rid, old) = match tx.get_by_pk(ITEMS, &[Value::Int64(key)]) {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(Error::Io { .. }) if vfs.halted() => return,
            Err(e) => panic!("interleaved read: {e:?}"),
        };
        let mut values = old.values().to_vec();
        values[2] = Value::Int64(rng.random_range(0..1_000_000));
        let row = nexdb_core::Row::new(values);
        let changes = vec![change_of(&row)];
        match tx.update(ITEMS, rid, row) {
            Ok(()) => {}
            Err(Error::Io { .. }) if vfs.halted() => return,
            Err(e) => panic!("interleaved update: {e:?}"),
        }
        let ts = engine.visible_ts().next();
        match tx.commit() {
            Ok(Some(ts)) => out.acknowledged.push(Commit { ts, changes }),
            Ok(None) => unreachable!("a write was made"),
            Err(Error::CommitOutcomeUnknown) => out.in_flight = Some(Commit { ts, changes }),
            Err(Error::Poisoned | Error::Io { .. }) if vfs.halted() => {}
            // An LSM write stall whose help steps failed after the halt (waited out until the
            // stall timeout).
            Err(Error::WriteStalled { .. }) if vfs.halted() => {}
            Err(e) => panic!("interleaved commit: {e:?}"),
        }
        // Only the checkpoint's maintenance pin keeps the versions its chunks read: a GC pass
        // here prunes everything else up to the new commit (review of items 6b–10, finding 1).
        engine.gc();
    })
}

/// The install content check (Phase 13a's content equality, extended by Phase 13b): reads
/// what a crash now keeps (the newest durable manifest; its files and the manifest itself
/// durable), and compares every table's rows read from its component alone at the
/// component's replay point with the validator's state there; with `checkpoint_ts`, the
/// manifest must be that checkpoint and its catalog and counters the validator's state.
/// Returns the manifest number, how many tables and how many of them LSM components were
/// compared, or why it failed.
fn durable_holds(
    vfs: &SimVfs,
    validator: &ShadowValidator,
    checkpoint: Option<(Timestamp, &DurableState)>,
) -> Result<(u64, usize, usize), String> {
    // Reads what a crash now keeps (the manifest and its files were synced, directory
    // included, before the install returned), not the live file system: these reads must not
    // use up the halt budget (a halt inside the checkpoint's cleanup, whose errors are
    // ignored, lets the checkpoint succeed while later operations fail).
    let shared: Arc<dyn Vfs> = Arc::new(vfs.crash(0));
    let (m, state, tables) = manifest_contents(&shared).map_err(|e| format!("{e:?}"))?;
    // Phase 26: the manifest file may end in an unsynced edit frame (a halted append). A crash
    // may drop it (a torn tail) or keep it (ADR 0036 decision 5: both states are consistent),
    // so the file's durable bytes must decode on their own and be a prefix of what the crash
    // kept.
    let name = manifest_name(m.n);
    let kept = shared.open(&name).and_then(|f| f.read_all()).ok();
    let manifest_durable = vfs.durable_content(&name).is_some_and(|data| {
        kept.as_ref().is_some_and(|k| k.starts_with(&data))
            && nexdb_log::manifest::AnyManifest::decode(&name, &data).is_some()
    });
    let durable = manifest_durable
        && m.files()
            .map(|(kind, f)| file_name(f.id, kind))
            .all(|name| {
                let current = shared.open(&name).and_then(|f| f.read_all()).ok();
                current.is_some() && vfs.durable_content(&name) == current
            });
    if !durable {
        return Err(format!(
            "manifest {} or a file it names is not durable",
            m.n
        ));
    }
    if let Some((ts, v)) = checkpoint
        && (m.checkpoint_ts != ts
            || state.visible_ts != ts
            || state.catalog_version != v.catalog_version
            || state.next_txn_id != v.next_txn_id
            || state.indexes != v.indexes)
    {
        return Err(format!(
            "manifest {} at {} is not the checkpoint at {ts}",
            m.n, m.checkpoint_ts
        ));
    }

    let (mut compared, mut lsm) = (0, 0);
    for (t, (at, rows)) in &tables {
        let Some(expected) = validator.state_at(*at) else {
            continue; // below the validator's history (before the last recovery)
        };
        let want = expected.get(t).cloned().unwrap_or_default();
        if rows != &want {
            return Err(format!(
                "manifest {}: table {t} at its replay point {at}: {} rows, the validator {}",
                m.n,
                rows.len(),
                want.len()
            ));
        }
        compared += 1;
        if matches!(m.tables[t], nexdb_log::manifest::TableComponent::Lsm(_)) {
            lsm += 1;
        }
    }
    Ok((m.n, compared, lsm))
}

/// Checks the durable content if a manifest change was installed since `checked` (Phase 26:
/// counted by installs, since an appended edit keeps the manifest's number).
fn check_installs(
    engine: &Engine,
    vfs: &SimVfs,
    validator: &mut ShadowValidator,
    checked: &mut u64,
    stats: &mut CrashStats,
) {
    let n = engine.checkpoint_stats().installs;
    if n == *checked {
        return;
    }
    validator.drain();
    // Phase 26 (review of 26a/2–3): the current manifest file's durable bytes alone decode to
    // the engine's manifest. The engine holds the last acknowledged install's state (an undone
    // failed install leaves the one before it), and that install synced its frame; a failed
    // append's unsynced frame is not among the durable bytes. `durable_holds` alone accepts
    // any durable prefix that decodes; this fails without the append's `sync_data`.
    let memory = engine.current_manifest();
    let name = manifest_name(memory.n);
    let durable = vfs
        .durable_content(&name)
        .and_then(|data| nexdb_log::manifest::AnyManifest::decode(&name, &data));
    match durable {
        Some(nexdb_log::manifest::AnyManifest::V2(m)) if m == memory => {}
        Some(nexdb_log::manifest::AnyManifest::V2(m)) => panic!(
            "install content check: {name}'s durable bytes are not the engine's manifest \
             (durable checkpoint_ts {}, next_file_id {}; engine {}, {})",
            m.checkpoint_ts, m.next_file_id.0, memory.checkpoint_ts, memory.next_file_id.0
        ),
        None => panic!("install content check: {name}'s durable bytes do not decode"),
    }
    let (_, compared, lsm) = durable_holds(vfs, validator, None)
        .unwrap_or_else(|e| panic!("install content check: {e}"));
    *checked = n;
    if compared > 0 {
        stats.installs_checked += 1;
    } else {
        stats.installs_not_compared += 1;
    }
    stats.lsm_components_checked += lsm;
}

/// Runs `iterations` crash/recover cycles on a `rows`-row database.
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn crash_loop(rows: i64, iterations: usize, seed: u64) -> CrashStats {
    crash_loop_with(rows, iterations, seed, RowStorage::Reference)
}

/// [`crash_loop`] with the table stored as `storage` (`--storage lsm|reference`).
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn crash_loop_with(rows: i64, iterations: usize, seed: u64, storage: RowStorage) -> CrashStats {
    crash_loop_durability(rows, iterations, seed, storage, 0.0, false, false)
}

/// Acknowledged commits not yet known durable (Phase 20): folded into the contents once
/// `durable_ts` covers them; after a crash the recovered prefix decides how many apply.
#[derive(Default)]
struct Unsynced(Vec<Commit>);

impl Unsynced {
    /// Moves the commits at or below `durable` into `contents`.
    fn fold(&mut self, contents: &mut Contents, durable: Timestamp) {
        let n = self.0.iter().take_while(|c| c.ts <= durable).count();
        for c in self.0.drain(..n) {
            apply(contents, &c.changes);
        }
    }
}

/// [`crash_loop_with`] where each driver commit is `Durability::Async` with probability
/// `async_ratio` (Phase 20 exit criterion 3): a recovery lands on a prefix `k` of the commit
/// order between the last commit known durable (every acknowledged `Sync` commit included) and
/// the last acknowledged one (or the in-flight one), and the contents equal that prefix's.
/// Unsynced `Async` frames make torn groups (several unsynced frames in the last segment).
/// With `preallocate`, WAL segments are preallocated zero-filled (Phase 20 exit 6). With
/// `backups` (Phase 26 item 26b/5), the backup stream runs: backups into a second file system
/// at random points, halted on either side, each crashed destination refused or recovered to
/// the model at `T`.
///
/// # Panics
///
/// On any recovery or content divergence.
#[allow(clippy::too_many_lines)]
pub fn crash_loop_durability(
    rows: i64,
    iterations: usize,
    seed: u64,
    storage: RowStorage,
    async_ratio: f64,
    preallocate: bool,
    backups: bool,
) -> CrashStats {
    let lsm = storage.is_lsm();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let zipf = Zipf::default();
    let mut vfs = SimVfs::new(seed);
    let mut engine = Engine::create(
        Arc::new(vfs.clone()),
        crash_config(storage, preallocate, &vfs),
    )
    .expect("create");
    let mut validator = ShadowValidator::attach_with_history(&engine).expect("validator");
    let mut contents = Contents::new();
    for c in setup(&engine, rows, seed) {
        apply(&mut contents, &c.changes);
    }
    let items_id = setup_items_id_index(&engine, rows);
    let side_tables = setup_side_tables(&engine);
    let (lines, _) = engine.create_table(lines_table()).expect("lines table");
    // Phase 23 (item 11): two ordered indexes from the setup, and a run-time one created and
    // dropped by a separate stream (so the driver's other choices stay as they were).
    let ordered = setup_ordered_indexes(&engine, lines);
    let ddl_tables = [ITEMS, side_tables.side, lines];
    let mut ddl_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x23_1dc0_ffee);
    let mut run_time: Option<nexdb_core::IndexId> = None;
    // Phase 22: separate streams decide patches of `items` and the `lines` writes, so the
    // driver's other choices stay as they were.
    let mut patch_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x22_0bad_cafe);
    let mut line_writes: BTreeMap<i64, LineWrite> = BTreeMap::new();
    // Phase 21: which driver commits also write the side table; a separate stream, so the
    // driver's own choices stay as they were.
    let mut side_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x5151_dead_beef);
    // Phase 26 (item 26b/5): the backup stream's own random stream.
    let mut backup_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x26_bac0_0b5e);
    // The side table's writes by commit timestamp, acknowledged or in flight; after a
    // recovery, those at or below its `visible_ts` (review of items 5–6: inserts, updates of
    // `v` and `w`, deletes).
    let mut side_writes: BTreeMap<i64, SideWrite> = BTreeMap::new();
    let mut next_id = rows;
    let mut stats = CrashStats::default();
    let mut checked = 0;
    let mut file_states = FileStates::new();
    check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
    for _ in 0..iterations {
        // LSM storage does many more operations per commit (flushes, compactions): a
        // longer budget gives each iteration a comparable number of commits.
        let budget = if lsm { 20_000 } else { 2_000 };
        vfs.halt_after(rng.random_range(20..budget));
        let mut acknowledged = engine.visible_ts();
        let mut in_flight: Option<Commit> = None;
        let mut unsynced = Unsynced::default();
        'run: loop {
            if rng.random_bool(0.05) {
                // Phase 23: a halt inside this round hits the builds in their current steps.
                let phases = build_phases(&engine, ordered.iter().copied().chain(run_time));
                let halted = vfs.halted();
                engine.maintain();
                if !halted && vfs.halted() {
                    for p in phases {
                        stats.build_halts[usize::from(p)] += 1;
                    }
                }
                // A build's `IndexReady`, or the drop of a failed unique build, committed.
                catch_up(&engine, &mut acknowledged, &mut unsynced, &mut contents);
                if vfs.halted() {
                    // Such a commit may have been in flight: it changes no row.
                    in_flight = Some(Commit {
                        ts: acknowledged.next(),
                        changes: Vec::new(),
                    });
                    break 'run;
                }
            }
            if ddl_rng.random_bool(0.01) && !engine.poisoned() {
                // A unique build that failed dropped its index.
                let live = find_run_time_index(&engine, &ddl_tables);
                if run_time.is_some() && live.is_none() {
                    stats.unique_build_failures += 1;
                }
                run_time = live;
                let ddl = match run_time {
                    Some(i) => engine.drop_index(i).map(|_| {
                        run_time = None;
                        stats.index_drops += 1;
                    }),
                    None => {
                        let (table, columns, unique) =
                            DDL_TARGETS[ddl_rng.random_range(0..DDL_TARGETS.len())];
                        engine
                            .create_ordered_index(
                                DDL_NAME,
                                ddl_tables[usize::from(table)],
                                columns
                                    .iter()
                                    .map(|c| nexdb_core::ColumnId::new(*c))
                                    .collect(),
                                unique,
                            )
                            .map(|(i, _)| {
                                run_time = Some(i);
                                stats.index_creates += 1;
                            })
                    }
                };
                match ddl {
                    Ok(()) => catch_up(&engine, &mut acknowledged, &mut unsynced, &mut contents),
                    Err(Error::CommitOutcomeUnknown) => {
                        stats.unknown_outcomes += 1;
                        in_flight = Some(Commit {
                            ts: acknowledged.next(),
                            changes: Vec::new(),
                        });
                        break 'run;
                    }
                    Err(Error::Io { .. } | Error::Poisoned) if vfs.halted() => break 'run,
                    Err(e) => panic!("index DDL: {e:?}"),
                }
            }
            if lsm && rng.random_bool(0.02) {
                engine.maintain_storage();
            }
            if rng.random_bool(0.01) {
                engine.gc();
            }
            if lsm && !engine.poisoned() {
                check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
            }
            // Phase 14 (item 8, decided by agent judgment, delegated 2026-11-13): an LSM loop
            // checkpoints ten times as often, so most recoveries find persisted
            // representations (exit criterion 5: loaded after every such recovery) and halts
            // land in representation writes; the reference loop keeps the P0 rate.
            if rng.random_bool(if lsm { 0.03 } else { 0.003 }) {
                // The state the checkpoint must hold: the header is captured before the hook's
                // first commit, so at the current `visible_ts`.
                validator.drain();
                let ts = engine.visible_ts();
                // The catalog and counters at `ts` (rows come from the history).
                let v = validator.state();
                let meta = DurableState {
                    visible_ts: v.visible_ts,
                    catalog_version: v.catalog_version,
                    next_txn_id: v.next_txn_id,
                    indexes: v.indexes.clone(),
                    lifecycle: v.lifecycle.clone(),
                    ..DurableState::default()
                };
                let interleaved = Arc::new(std::sync::Mutex::new(Interleaved::default()));
                engine.set_checkpoint_hook(Some(interleaving_hook(
                    next_id,
                    rng.random(),
                    interleaved.clone(),
                    vfs.clone(),
                )));
                let result = engine.checkpoint();
                engine.set_checkpoint_hook(None);
                let interleaved = std::mem::take(&mut *interleaved.lock().expect("interleaved"));
                for commit in interleaved.acknowledged {
                    assert_eq!(commit.ts, acknowledged.next(), "dense commits");
                    acknowledged = commit.ts;
                    unsynced.0.push(commit);
                    stats.commits += 1;
                    stats.interleaved_commits += 1;
                }
                unsynced.fold(&mut contents, engine.durable_ts());
                if let Some(commit) = interleaved.in_flight {
                    stats.unknown_outcomes += 1;
                    in_flight = Some(commit);
                    break 'run;
                }
                match result {
                    Ok(()) => {}
                    // Only the halt fails a checkpoint here (Phase 20: also through its drain's
                    // own WAL sync, which poisons).
                    Err(Error::Io { .. } | Error::Poisoned) if vfs.halted() => break 'run,
                    Err(e) => panic!("checkpoint: {e:?}"),
                }
                // The interleaved commits are drained: the validator answers at `ts`.
                validator.drain();
                match durable_holds(&vfs, &validator, Some((ts, &meta))) {
                    Ok((_, _, lsm)) => stats.lsm_components_checked += lsm,
                    Err(e) => {
                        panic!("checkpoint at {ts} differs from the state at its visible_ts: {e}")
                    }
                }
                check_derived(&vfs, &validator, None, &mut file_states, &mut stats);
                checked = engine.checkpoint_stats().installs;
                stats.installs_checked += 1;
                stats.checkpoints += 1;
            }
            // Phase 26 (item 26b/5): the backup stream, on its own random stream. A backup into
            // a second file system, halted on either side: the driver's halt may land in it,
            // and half of the backups also halt their destination. The crashed destination is
            // refused or recovers to the model at `T` (`check_backup_restore`).
            if backups && backup_rng.random_bool(0.01) && !engine.poisoned() && !vfs.halted() {
                stats.backups += 1;
                let dest = SimVfs::new(backup_rng.random());
                if backup_rng.random_bool(0.5) {
                    dest.halt_after(backup_rng.random_range(0..200));
                }
                let result =
                    engine.backup(Arc::new(dest.clone()), nexdb_txn::BackupOptions::default());
                if vfs.halted() {
                    stats.backup_halts[0] += 1;
                }
                if dest.halted() {
                    stats.backup_halts[1] += 1;
                }
                match &result {
                    Ok(report) => assert_eq!(report.backup_ts, acknowledged, "T"),
                    Err(_) if vfs.halted() || dest.halted() => {}
                    Err(e) => panic!("backup: {e:?}"),
                }
                // The seal synced the WAL through `T`.
                unsynced.fold(&mut contents, engine.durable_ts());
                let mut at_t = contents.clone();
                for c in &unsynced.0 {
                    apply(&mut at_t, &c.changes);
                }
                let model = BackupModel {
                    ts: acknowledged,
                    contents: at_t,
                    side: side_state(&side_writes),
                    lines: &line_writes,
                };
                let tables = LoopTables {
                    rows,
                    items_id,
                    side: side_tables,
                    lines,
                    ddl: &ddl_tables,
                    ordered: &ordered,
                };
                check_backup_restore(
                    &dest,
                    backup_rng.random(),
                    |v| crash_config(storage, preallocate, v),
                    result.is_ok(),
                    &model,
                    tables,
                    &mut stats,
                );
                if vfs.halted() || engine.poisoned() {
                    break 'run;
                }
            }
            let mut tx = engine.begin();
            let mut changes = Vec::new();
            let mut item_patches = 0;
            for _ in 0..rng.random_range(1..=10) {
                let key = rng.random_range(0..next_id);
                let result = if rng.random_bool(0.2) {
                    let row = gen_row(&mut rng, &zipf, next_id);
                    next_id += 1;
                    changes.push(change_of(&row));
                    tx.insert(ITEMS, row).map(|_| ())
                } else {
                    match tx.get_by_pk(ITEMS, &[Value::Int64(key)]) {
                        // An LSM table's run read after the halt (the reference authority
                        // reads memory): the run ends like a failed commit.
                        // An `Io` before the halt (a lost run file) is a bug.
                        Err(Error::Io { .. }) if vfs.halted() => break 'run,
                        Err(e) => panic!("read: {e:?}"),
                        Ok(None) => Ok(()),
                        Ok(Some((rid, _))) if rng.random_bool(0.15) => {
                            changes.push((key, None));
                            tx.delete(ITEMS, rid)
                        }
                        Ok(Some((rid, old))) => {
                            let mut values = old.values().to_vec();
                            values[2] = Value::Int64(rng.random_range(0..1_000_000));
                            let named = rng.random_bool(0.3);
                            if named {
                                values[1] = Value::Text(zipf.name(zipf.sample(&mut rng)).clone());
                            }
                            let row = nexdb_core::Row::new(values);
                            changes.push(change_of(&row));
                            // Phase 22: half of the updates are patches of the changed slots.
                            if patch_rng.random_bool(0.5) {
                                let mut slots = Vec::new();
                                if named {
                                    slots.push((
                                        nexdb_core::ColumnId::new(1),
                                        row.values()[1].clone(),
                                    ));
                                }
                                slots.push((nexdb_core::ColumnId::new(2), row.values()[2].clone()));
                                item_patches += 1;
                                tx.update_columns(ITEMS, rid, &slots)
                            } else {
                                tx.update(ITEMS, rid, row)
                            }
                        }
                    }
                };
                match result {
                    Ok(()) => {}
                    // A write check's read (LSM), after the halt only.
                    Err(Error::Io { .. }) if vfs.halted() => break 'run,
                    Err(e) => panic!("single driver: no conflicts: {e:?}"),
                }
            }
            if changes.is_empty() {
                continue;
            }
            // Phase 21: a multi-table transaction (single driver: the commit's timestamp is
            // the next one).
            // Review of items 5–6: half of the side writes insert, the others update `w`
            // (crossing the bands at 3 and 10), `v`, both, or delete a live row.
            let mut side_write = side_rng.random_bool(0.3).then(|| {
                let live = side_state(&side_writes);
                let pick = |rng: &mut ChaCha8Rng| {
                    let n = rng.random_range(0..live.len());
                    *live.keys().nth(n).expect("a live key")
                };
                match side_rng.random_range(0..10) {
                    _ if live.is_empty() => SideWrite::Insert,
                    0..5 => SideWrite::Insert,
                    5 => SideWrite::Update(
                        pick(&mut side_rng),
                        None,
                        Some(side_rng.random_range(0..SIDE_W_VALUES)),
                    ),
                    6 => SideWrite::Update(
                        pick(&mut side_rng),
                        Some(side_rng.random_range(0..SIDE_VALUES)),
                        None,
                    ),
                    7 => SideWrite::Update(
                        pick(&mut side_rng),
                        Some(side_rng.random_range(0..SIDE_VALUES)),
                        Some(side_rng.random_range(0..SIDE_W_VALUES)),
                    ),
                    _ => SideWrite::Delete(pick(&mut side_rng)),
                }
            });
            if let Some(write) = side_write {
                let key = ts_key(acknowledged.next());
                let written = match write {
                    SideWrite::Insert => tx.insert(side_tables.side, side_row(key)).map(|_| ()),
                    SideWrite::Update(k, v, w) => {
                        match tx.get_by_pk(side_tables.side, &[Value::Int64(k)]) {
                            Ok(Some((rid, _))) => {
                                let mut slots = Vec::new();
                                if let Some(v) = v {
                                    slots.push((nexdb_core::ColumnId::new(1), Value::Int64(v)));
                                }
                                if let Some(w) = w {
                                    slots.push((nexdb_core::ColumnId::new(2), Value::Int64(w)));
                                }
                                tx.update_columns(side_tables.side, rid, &slots)
                            }
                            Ok(None) => panic!("side row {k} missing"),
                            Err(e) => Err(e),
                        }
                    }
                    SideWrite::Delete(k) => {
                        match tx.get_by_pk(side_tables.side, &[Value::Int64(k)]) {
                            Ok(Some((rid, _))) => tx.delete(side_tables.side, rid),
                            Ok(None) => panic!("side row {k} missing"),
                            Err(e) => Err(e),
                        }
                    }
                };
                match written {
                    Ok(()) => {}
                    // Phase 23: a run-time unique `side(v)` (building, before its validation
                    // fails it) refuses a repeated `v`; the transaction goes on without it.
                    Err(Error::UniqueViolation { .. }) => {
                        side_write = None;
                        stats.unique_refusals += 1;
                    }
                    Err(Error::Io { .. }) if vfs.halted() => break 'run,
                    Err(e) => panic!("side write: {e:?}"),
                }
            }
            // Phase 22: the lines of this commit, or a patch of an earlier line.
            let order = i64::try_from(acknowledged.next().get()).expect("timestamp fits i64");
            let line_write = match patch_rng.random_range(0..10) {
                0 | 1 => Some(LineWrite::Insert),
                // Any inserted order (code review of items 8c and 8d, L4: not only the first 8).
                2 | 3 => {
                    let inserted = line_writes
                        .values()
                        .filter(|w| matches!(w, LineWrite::Insert))
                        .count();
                    let pick = patch_rng.random_range(0..inserted.max(1));
                    line_writes
                        .iter()
                        .filter(|(_, w)| matches!(w, LineWrite::Insert))
                        .nth(pick)
                        .map(|(o, _)| LineWrite::Patch(*o, patch_rng.random_range(0..2)))
                }
                _ => None,
            };
            let written = match line_write {
                Some(LineWrite::Insert) => {
                    (0..2).try_for_each(|line| tx.insert(lines, line_row(order, line)).map(|_| ()))
                }
                Some(LineWrite::Patch(o, line)) => {
                    match tx.get_by_pk(lines, &[Value::Int64(o), Value::Int64(line)]) {
                        Ok(Some((rid, _))) => tx.update_columns(lines, rid, &line_patch(order)),
                        Ok(None) => panic!("line ({o}, {line}) missing"),
                        Err(e) => Err(e),
                    }
                }
                None => Ok(()),
            };
            match written {
                Ok(()) => {}
                Err(Error::Io { .. }) if vfs.halted() => break 'run,
                Err(e) => panic!("lines write: {e:?}"),
            }
            let durability = if async_ratio > 0.0 && rng.random_bool(async_ratio) {
                nexdb_txn::Durability::Async
            } else {
                nexdb_txn::Durability::Sync
            };
            tx.set_durability(durability);
            let committed = tx.commit();
            if lsm && !engine.poisoned() {
                check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
            }
            match committed {
                Ok(Some(ts)) => {
                    assert_eq!(ts, acknowledged.next(), "dense commits");
                    acknowledged = ts;
                    if let Some(w) = side_write {
                        side_writes.insert(ts_key(ts), w);
                        match w {
                            SideWrite::Update(..) => stats.side_updates += 1,
                            SideWrite::Delete(_) => stats.side_deletes += 1,
                            SideWrite::Insert => {}
                        }
                    }
                    line_writes.extend(line_write.map(|w| (order, w)));
                    stats.item_patches += item_patches;
                    match line_write {
                        Some(LineWrite::Insert) => stats.line_inserts += 1,
                        Some(LineWrite::Patch(..)) => stats.line_patches += 1,
                        None => {}
                    }
                    unsynced.0.push(Commit { ts, changes });
                    unsynced.fold(&mut contents, engine.durable_ts());
                    stats.commits += 1;
                    if durability == nexdb_txn::Durability::Async {
                        stats.async_commits += 1;
                    } else {
                        assert!(
                            engine.durable_ts() >= ts,
                            "an acknowledged Sync commit is durable"
                        );
                    }
                }
                // The write set's net effect was empty (an insert deleted again): nothing was
                // committed.
                Ok(None) => {}
                Err(Error::CommitOutcomeUnknown) => {
                    stats.unknown_outcomes += 1;
                    if let Some(w) = side_write {
                        side_writes.insert(ts_key(acknowledged.next()), w);
                    }
                    line_writes.extend(line_write.map(|w| (order, w)));
                    in_flight = Some(Commit {
                        ts: acknowledged.next(),
                        changes,
                    });
                    break 'run;
                }
                Err(Error::Poisoned | Error::Io { .. }) if vfs.halted() => break 'run,
                // A stalled commit's help (LSM) does I/O: after the halt it fails and is
                // waited out until the stall timeout.
                Err(Error::WriteStalled { .. }) if vfs.halted() => break 'run,
                Err(e) => panic!("commit: {e:?}"),
            }
        }
        validator.drain();
        // Everything at or below `durable_ts` survives the crash.
        let durable = engine.durable_ts();
        unsynced.fold(&mut contents, durable);
        // Kept until the recovery's re-persist is checked: a file the crashed manifest names
        // may have a `written_at` only this history covers.
        let previous = validator;
        if lsm {
            let s = engine.lsm_stats();
            stats.flushes += s.flushes;
            stats.compactions += s.compactions;
            stats.intra_l0_merges += s.compactions_by_kind[4];
        }
        // Phase 14 (code review of item 5b, L2): no checkpoint fell back for a derived
        // entry it could not build (an engine bug the release fallback would hide).
        assert_eq!(engine.checkpoint_stats().derived_mismatches, 0);
        if std::env::var("NEXDB_DEBUG_CRASH").is_ok() {
            let m = engine.current_manifest();
            eprintln!(
                "DEBUG before crash: assigned {} durable {} visible {} poisoned {} manifest {} tables {:?}",
                engine.assigned_ts(),
                engine.durable_ts(),
                engine.visible_ts(),
                engine.poisoned(),
                m.n,
                m.tables
                    .iter()
                    .map(|(t, c)| (*t, c.replay_from()))
                    .collect::<Vec<_>>()
            );
        }
        drop(engine);
        vfs = vfs.crash(rng.random());
        let (_, persisted) = recovered_entries(&vfs);
        engine = Engine::open(
            Arc::new(vfs.clone()),
            crash_config(storage, preallocate, &vfs),
        )
        .expect("recover");
        // Phase 14 exit criterion 5: the representations the chosen manifest persisted are
        // loaded and attached when `open` returns; no forbidden fallback.
        assert_no_content_fallback(&engine);
        let loaded: BTreeSet<_> = engine
            .recovery_report()
            .derived_loaded
            .iter()
            .copied()
            .collect();
        // Every persisted representation loads (Phase 25b: the projection rebuilt at a patch
        // in its derived-only replay, Phase 22 decision 10, is deleted).
        assert_eq!(
            loaded,
            persisted,
            "loaded representations: {:?}",
            engine.recovery_report().derived_rebuilt
        );
        if !persisted.is_empty() {
            stats.recoveries_loading += 1;
            stats.representations_loaded += loaded.len();
        }
        // Review of items 5–6: `side_v` (two positions, one banded) loaded from its file.
        if loaded.contains(&nexdb_log::manifest::RepKey::Index(side_tables.side_index)) {
            stats.side_v_loaded += 1;
        }
        // Phase 25b (review of items B1–B2): both representations of `items` from their files.
        if [INDEX, items_id]
            .iter()
            .all(|i| loaded.contains(&nexdb_log::manifest::RepKey::Index(*i)))
        {
            stats.items_both_loaded += 1;
        }
        assert_eq!(
            engine.checkpoint_stats().derived_mismatches,
            0,
            "re-persist"
        );
        validator = ShadowValidator::attach_with_history(&engine).expect("validator");
        let recovered = engine.visible_ts();
        if engine.recovery_report().checkpointed {
            // The re-persist is a checkpoint too: its durable files hold the recovered state.
            match durable_holds(&vfs, &validator, Some((recovered, validator.state()))) {
                Ok((_, _, lsm)) => stats.lsm_components_checked += lsm,
                Err(e) => panic!("re-persist at {recovered} differs from the recovered state: {e}"),
            }
            stats.repersists += 1;
        }
        // The files the recovered manifest names (loaded, or written by the re-persist) hold
        // the shadow state at their `written_at`.
        check_derived(
            &vfs,
            &validator,
            Some(&previous),
            &mut file_states,
            &mut stats,
        );
        drop(previous);
        checked = engine.checkpoint_stats().installs;
        if engine.recovery_report().lost_after_tear > 0 {
            stats.torn_groups += 1;
        }
        assert!(
            recovered >= durable,
            "recovered {recovered} below durable_ts {durable}"
        );
        if recovered < acknowledged {
            // Acknowledged `Async` commits after the prefix are lost (and the in-flight one).
            let kept = unsynced.0.iter().take_while(|c| c.ts <= recovered).count();
            assert_eq!(
                unsynced.0.get(kept).map(|c| c.ts),
                Some(recovered.next()),
                "recovered {recovered}: the unsynced commits are dense from durable_ts {durable}"
            );
            for c in &unsynced.0[..kept] {
                apply(&mut contents, &c.changes);
            }
            stats.async_lost += 1;
        } else if recovered == acknowledged {
            unsynced.fold(&mut contents, recovered);
            stats.at_acknowledged += 1;
        } else {
            unsynced.fold(&mut contents, acknowledged);
            let commit = in_flight
                .take()
                .unwrap_or_else(|| panic!("recovered {recovered}, acknowledged {acknowledged}"));
            assert_eq!(recovered, commit.ts, "recovery beyond the in-flight commit");
            apply(&mut contents, &commit.changes);
            stats.with_in_flight += 1;
        }
        assert_eq!(
            engine_contents(&engine),
            contents,
            "contents at {recovered}"
        );
        check_representations(&engine, &contents);
        check_items_id_index(&engine, items_id, rows, &contents);
        let recovered_key = i64::try_from(recovered.get()).expect("timestamp fits i64");
        side_writes.retain(|ts, _| *ts <= recovered_key);
        check_side_tables(&engine, side_tables, &side_state(&side_writes));
        line_writes.retain(|ts, _| *ts <= recovered_key);
        stats.lines_checked += check_lines(&engine, lines, &line_writes);
        // Phase 23: the run-time index as recovered (an unknown create outcome, a failed
        // unique build); every ready ordered index equals a fresh build of its table, and the
        // setup's two are ready.
        run_time = find_run_time_index(&engine, &ddl_tables);
        stats.builds_resumed +=
            build_phases(&engine, ordered.iter().copied().chain(run_time)).len();
        let (n, entries) = check_ordered_indexes(&engine, &ddl_tables);
        assert!(
            ordered
                .iter()
                .all(|i| engine.begin_read_only().index_readable(*i)),
            "the setup's ordered indexes are ready after recovery"
        );
        stats.ordered_checked += n;
        stats.ordered_entries_checked += entries;
        stats.iterations += 1;
    }
    stats
}

/// Timings of one crash and recovery at scale (`recovery-1m`).
#[derive(Debug)]
pub struct RecoveryTimes {
    /// Rows.
    pub rows: i64,
    /// Writing the checkpoint before the crash.
    pub checkpoint: Duration,
    /// Durable checkpoint, manifest and WAL bytes on the file system before the crash.
    pub bytes: usize,
    /// `Engine::open` (checkpoint load, WAL replay, re-persist).
    pub open: Duration,
    /// Rebuilding the index after recovery.
    pub rebuild: Duration,
}

/// Loads `rows`, checkpoints, commits `tail` more transactions, crashes, recovers and rebuilds.
///
/// # Panics
///
/// On engine errors.
pub fn recovery_times(rows: i64, tail: usize, seed: u64) -> RecoveryTimes {
    let vfs = SimVfs::new(seed);
    let engine = Engine::create(Arc::new(vfs.clone()), engine_config(None)).expect("create");
    setup(&engine, rows, seed);
    let t = Instant::now();
    engine.checkpoint().expect("checkpoint");
    let checkpoint = t.elapsed();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    for _ in 0..tail {
        let mut tx = engine.begin();
        let key = rng.random_range(0..rows);
        if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(rng.random_range(0..1_000_000));
            tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                .expect("update");
        }
        tx.commit().expect("commit");
    }
    drop(engine);
    let bytes = vfs.durable_bytes();
    let crashed = vfs.crash(seed);
    let t = Instant::now();
    let engine = Engine::open(Arc::new(crashed), engine_config(None)).expect("recover");
    let open = t.elapsed();
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(600);
    let t = Instant::now();
    assert!(engine.wait_for_index(INDEX, ts, wait));
    let rebuild = t.elapsed();
    RecoveryTimes {
        rows,
        checkpoint,
        bytes,
        open,
        rebuild,
    }
}

/// One open of [`recovery_loaded_vs_rebuilt`].
#[derive(Debug, Default)]
pub struct RecoveryOpen {
    /// `Engine::open`.
    pub open: Duration,
    /// From the start of `open` until the index covers `visible_ts` (the criterion's figure).
    pub covered: Duration,
    /// Representations loaded at open, and rebuilt (with the reason).
    pub loaded: usize,
    /// Representations rebuilt after open, with the reason.
    pub rebuilt: Vec<String>,
    /// `IndexStats::builds` after the index covered.
    pub builds: usize,
    /// Index file bytes the loads read, and the load time.
    pub bytes_read: u64,
    /// Loading the derived files.
    pub load: Duration,
    /// Loaded dirty-set rows settled at the end of replay, and the settle time.
    pub settle: (u64, Duration),
    /// Phase 26 (exit 11, decision log row 33(d)): open handles of run files once the index
    /// covered, and per million loaded rows.
    pub open_run_handles: (usize, f64),
}

/// [`recovery_loaded_vs_rebuilt`]'s figures (Phase 14 exit criterion 3).
#[derive(Debug, Default)]
pub struct LoadedRecovery {
    /// Rows loaded.
    pub rows: i64,
    /// Rows whose category the tail changed under a held read-only snapshot (0: no tail).
    pub dirty_updates: usize,
    /// Durable bytes on the file system at close.
    pub bytes: usize,
    /// The open that loads the representations.
    pub loaded: RecoveryOpen,
    /// The open of the same database with `load_representations = false` (forced rebuild).
    pub rebuilt: RecoveryOpen,
    /// `loaded.covered / rebuilt.covered` (target ≤ 0.5).
    pub ratio: f64,
}

fn open_and_cover(
    vfs: &SimVfs,
    seed: u64,
    load: bool,
    storage: RowStorage,
    rows: i64,
) -> RecoveryOpen {
    let config = EngineConfig {
        row_storage: storage,
        test: TestHooks {
            load_representations: load,
            ..engine_config(None).test
        },
        ..engine_config(None)
    };
    let crashed = vfs.crash(seed);
    let t = Instant::now();
    let engine = Engine::open(Arc::new(crashed.clone()), config).expect("recover");
    let open = t.elapsed();
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(600);
    assert!(engine.wait_for_index(INDEX, ts, wait));
    let covered = t.elapsed();
    let report = engine.recovery_report();
    let builds = engine
        .index_stats()
        .builds
        .load(std::sync::atomic::Ordering::Relaxed);
    let handles = crashed.open_handles_ending(".run");
    #[allow(clippy::cast_precision_loss)]
    let per_million = handles as f64 * 1e6 / rows.max(1) as f64;
    RecoveryOpen {
        open_run_handles: (handles, per_million),
        open,
        covered,
        loaded: report.derived_loaded.len(),
        rebuilt: report
            .derived_rebuilt
            .iter()
            .map(|(k, why)| format!("{k:?}: {why}"))
            .collect(),
        builds,
        bytes_read: report.derived_bytes_read,
        load: Duration::from_nanos(report.load_nanos),
        settle: (
            report.settle_rows,
            Duration::from_nanos(report.settle_nanos),
        ),
    }
}

/// Phase 14 exit criterion 3, measured: the L1 table (`rows` rows, LSM storage, `SimVfs`) with
/// its index (Phase 25b: no projection), closed after `checkpoint_flushing()` (nothing
/// replayed, no re-persist in the timed path), opened twice from the same durable state: once
/// loading the representations, once with `TestHooks::load_representations = false`. Each figure is
/// the time from `open` until the index covers `visible_ts`.
///
/// With `dirty_updates > 0` (the large-D run, no target): a read-only snapshot is held while
/// that many single-row category updates of random keys commit (100 per transaction) and while
/// `checkpoint_flushing()` writes the index, so its dirty set holds every changed row and the
/// loaded open settles them.
///
/// # Panics
///
/// On engine errors, if a loaded open rebuilt anything, or if a representation does not cover
/// within ten minutes.
pub fn recovery_loaded_vs_rebuilt(
    rows: i64,
    dirty_updates: usize,
    seed: u64,
    storage: RowStorage,
) -> LoadedRecovery {
    assert!(
        storage.is_lsm(),
        "the loaded-recovery pair needs LSM or column tables"
    );
    let vfs = SimVfs::new(seed);
    let config = EngineConfig {
        row_storage: storage,
        ..engine_config(None)
    };
    let engine = Engine::create(Arc::new(vfs.clone()), config).expect("create");
    setup(&engine, rows, seed);
    let snapshot = (dirty_updates > 0).then(|| engine.begin_read_only());
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let zipf = crate::data::Zipf::default();
    let mut done = 0;
    while done < dirty_updates {
        let mut tx = engine.begin();
        for _ in 0..100.min(dirty_updates - done) {
            let key = rng.random_range(0..rows);
            if let Some((rid, old)) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]).expect("read") {
                let mut values = old.values().to_vec();
                values[1] = Value::Text(zipf.name(zipf.sample(&mut rng)).clone());
                tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                    .expect("update");
            }
            done += 1;
        }
        tx.commit().expect("commit");
    }
    engine.checkpoint_flushing().expect("checkpoint");
    drop(snapshot);
    drop(engine);
    let loaded = open_and_cover(&vfs, seed, true, storage, rows);
    assert!(
        loaded.rebuilt.is_empty() && loaded.loaded == 1 && loaded.builds == 0,
        "the loaded open rebuilt: {loaded:?}"
    );
    let rebuilt = open_and_cover(&vfs, seed, false, storage, rows);
    let ratio = loaded.covered.as_secs_f64() / rebuilt.covered.as_secs_f64();
    LoadedRecovery {
        rows,
        dirty_updates,
        bytes: vfs.durable_bytes(),
        loaded,
        rebuilt,
        ratio,
    }
}

/// Outcomes of [`build_crash_points`].
#[derive(Debug, Default)]
pub struct BuildCrashStats {
    /// Crash points run (halts inside a build).
    pub crashes: usize,
    /// Halts per build step at the step that ran into them (0 start, 1 scan with its chunk
    /// spills, 2 install with the merge of the spills, 3 flag, 4 validation, 5 `IndexReady`).
    pub halts: [usize; 6],
    /// Recoveries that found the index still building (resumed by the recovery).
    pub resumed: usize,
    /// Recoveries after which the index was ready (and equal to a fresh build).
    pub ready: usize,
    /// Recoveries after which the unique build failed over the duplicates (and dropped).
    pub failed: usize,
    /// Commits interleaved with the build steps.
    pub commits: usize,
    /// Operations of one uninterrupted build (the sweep's range).
    pub build_ops: u64,
    /// Recoveries that re-persisted, after which no file outside the manifest was left (the
    /// orphan scan deleted the crashed build's spills).
    pub orphan_scans_checked: usize,
    /// Files those recoveries' orphan scans deleted (spills and uninstalled runs).
    pub orphans_deleted: usize,
}

/// Phase 23 (item 11, spec "Crash loop": crash points in every build step): from one
/// fixture (`rows` loaded `items`, checkpointed), each run creates an ordered index (a
/// non-unique `items(category, value)`, or with `unique` a unique `items(value)`, which fails
/// over the fixture's duplicates), halts the file system after `k` more operations while it
/// steps the build (with a commit changing an indexed row between steps), crashes, recovers
/// and waits for the build: the index must be ready and equal a fresh build of the recovered
/// table, or (unique) have failed with `UniqueViolation` and be dropped. `k` sweeps the
/// operations of one uninterrupted build in steps of `stride`.
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn build_crash_points(
    rows: i64,
    storage: RowStorage,
    unique: bool,
    stride: u64,
    seed: u64,
) -> BuildCrashStats {
    use nexdb_core::ColumnId;
    let config = |vfs: &SimVfs| {
        let mut c = crash_config(storage, false, vfs);
        // Several scan chunks and spills even for a small table.
        c.test.work_batch = 16;
        c.lsm.backfill_buffer_bytes = 1 << 10;
        c
    };
    let fixture = SimVfs::new(seed);
    {
        let engine = Engine::create(Arc::new(fixture.clone()), config(&fixture)).expect("create");
        engine
            .create_table(crate::data::items_table())
            .expect("table");
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let zipf = Zipf::default();
        crate::data::load(&engine, &mut rng, &zipf, rows, 100).expect("load");
        if unique {
            // Two rows sharing a value, so the unique build fails in its validation.
            let mut tx = engine.begin();
            let (rid, old) = tx
                .get_by_pk(ITEMS, &[Value::Int64(1)])
                .expect("read")
                .expect("row 1");
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(-1);
            tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                .expect("update");
            let (rid, old) = tx
                .get_by_pk(ITEMS, &[Value::Int64(2)])
                .expect("read")
                .expect("row 2");
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(-1);
            tx.update(ITEMS, rid, nexdb_core::Row::new(values))
                .expect("update");
            tx.commit().expect("commit");
        }
        engine.checkpoint_flushing().expect("checkpoint");
    }
    let fixture = fixture.crash(0);
    let columns = if unique {
        vec![ColumnId::new(2)]
    } else {
        vec![ColumnId::new(1), ColumnId::new(2)]
    };
    let wait = Duration::from_secs(120);
    let mut stats = BuildCrashStats::default();
    let mut k = 0;
    loop {
        k += stride;
        let vfs = fixture.crash(0);
        let engine = Engine::open(Arc::new(vfs.clone()), config(&vfs)).expect("open fixture");
        // The workload's interleaving (commits, maintenance) depends on `seed` alone, so every
        // run is the same up to its halt and the stride-1 sweep halts in every operation of
        // the build (review of A5, 9); `seed ^ k` only picks the crash's unsynced survivors.
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut crash_rng = ChaCha8Rng::seed_from_u64(seed ^ k);
        let start = vfs.ops();
        // `k = 0` would halt the create: the sweep starts in the build.
        let (i, _) = engine
            .create_ordered_index("crash_build", ITEMS, columns.clone(), unique)
            .expect("create");
        vfs.halt_after(k);
        let mut halted_in = None;
        let mut last = None;
        loop {
            let phase = engine.index_build_state(i).map(|s| s.phase);
            last = phase.or(last);
            let step = engine.build_step(i);
            if vfs.halted() {
                halted_in = phase;
                break;
            }
            if step == nexdb_txn::Step::Done || phase.is_none() {
                break;
            }
            if storage.is_lsm() && rng.random_bool(0.2) {
                engine.maintain_storage();
            }
            // A step that entered a new phase is always followed by a commit, so even a
            // phase whose own step does no I/O (the flag) holds operations a halt lands in.
            let entered = engine.index_build_state(i).map(|s| s.phase) != phase;
            if rng.random_bool(0.5) || entered {
                let key = rng.random_range(3..rows);
                let mut tx = engine.begin();
                let Ok(Some((rid, old))) = tx.get_by_pk(ITEMS, &[Value::Int64(key)]) else {
                    break;
                };
                let mut values = old.values().to_vec();
                values[1] = Value::text(&format!("c{}", rng.random_range(0..5)));
                values[2] = Value::Int64(1_000_000 + rng.random_range(0..1_000_000));
                // A rare repeated value under a unique index is refused: skip the commit.
                if tx.update(ITEMS, rid, nexdb_core::Row::new(values)).is_err() {
                    continue;
                }
                match tx.commit() {
                    Ok(_) => stats.commits += 1,
                    Err(_) if vfs.halted() => break,
                    Err(e) => panic!("commit: {e:?}"),
                }
            }
            if vfs.halted() {
                halted_in = engine.index_build_state(i).map(|s| s.phase);
                break;
            }
        }
        if vfs.halted() {
            // A commit's read or write ran into the halt between two steps.
            halted_in = halted_in.or(last);
        }
        let used = vfs.ops() - start;
        let Some(phase) = halted_in else {
            // The build ended within `k` operations: the sweep is complete.
            stats.build_ops = used;
            break;
        };
        stats.halts[usize::from(phase)] += 1;
        stats.crashes += 1;
        drop(engine);
        let recovered = vfs.crash(crash_rng.random());
        let engine =
            Engine::open(Arc::new(recovered.clone()), config(&recovered)).expect("recover");
        if engine.recovery_report().checkpointed {
            // The re-persist's orphan scan deleted the build's temporary (spill) and
            // uninstalled runs: every id-named file on disk is the manifest's, or one the
            // recovery reports it left (newer than the chosen manifest, or orphans kept
            // because a newer manifest exists) for a later recovery.
            let (m, _) = recovered_entries(&recovered);
            let referenced: BTreeSet<String> = m
                .manifest
                .files()
                .map(|(kind, f)| file_name(f.id, kind))
                .collect();
            let stray: Vec<String> = recovered
                .list()
                .expect("list")
                .into_iter()
                .filter(|n| {
                    let report = engine.recovery_report();
                    nexdb_log::files::parse_file_name(n).is_some()
                        && !referenced.contains(n)
                        && !report.newer_files.contains(n)
                        && !report.orphans_kept.contains(n)
                })
                .collect();
            assert!(
                stray.is_empty(),
                "files left after recovery at k = {k}: {stray:?}"
            );
            stats.orphan_scans_checked += 1;
            stats.orphans_deleted += engine.recovery_report().orphans_deleted.len();
        }
        let tx = engine.begin_read_only();
        let listed = tx.indexes_of(ITEMS).iter().any(|d| d.id == i);
        drop(tx);
        if !listed {
            // The create itself was not durable (its `CreateIndex` lost with the halt).
            continue;
        }
        if engine.index_build_state(i).is_some() {
            stats.resumed += 1;
        }
        match engine.wait_index_ready(i, wait) {
            Ok(_) => {
                stats.ready += 1;
                let (n, _) = check_ordered_indexes(&engine, &[ITEMS]);
                assert_eq!(n, 1, "the recovered index is checked");
            }
            Err(Error::UniqueViolation { .. }) if unique => {
                stats.failed += 1;
                assert!(
                    !engine
                        .begin_read_only()
                        .indexes_of(ITEMS)
                        .iter()
                        .any(|d| d.id == i),
                    "a failed unique build is dropped"
                );
            }
            Err(e) => panic!("build after recovery at k = {k}: {e:?}"),
        }
    }
    stats
}

/// Outcomes of [`backup_crash_points`].
#[derive(Debug, Default)]
pub struct BackupCrashStats {
    /// Crash points run, by the side halted: the source, the destination.
    pub crashes: [usize; 2],
    /// Crashed destinations that opened as complete backups at `T` (the halt came after the
    /// manifest's synced entry, or the sweep's last run).
    pub complete: usize,
    /// Crashed destinations `open` refused as interrupted backups.
    pub refused: usize,
    /// Operations of one uninterrupted backup on each side (the sweeps' ranges).
    pub backup_ops: [u64; 2],
    /// Source recoveries that kept the commit the hook had in flight at the halt.
    pub in_flight_kept: usize,
    /// Commits the hook made between exports, acknowledged.
    pub hook_commits: usize,
}

/// Phase 26 (item 26b/5, exit 8's crash safety; as [`build_crash_points`]): from one fixture
/// (`rows` loaded `items` and a small table `bk`, checkpointed with flushes, then four `bk`
/// commits after each open, so the backup has runs and a WAL tail), each run halts the
/// **source** after `k` operations of one backup (first sweep), or the **destination** (second
/// sweep), while a backup hook commits a `bk` row before every export (above `T`). Then:
/// - the crashed destination is refused at open (`ManifestMissing` or `NotADatabase`; only if
///   the backup failed) or recovers to exactly `T` with the rows of both tables at `T`;
/// - the crashed source recovers every acknowledged commit (all `Sync`), and at most the one
///   in flight, with `items` unchanged.
///
/// `k` sweeps each side's operations of one uninterrupted backup in steps of `stride`.
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn backup_crash_points(
    rows: i64,
    storage: RowStorage,
    stride: u64,
    seed: u64,
) -> BackupCrashStats {
    type HookState = Arc<std::sync::Mutex<(i64, bool)>>;
    const HOOK_KEYS: i64 = 100;
    let config = |vfs: &SimVfs| crash_config(storage, false, vfs);
    let fixture = SimVfs::new(seed);
    let bk = {
        let engine = Engine::create(Arc::new(fixture.clone()), config(&fixture)).expect("create");
        engine
            .create_table(crate::data::items_table())
            .expect("table");
        let (bk, _) = engine.create_table(small_table("bk")).expect("bk");
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        crate::data::load(&engine, &mut rng, &Zipf::default(), rows, 100).expect("load");
        engine.checkpoint_flushing().expect("checkpoint");
        bk
    };
    let fixture = fixture.crash(0);
    let bk_row = |k: i64| nexdb_core::Row::new(vec![Value::Int64(k), Value::Int64(k)]);
    let keys = |engine: &Engine| -> Vec<i64> {
        engine
            .begin_read_only()
            .scan(bk)
            .expect("scan bk")
            .into_iter()
            .map(|(_, r)| match r.values()[0] {
                Value::Int64(k) => k,
                ref v => panic!("bk key {v:?}"),
            })
            .collect()
    };
    let mut stats = BackupCrashStats::default();
    for side in 0..2 {
        let mut k = 0;
        loop {
            let vfs = fixture.crash(0);
            let engine = Engine::open(Arc::new(vfs.clone()), config(&vfs)).expect("open fixture");
            for key in 0..4 {
                let mut tx = engine.begin();
                tx.insert(bk, bk_row(key)).expect("insert");
                tx.commit().expect("commit");
            }
            let t = engine.visible_ts();
            let items = engine.begin_read_only().scan(ITEMS).expect("scan");
            let before = keys(&engine);
            let state: HookState = Arc::new(std::sync::Mutex::new((0, false)));
            let hook_state = state.clone();
            engine.set_backup_hook(Some(Arc::new(move |e, point| {
                if !matches!(point, nexdb_txn::BackupPoint::Export(_)) {
                    return;
                }
                let mut s = hook_state.lock().expect("hook state");
                if s.1 || e.poisoned() {
                    return;
                }
                let mut tx = e.begin();
                if tx.insert(bk, bk_row(HOOK_KEYS + s.0)).is_err() {
                    return;
                }
                match tx.commit() {
                    Ok(_) => s.0 += 1,
                    Err(Error::CommitOutcomeUnknown) => s.1 = true,
                    Err(_) => {}
                }
            })));
            let dest = SimVfs::new(seed ^ k);
            let start = [vfs.ops(), dest.ops()];
            if side == 0 {
                vfs.halt_after(k);
            } else {
                dest.halt_after(k);
            }
            let result = engine.backup(Arc::new(dest.clone()), nexdb_txn::BackupOptions::default());
            engine.set_backup_hook(None);
            let used = [vfs.ops() - start[0], dest.ops() - start[1]];
            let halted = if side == 0 {
                vfs.halted()
            } else {
                dest.halted()
            };
            if let Err(e) = &result {
                assert!(halted, "a backup fails only at the halt (k = {k}): {e:?}");
            }
            // The destination: refused, or complete at `T`.
            let crashed = dest.crash(seed ^ k);
            match Engine::open(Arc::new(crashed.clone()), config(&crashed)) {
                Ok(restored) => {
                    assert_eq!(restored.visible_ts(), t, "the restore recovers T (k = {k})");
                    assert_eq!(
                        restored.begin_read_only().scan(ITEMS).expect("scan"),
                        items,
                        "items at T (k = {k})"
                    );
                    assert_eq!(keys(&restored), before, "bk at T (k = {k})");
                    stats.complete += 1;
                }
                Err(Error::ManifestMissing | Error::NotADatabase) if result.is_err() => {
                    stats.refused += 1;
                }
                Err(e) => panic!("open of the backup (side {side}, k = {k}): {e:?}"),
            }
            // The source: every acknowledged commit, and at most the one in flight.
            let (acked, in_flight) = *state.lock().expect("hook state");
            stats.hook_commits += usize::try_from(acked).expect("count");
            drop(engine);
            let recovered = vfs.crash(seed ^ k ^ 1);
            let source = Engine::open(Arc::new(recovered.clone()), config(&recovered))
                .unwrap_or_else(|e| panic!("source recovery (side {side}, k = {k}): {e:?}"));
            let got = source.visible_ts().get() - t.get();
            let acked_u = u64::try_from(acked).expect("count");
            assert!(
                got == acked_u || (in_flight && got == acked_u + 1),
                "source recovered {got} hook commits, {acked} acknowledged (k = {k})"
            );
            if got > acked_u {
                stats.in_flight_kept += 1;
            }
            let mut want = before.clone();
            want.extend(HOOK_KEYS..HOOK_KEYS + i64::try_from(got).expect("count"));
            assert_eq!(keys(&source), want, "source bk (k = {k})");
            assert_eq!(
                source.begin_read_only().scan(ITEMS).expect("scan"),
                items,
                "source items (k = {k})"
            );
            if !halted {
                assert!(result.is_ok(), "an uninterrupted backup succeeds");
                stats.backup_ops[side] = used[side];
                break;
            }
            stats.crashes[side] += 1;
            k += stride;
        }
    }
    stats
}
