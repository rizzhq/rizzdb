//! The crash loop: a deterministic single driver runs transactions and maintenance until a halt,
//! the file system crashes, the engine recovers and continues. Each recovery must land on the
//! last acknowledged commit `A`, or on `A + 1` when the commit in flight had an unknown outcome;
//! contents are compared by key (RowIds of lost inserts may differ), and the rebuilt index must
//! answer like the row store (the forced table-columns aggregate is also checked, and a second
//! bitmap index, `items_id` banded on `id`, is the second persisted representation of `items`:
//! it equals a fresh build and its band counts equal the recovered keys').
//!
//! With `--storage lsm`, the table is an LSM table with tiny settings (memtable 4 KiB, run
//! target 16 KiB, L0 trigger 2), the driver also runs storage steps (`maintain`,
//! `maintain_storage`; commits and GC land between flush and compaction steps), and after
//! **every install** (each new durable manifest: flushes, compactions, lease extensions,
//! checkpoints, re-persists) the content check reads what a crash keeps: every table's rows from
//! its component alone (a full-state file, or an LSM entry's runs without memtable or WAL) at
//! its replay point must equal the shadow validator's state there (`ShadowValidator::state_at`).
//!
//! Per docs/internals/storage-and-wal.md (a commit applies only to the tables it touches), besides `items`, the database
//! has a hot side table that about a third of the driver's commits also write (a multi-table
//! transaction, one row keyed by the commit's timestamp), with an index of its own, and a cold
//! table written once at setup and never again. Every recovery checks both: the side table holds
//! exactly the side rows of the recovered prefix (keys and values), its index answers like them,
//! the cold table holds its one row; the install and checkpoint content checks compare every
//! table.
//!
//! Half of the driver's `items` updates are patches (`Txn::update_columns` of the changed
//! slots), and a fifth of its commits write the `lines` table, keyed `(order, line)` with
//! `Decimal`, `Date` and `Timestamp` columns: two lines keyed by the commit's timestamp, or a
//! patch of an earlier line. Every recovery checks `lines` by key order, point reads and a
//! prefix range against the recovered prefix of those writes (no representation is rebuilt at a
//! patch in its derived-only replay).
//!
//! The setup adds a non-unique ordered `items(category, value)` and a unique `lines(price)`, and
//! a separate stream creates and drops a run-time ordered index (one of three, a unique build
//! that fails among them) whose builds advance in `maintain()`. After every recovery each ready
//! ordered index equals a fresh build of its recovered table. [`build_crash_points`] halts at
//! every operation of one build (each build step), recovers and checks the resumed build and the
//! orphan scan.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{Error, Timestamp, Value};
use rizzdb_log::checkpoint::manifest_name;
use rizzdb_log::files::file_name;
use rizzdb_log::{DurableState, SimVfs, Vfs};
use rizzdb_txn::testing::{ShadowValidator, manifest_contents};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, VerifyOptions};

use crate::data::{ITEMS, Zipf, gen_row};
use crate::shadow::{Change, Commit, change_of};
use crate::workload::{INDEX, engine_config, setup};

/// Outcomes of a crash loop.
#[derive(Debug, Default)]
pub struct CrashStats {
    /// Installs whose durable content was checked: new manifests with at least one table
    /// compared (checks that compared nothing are counted in `installs_not_compared`).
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
    /// Of `compactions`, intra-L0 merges (docs/internals/storage-and-wal.md rules 2 and 3).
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
    /// Content equality: persisted index files decoded and checked against the shadow state at
    /// their `written_at`, after every checkpoint and every recovery (the files it loaded or its
    /// re-persist wrote).
    pub derived_files_checked: usize,
    /// Recoveries whose chosen manifest had persisted derived entries; each loaded exactly
    /// those representations and attached them at open (asserted).
    pub recoveries_loading: usize,
    /// Representations loaded at those recoveries.
    pub representations_loaded: usize,
    /// Commits acknowledged as `Durability::Async`.
    pub async_commits: usize,
    /// Recoveries below the last acknowledged commit (acknowledged `Async` commits lost, only
    /// together with every later one).
    pub async_lost: usize,
    /// Recoveries that found a torn group (valid frames after the tear).
    pub torn_groups: usize,
    /// `lines` rows checked after recoveries (composite keys, new types, patches).
    pub lines_checked: usize,
    /// Acknowledged `items` patches (`Txn::update_columns`).
    pub item_patches: usize,
    /// Acknowledged commits that inserted `lines` rows.
    pub line_inserts: usize,
    /// Acknowledged `lines` patches.
    pub line_patches: usize,
    /// Ordered-index creates the driver committed during the run (`DDL_NAME`).
    pub index_creates: usize,
    /// Drops of the driver's run-time index.
    pub index_drops: usize,
    /// Unique builds that ended in `UniqueViolation` (and dropped the index).
    pub unique_build_failures: usize,
    /// Halts that hit a maintenance round while a build was in each step (0 start, 1 scan with
    /// its chunk spills, 2 install with the merge, 3 flag, 4 validation, 5 `IndexReady`),
    /// counted once per building index.
    pub build_halts: [usize; 6],
    /// Builds a recovery found unfinished (resumed by `start_index_builds`).
    pub builds_resumed: usize,
    /// Side inserts refused by a building unique `side(v)` (`UniqueViolation`).
    pub unique_refusals: usize,
    /// Acknowledged side updates (of `v`, of `w`, or both), so codes change at both positions of
    /// `side_v` and `w` crosses bands.
    pub side_updates: usize,
    /// Side deletes acknowledged.
    pub side_deletes: usize,
    /// Recoveries that loaded `side_v` (two positions, one banded) from its index file.
    pub side_v_loaded: usize,
    /// Recoveries that loaded both representations of `items` (`items_category` and `items_id`)
    /// from their files.
    pub items_both_loaded: usize,
    /// Ready ordered indexes checked against a fresh build after recoveries.
    pub ordered_checked: usize,
    /// Entries of those indexes checked.
    pub ordered_entries_checked: usize,
    /// Backups the driver started (the backup stream).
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
    /// Attached bitmap indexes verified after ordinary commits via
    /// `EngineInner::check_bitmap_index_clean_rows` while `D` holds unpruned dirty rows.
    pub clean_row_index_checks: usize,
    /// Index-versus-scan oracle totals across all four index families after crash recoveries
    /// and backup restores.
    pub index_oracle: rizzdb_txn::testing::IndexOracleStats,
}

/// Shadow states at the `written_at` of persisted files the validator's history no longer
/// covers (a file kept or raised across a recovery predates the new validator).
type FileStates =
    BTreeMap<Timestamp, BTreeMap<rizzdb_core::TableId, rizzdb_txn::testing::TableRows>>;

/// Content equality after a checkpoint or a re-persist: every persisted derived file of the
/// durable manifest decodes to the shadow state at its `written_at`
/// ([`rizzdb_txn::testing::check_derived_files_with`]); the states of the files it holds are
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
    let checked = rizzdb_txn::testing::check_derived_files_with(&shared, &rows_at, &mutated_in)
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
    rizzdb_txn::testing::RecoveredManifest,
    BTreeSet<rizzdb_log::manifest::RepKey>,
) {
    let recovered =
        rizzdb_txn::testing::recovered_manifest(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>))
            .expect("durable manifest");
    let mut persisted: BTreeSet<rizzdb_log::manifest::RepKey> = recovered
        .manifest
        .derived
        .iter()
        .filter(|(_, d)| matches!(d, rizzdb_log::manifest::DerivedState::Persisted(_)))
        .map(|(k, _)| *k)
        .collect();
    persisted.extend(
        recovered
            .manifest
            .index_segments
            .keys()
            .copied()
            .map(rizzdb_log::manifest::RepKey::Index),
    );
    (recovered, persisted)
}

/// Asserts that no forbidden fallback occurred ([`rizzdb_txn::testing::CONTENT_FALLBACKS`]).
fn assert_no_content_fallback(engine: &Engine) {
    let fallbacks = rizzdb_txn::testing::content_fallbacks(engine.recovery_report());
    assert!(fallbacks.is_empty(), "rebuilt after a crash: {fallbacks:?}");
}

type Contents = HashMap<i64, (Arc<str>, Option<i64>)>;

/// What a backup's restore must hold: the model at `T`.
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
    items_id: rizzdb_core::IndexId,
    side: SideTables,
    lines: rizzdb_core::TableId,
    ddl: &'a [rizzdb_core::TableId],
    ordered: &'a [rizzdb_core::IndexId],
}

/// Backup crash safety: crashes `dest` and opens it. It is refused as an interrupted backup
/// (`ManifestMissing` or `NotADatabase`; only if the backup failed), or it is a complete backup:
/// recovered to exactly `T`, with the model's rows, representations, side and `lines` tables,
/// and ready ordered indexes equal to fresh builds.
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
    stats
        .index_oracle
        .add(&rizzdb_txn::testing::check_engine_indexes_vs_scan(
            &restored,
            crash_seed ^ 0x5ca1_02ac,
        ));
    let verify_report = restored
        .verify(VerifyOptions::default())
        .expect("backup restore verify");
    assert!(
        verify_report.is_ok(),
        "backup restore verify findings: {:?}",
        verify_report.findings
    );
    let scrub_report = restored.scrub_step().expect("backup restore scrub_step");
    assert!(
        scrub_report.is_ok(),
        "backup restore scrub_step findings: {:?}",
        scrub_report.findings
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
    let aggregates: BTreeMap<Arc<str>, (i64, Option<i64>)> = rizzdb_query::execute_sql_query(
        &tx,
        "SELECT category, COUNT(*), SUM(value) FROM items GROUP BY category",
    )
    .expect("aggregate")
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
    // Filtered counts over the category index.
    let mut values: Vec<Value> = per_category
        .keys()
        .map(|c| Value::Text(c.clone()))
        .collect();
    values.push(Value::text("absent"));
    check_filtered_counts(&tx, ITEMS, INDEX, 1, &values, ts.get());
}

/// After a recovery, `facet_counts_filtered` over `index` (on slot `column` of `table`) with a
/// random filter and a random selection on that index, each of 1–3 of `values` (seeded by
/// `seed`), equals counting the row store's rows at the same snapshot: `matched` under both, and
/// the index's counts under the filter alone (its own selection is excluded).
fn check_filtered_counts(
    tx: &rizzdb_txn::Txn<'_>,
    table: rizzdb_core::TableId,
    index: rizzdb_core::IndexId,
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
        .facet_counts_filtered(&rizzdb_txn::FacetRequest {
            rows: None,
            rows_not: None,
            table,
            filters: vec![rizzdb_txn::FacetSelect::new(index, 0, filter.clone())],
            selections: vec![rizzdb_txn::FacetSelect::new(index, 0, selection.clone())],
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

/// The crash driver's write-stall timeout: a stall before the halt is waited out this long on
/// the real clock, while after the halt [`rizzdb_txn::testing::SimHaltClock`] advances simulated
/// time directly in `Clock::before_wait` without real-time sleep.
const DRIVER_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The crash loop's engine over `vfs`: small WAL segments, so rollovers (and segment deletions
/// by checkpoint cleanup) happen often, and checkpoints read in chunks of 64 rows, so commits
/// interleave with them (checkpoint/WAL interleaving); uses [`rizzdb_txn::testing::SimHaltClock`].
fn crash_config(storage: RowStorage, preallocate: bool, vfs: &SimVfs) -> EngineConfig {
    let mut config = engine_config(None);
    config.clock = rizzdb_txn::testing::SimHaltClock::new(vfs.clone());
    // Preallocated (zero-filled) WAL segments.
    config.wal_preallocation = if preallocate {
        rizzdb_txn::WalPreallocation::On
    } else {
        rizzdb_txn::WalPreallocation::Off
    };
    config.durable.segment_size = 16 << 10;
    config.test.work_batch = 64;
    config.row_storage = storage;
    config.lsm = LsmConfig {
        run_target_bytes: 16 << 10,
        l0_trigger: 2,
        // After the halt every help step fails (`Io`) and is waited out until the timeout,
        // which the `HaltClock` then runs through fast (a `WriteStalled` ends the run like a
        // failed commit).
        stall_timeout: DRIVER_STALL_TIMEOUT,
        // Small sort buffer, so builds over `items` spill chunks.
        backfill_buffer_bytes: 4 << 10,
        // Not `default()`: the tuned seeds stay valid under `RIZZDB_LSM_TINY=1`.
        ..LsmConfig::standard()
    }
    .with_memtable_bytes(4 << 10);
    config
}

/// The side and cold tables: two `Int64` columns, primary key `k`.
fn small_table(name: &str) -> rizzdb_core::TableDefInput {
    let col = |name: &str| rizzdb_core::ColumnDef {
        name: name.to_owned(),
        data_type: rizzdb_core::DataType::Int64,
        nullable: false,
    };
    rizzdb_core::TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
        columns: vec![col("k"), col("v")],
        primary_key: vec![rizzdb_core::ColumnId::ZERO],
    }
}

/// The second persisted representation of `items`: a bitmap index on `id` banded at
/// [`items_id_bounds`], so a checkpoint decides two representations of one table.
const ITEMS_ID_INDEX: &str = "items_id";

/// The bounds of `items_id`'s bands for a loop over `rows` loaded rows (four bands: the first
/// and second quarter, the rest of the load, the driver's inserts above it).
fn items_id_bounds(rows: i64) -> [i64; 3] {
    let r = rows.max(4);
    [r / 4, r / 2, r]
}

/// Creates `items_id` and waits until it is built.
fn setup_items_id_index(engine: &Engine, rows: i64) -> rizzdb_core::IndexId {
    let bands = rizzdb_core::Bands::new(
        rizzdb_core::DataType::Int64,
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
            &[rizzdb_core::BitmapColumn {
                column: rizzdb_core::ColumnId::ZERO,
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
    index: rizzdb_core::IndexId,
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
        .facet_counts_filtered(&rizzdb_txn::FacetRequest {
            rows: None,
            rows_not: None,
            table: ITEMS,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![rizzdb_txn::IndexColumn::new(index, 0)],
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

/// The side and cold tables and the side table's index.
#[derive(Clone, Copy)]
struct SideTables {
    side: rizzdb_core::TableId,
    cold: rizzdb_core::TableId,
    side_index: rizzdb_core::IndexId,
}

/// Values of the side table's indexed column `v`: the key modulo this.
const SIDE_VALUES: i64 = 7;
/// Values of the side table's `w`, the key modulo this, banded at [`SIDE_W_BOUNDS`] in
/// `side_v`'s second position.
const SIDE_W_VALUES: i64 = 13;
/// The bounds of `w`'s bands in `side_v` (bands 0, 1, 2).
const SIDE_W_BOUNDS: [i64; 2] = [3, 10];

/// The side table's row of `key` (written by the commit at timestamp `key`): `(k, v, w)`.
fn side_row(key: i64) -> rizzdb_core::Row {
    rizzdb_core::Row::new(vec![
        Value::Int64(key),
        Value::Int64(key % SIDE_VALUES),
        Value::Int64(key % SIDE_W_VALUES),
    ])
}

/// A commit timestamp as the side table's key.
fn ts_key(ts: rizzdb_core::Timestamp) -> i64 {
    i64::try_from(ts.get()).expect("timestamp fits i64")
}

/// One commit's side write, by commit timestamp: an insert of [`side_row`] of the timestamp, an
/// update of an earlier key (`v`, `w` or both; `None`: kept), or its delete.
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

/// The side table, `(k, v, w)`.
fn side_table() -> rizzdb_core::TableDefInput {
    let mut def = small_table("side");
    def.columns.push(rizzdb_core::ColumnDef {
        name: "w".to_owned(),
        data_type: rizzdb_core::DataType::Int64,
        nullable: false,
    });
    def
}

/// Creates the side and cold tables and the side index, and writes the cold table's only row.
fn setup_side_tables(engine: &Engine) -> SideTables {
    let (side, _) = engine.create_table(side_table()).expect("side table");
    let (cold, _) = engine
        .create_table(small_table("cold"))
        .expect("cold table");
    // Two positions: `v` and `w` banded.
    let bands = rizzdb_core::Bands::new(
        rizzdb_core::DataType::Int64,
        SIDE_W_BOUNDS.iter().map(|b| Value::Int64(*b)).collect(),
    )
    .expect("side bands");
    let (side_index, _) = engine
        .create_bitmap_index(
            "side_v",
            side,
            &[
                rizzdb_core::BitmapColumn::plain(rizzdb_core::ColumnId::new(1)),
                rizzdb_core::BitmapColumn {
                    column: rizzdb_core::ColumnId::new(2),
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

fn cold_row() -> rizzdb_core::Row {
    rizzdb_core::Row::new(vec![Value::Int64(0), Value::Int64(7)])
}

/// The side table's rows and index, and the cold table's rows, after a recovery. The recovered
/// `side_v` equals a fresh build at both positions (its whole image except `lower`, and its bit
/// counters; `Engine::check_bitmap_index_fresh`). `side` is the expected live rows `k → (v, w)`
/// ([`side_state`]).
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
    let mut rows: Vec<rizzdb_core::Row> = tx
        .scan(t.side)
        .expect("side scan")
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    rows.sort_by(|a, b| a.values()[0].cmp(&b.values()[0]));
    let expected: Vec<rizzdb_core::Row> = side
        .iter()
        .map(|(k, (v, w))| {
            rizzdb_core::Row::new(vec![Value::Int64(*k), Value::Int64(*v), Value::Int64(*w)])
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
    // Filtered counts over `side_v` (one value no row holds).
    let values: Vec<Value> = (0..=SIDE_VALUES).map(Value::Int64).collect();
    check_filtered_counts(&tx, t.side, t.side_index, 1, &values, ts.get() ^ 0x5eed);
    check_side_band_counts(&tx, t, ts.get() ^ 0xba4d);
    let rows: Vec<rizzdb_core::Row> = tx
        .scan(t.cold)
        .expect("cold scan")
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    assert_eq!(rows, vec![cold_row()], "cold table at {ts}");
}

/// After a recovery, `facet_counts_filtered` over both positions of `side_v`, with a random
/// filter on `v` (position 0; 1–3 values, one may hold no row) and a random band selection on
/// `w` (position 1; 1–2 of bands 0..=2), counting both positions, equals counting the row
/// store's rows at the same snapshot, with bands from the check's own bound search;
/// `FacetCounts::bands` gives `w`'s bounds.
fn check_side_band_counts(tx: &rizzdb_txn::Txn<'_>, t: SideTables, seed: u64) {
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
        .facet_counts_filtered(&rizzdb_txn::FacetRequest {
            rows: None,
            rows_not: None,
            table: t.side,
            filters: vec![rizzdb_txn::FacetSelect::new(i, 0, ints(&filter))],
            selections: vec![rizzdb_txn::FacetSelect::new(i, 1, ints(&bands))],
            counts: vec![
                rizzdb_txn::IndexColumn::new(i, 0),
                rizzdb_txn::IndexColumn::new(i, 1),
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

/// The order-lines table `lines(order Int64, line Int64, price Decimal(12,2), day Date, at
/// Timestamp NULL)` keyed `(order, line)` (a composite key table with decimal/date/timestamp
/// columns), which about a fifth of the driver's commits write: two lines keyed by the commit's
/// timestamp and, from another fifth, a patch of an earlier line's price and timestamp.
fn lines_table() -> rizzdb_core::TableDefInput {
    let col = |name: &str, data_type, nullable| rizzdb_core::ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    rizzdb_core::TableDefInput {
        name: rizzdb_core::ObjectName::in_public("lines"),
        columns: vec![
            col("order", rizzdb_core::DataType::Int64, false),
            col("line", rizzdb_core::DataType::Int64, false),
            col(
                "price",
                rizzdb_core::DataType::decimal(12, 2).expect("decimal type"),
                false,
            ),
            col("day", rizzdb_core::DataType::Date, false),
            col("at", rizzdb_core::DataType::Timestamp, true),
        ],
        primary_key: vec![rizzdb_core::ColumnId::ZERO, rizzdb_core::ColumnId::new(1)],
    }
}

/// The line `(order, line)` as its insert writes it.
fn line_row(order: i64, line: i64) -> rizzdb_core::Row {
    rizzdb_core::Row::new(vec![
        Value::Int64(order),
        Value::Int64(line),
        Value::decimal(i128::from(order) * 100 + i128::from(line), 2).expect("decimal"),
        Value::date_days(i32::try_from(order % 1_000).expect("day")).expect("date"),
        if line == 0 {
            Value::Null
        } else {
            Value::timestamp_micros(order * 1_000_000).expect("timestamp")
        },
    ])
}

/// The slots a line patch at commit `ts` writes: price and timestamp.
fn line_patch(ts: i64) -> [(rizzdb_core::ColumnId, Value); 2] {
    [
        (
            rizzdb_core::ColumnId::new(2),
            Value::decimal(-i128::from(ts), 2).expect("decimal"),
        ),
        (
            rizzdb_core::ColumnId::new(4),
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
fn expected_lines(writes: &BTreeMap<i64, LineWrite>) -> BTreeMap<(i64, i64), rizzdb_core::Row> {
    let mut rows = BTreeMap::new();
    for (ts, w) in writes {
        match w {
            LineWrite::Insert => {
                for line in 0..2 {
                    rows.insert((*ts, line), line_row(*ts, line));
                }
            }
            LineWrite::Patch(order, line) => {
                let row: &mut rizzdb_core::Row =
                    rows.get_mut(&(*order, *line)).expect("patched line");
                let mut values = row.values().to_vec();
                for (c, v) in line_patch(*ts) {
                    values[c.index()] = v;
                }
                *row = rizzdb_core::Row::new(values);
            }
        }
    }
    rows
}

/// The `lines` table after a recovery: its rows in key order (the composite key's order is the
/// tuple order), point reads by key, and a prefix range of one order.
fn check_lines(
    engine: &Engine,
    t: rizzdb_core::TableId,
    writes: &BTreeMap<i64, LineWrite>,
) -> usize {
    let ts = engine.visible_ts();
    let want = expected_lines(writes);
    let tx = engine.begin();
    let all = tx
        .scan_range(t, &rizzdb_core::KeyRange::all())
        .expect("lines range");
    let got: Vec<rizzdb_core::Row> = all.into_iter().map(|(_, r)| r).collect();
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
        let prefix = rizzdb_core::KeyRange::prefix(&def, &[Value::Int64(*order)]).expect("prefix");
        let got: Vec<rizzdb_core::Row> = tx
            .scan_range(t, &prefix)
            .expect("prefix range")
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let lines: Vec<rizzdb_core::Row> =
            (0..2).map(|line| want[&(*order, line)].clone()).collect();
        assert_eq!(got, lines, "lines of order {order} at {ts}");
    }
    want.len()
}

/// The name of the driver's run-time ordered index (created and dropped during the run on one of
/// [`DDL_TARGETS`]).
const DDL_NAME: &str = "run_time";

/// The run-time index's choices: the table (0 `items`, 1 `side`, 2 `lines`), its columns and
/// uniqueness. A unique `lines(order, price)` always holds (prices never repeat); a unique
/// `side(v)` fails its build once two side rows share `v` (the key modulo 7): the failure path
/// of a unique build in the loop.
const DDL_TARGETS: [(u8, &[u16], bool); 3] =
    [(0, &[2], false), (2, &[0, 2], true), (1, &[1], true)];

/// The ordered indexes of the setup: a non-unique `items(category, value)` (with NULL values)
/// and a unique `lines(price)` (prices of inserts and patches never repeat).
fn setup_ordered_indexes(
    engine: &Engine,
    lines: rizzdb_core::TableId,
) -> Vec<rizzdb_core::IndexId> {
    use rizzdb_core::ColumnId;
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

/// The run-time index after a recovery (its create may have had an unknown outcome, its unique
/// build may have failed): the live index named [`DDL_NAME`], if any.
fn find_run_time_index(
    engine: &Engine,
    tables: &[rizzdb_core::TableId],
) -> Option<rizzdb_core::IndexId> {
    let tx = engine.begin_read_only();
    tables
        .iter()
        .flat_map(|t| tx.indexes_of(*t))
        .find(|d| d.name == DDL_NAME)
        .map(|d| d.id)
}

/// Every ordered index of `tables` ready at the current snapshot equals a fresh build of its
/// table: the multiset of `(tuple, RowId)` entries (NULL components included), and no repeated
/// non-NULL tuple in a unique index. Returns the indexes and entries checked.
fn check_ordered_indexes(engine: &Engine, tables: &[rizzdb_core::TableId]) -> (usize, usize) {
    let tx = engine.begin_read_only();
    let (mut indexes, mut entries) = (0, 0);
    for &t in tables {
        let rows = tx.scan(t).expect("scan");
        for def in tx.indexes_of(t) {
            let Some(columns) = def.plain_full_ordered_columns() else {
                continue;
            };
            let unique = def.is_unique();
            if !tx.index_readable(def.id) {
                continue;
            }
            let mut want: Vec<(Vec<Value>, rizzdb_core::RowId)> = rows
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
                .index_entries(def.id, &rizzdb_core::KeyRange::all(), None)
                .unwrap_or_else(|e| panic!("entries of {}: {e:?}", def.name));
            got.sort();
            assert_eq!(got, want, "index {} equals a fresh build", def.name);
            if unique {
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

/// Records commits that are not the driver's (index DDL, a build's `IndexReady`, the drop of a
/// failed unique build) up to `visible_ts` as commits that change no row, so the prefix
/// bookkeeping stays dense.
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

/// The steps of the builds in progress among `ids` (`EngineInner::index_build_state`).
fn build_phases(engine: &Engine, ids: impl IntoIterator<Item = rizzdb_core::IndexId>) -> Vec<u8> {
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
/// existing key below `keys` (commits between a checkpoint's chunks, and WAL rollovers while
/// its cleanup runs).
fn interleaving_hook(
    keys: i64,
    seed: u64,
    out: Arc<std::sync::Mutex<Interleaved>>,
    vfs: SimVfs,
) -> rizzdb_txn::CheckpointHook {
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
            Err(Error::Io(_)) if vfs.halted() => return,
            Err(e) => panic!("interleaved read: {e:?}"),
        };
        let mut values = old.values().to_vec();
        values[2] = Value::Int64(rng.random_range(0..1_000_000));
        let row = rizzdb_core::Row::new(values);
        let changes = vec![change_of(&row)];
        match tx.update(ITEMS, rid, row) {
            Ok(()) => {}
            Err(Error::Io(_)) if vfs.halted() => return,
            Err(e) => panic!("interleaved update: {e:?}"),
        }
        let ts = engine.visible_ts().next();
        match tx.commit() {
            Ok(Some(ts)) => out.acknowledged.push(Commit { ts, changes }),
            Ok(None) => unreachable!("a write was made"),
            Err(Error::CommitOutcomeUnknown) => out.in_flight = Some(Commit { ts, changes }),
            Err(Error::Poisoned | Error::Io(_)) if vfs.halted() => {}
            // An LSM write stall whose help steps failed after the halt (waited out until the
            // stall timeout).
            Err(Error::WriteStalled(_)) if vfs.halted() => {}
            Err(e) => panic!("interleaved commit: {e:?}"),
        }
        // Only the checkpoint's maintenance pin keeps the versions its chunks read: a GC pass
        // here prunes everything else up to the new commit.
        engine.gc();
    })
}

/// The install content check: reads what a crash now keeps (the newest durable manifest; its
/// files and the manifest itself durable), and compares every table's rows read from its
/// component alone at the component's replay point with the validator's state there; with
/// `checkpoint_ts`, the manifest must be that checkpoint and its catalog and counters the
/// validator's state. Returns the manifest number, how many tables and how many of them LSM
/// components were compared, or why it failed.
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
    // The manifest file may end in an unsynced edit frame (a halted append). A crash may drop
    // it (a torn tail) or keep it (ADR-0036 decision 5: both states are consistent), so the
    // file's durable bytes must decode on their own and be a prefix of what the crash kept.
    let name = manifest_name(m.n);
    let kept = shared.open(&name).and_then(|f| f.read_all()).ok();
    let manifest_durable = vfs.durable_content(&name).is_some_and(|data| {
        kept.as_ref().is_some_and(|k| k.starts_with(&data))
            && rizzdb_log::manifest::ManifestV2::decode(&name, &data).is_some()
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
        if matches!(m.tables[t], rizzdb_log::manifest::TableComponent::Lsm(_)) {
            lsm += 1;
        }
    }
    Ok((m.n, compared, lsm))
}

/// Checks the durable content if a manifest change was installed since `checked` (counted by
/// installs, since an appended edit keeps the manifest's number).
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
    // The current manifest file's durable bytes alone decode to the engine's manifest. The
    // engine holds the last acknowledged install's state (an undone failed install leaves the
    // one before it), and that install synced its frame; a failed append's unsynced frame is
    // not among the durable bytes. `durable_holds` alone accepts any durable prefix that
    // decodes; this fails without the append's `sync_data`.
    let memory = engine.current_manifest();
    let name = manifest_name(memory.n);
    let durable = vfs
        .durable_content(&name)
        .and_then(|data| rizzdb_log::manifest::ManifestV2::decode(&name, &data));
    match durable {
        Some(m) if m == memory => {}
        Some(m) => panic!(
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

/// Acknowledged commits not yet known durable: folded into the contents once `durable_ts` covers
/// them; after a crash the recovered prefix decides how many apply.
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

/// Picks a deterministic crash seed near `base_seed` that keeps the in-flight WAL frame above
/// `acknowledged` (`A + 1` recovery; `ADR-0011`).
fn find_in_flight_crash_seed(
    vfs: &SimVfs,
    durable: Timestamp,
    acknowledged: Timestamp,
    base_seed: u64,
) -> Option<u64> {
    (0..512u64).map(|k| base_seed.wrapping_add(k)).find(|&s| {
        let crashed = vfs.crash(s);
        rizzdb_log::wal::read_wal(&crashed, durable).is_ok_and(|scan| {
            scan.entries
                .last()
                .is_some_and(|e| e.record.commit_ts() > acknowledged)
        })
    })
}

/// Picks a deterministic crash seed near `base_seed` that produces a torn unsynced `Async` group
/// (`lost_after_tear > 0`) while dropping an acknowledged `Async` suffix (`ADR-0023`).
fn find_torn_group_crash_seed(
    vfs: &SimVfs,
    durable: Timestamp,
    acknowledged: Timestamp,
    base_seed: u64,
) -> Option<u64> {
    (0..512u64).map(|k| base_seed.wrapping_add(k)).find(|&s| {
        let crashed = vfs.crash(s);
        rizzdb_log::wal::read_wal(&crashed, durable).is_ok_and(|scan| {
            let last = scan
                .entries
                .last()
                .map_or(durable, |e| e.record.commit_ts());
            scan.lost_after_tear > 0 && last < acknowledged
        })
    })
}

/// Searches forward from `start_seed` for an untargeted [`crash_loop_durability`] seed that covers
/// the regime's full set of crash/recovery edges (`--find-pin` in `rizzdb-experiment crash`).
pub fn find_pin(
    rows: i64,
    iterations: usize,
    start_seed: u64,
    storage: RowStorage,
    async_ratio: f64,
    preallocate: bool,
    backups: bool,
) -> (u64, CrashStats) {
    for offset in 0..10_000u64 {
        let seed = start_seed.wrapping_add(offset);
        let stats = crash_loop_durability(
            rows,
            iterations,
            seed,
            storage,
            async_ratio,
            preallocate,
            backups,
        );
        let covered = if backups {
            stats.backups_restored > 0
                && stats.backups_refused > 0
                && stats.backup_halts[0] > 0
                && stats.backup_halts[1] > 0
        } else if async_ratio > 0.0 {
            stats.async_commits > 0
                && stats.async_lost > 0
                && stats.checkpoints > 0
                && stats.torn_groups > 0
                && stats.side_v_loaded > 0
        } else {
            let base = stats.with_in_flight >= 1
                && stats.at_acknowledged >= 1
                && stats.checkpoints >= 1
                && stats.repersists >= 1
                && stats.item_patches > 0
                && stats.line_inserts > 0
                && stats.line_patches > 0
                && stats.index_creates > 0
                && stats.index_drops > 0
                && stats.side_updates > 0
                && stats.side_deletes > 0
                && stats.side_v_loaded >= 1
                && stats.items_both_loaded >= 1;
            base && (!storage.is_lsm()
                || (stats.flushes > 0 && stats.compactions > 0 && stats.intra_l0_merges > 0))
        };
        if covered {
            return (seed, stats);
        }
    }
    panic!("no pin found within 10,000 seeds from {start_seed}");
}

/// [`crash_loop_with`] where each driver commit is `Durability::Async` with probability
/// `async_ratio`: a recovery lands on a prefix `k` of the commit order between the last commit
/// known durable (every acknowledged `Sync` commit included) and the last acknowledged one (or
/// the in-flight one), and the contents equal that prefix's. Unsynced `Async` frames make torn
/// groups (several unsynced frames in the last segment). With `preallocate`, WAL segments are
/// preallocated zero-filled. With `backups`, the backup stream runs: backups into a second file
/// system at random points, halted on either side, each crashed destination refused or recovered
/// to the model at `T`.
///
/// # Panics
///
/// On any recovery or content divergence.
pub fn crash_loop_durability(
    rows: i64,
    iterations: usize,
    seed: u64,
    storage: RowStorage,
    async_ratio: f64,
    preallocate: bool,
    backups: bool,
) -> CrashStats {
    crash_loop_inner(
        rows,
        iterations,
        seed,
        storage,
        async_ratio,
        preallocate,
        backups,
        false,
    )
}

/// Self-maintaining [`crash_loop_durability`] variant that uses phase-targeted `SimVfs` halts on
/// iteration 0 (and a deterministic final-iteration acknowledged boundary if needed) so every
/// recovery outcome (`A`, `A + 1`, torn `Async` group, backup source/destination halts), persisted
/// representation load, re-persist, clean-row bitmap check, and index DDL path is covered
/// deterministically on any `seed` without depending on internal VFS operation counts (`ADR-0011`).
pub fn crash_loop_targeted(
    rows: i64,
    iterations: usize,
    seed: u64,
    storage: RowStorage,
    async_ratio: f64,
    preallocate: bool,
    backups: bool,
) -> CrashStats {
    crash_loop_inner(
        rows,
        iterations,
        seed,
        storage,
        async_ratio,
        preallocate,
        backups,
        true,
    )
}

#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::cognitive_complexity
)]
fn crash_loop_inner(
    rows: i64,
    iterations: usize,
    seed: u64,
    storage: RowStorage,
    async_ratio: f64,
    preallocate: bool,
    backups: bool,
    target_coverage: bool,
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
    engine
        .create_fulltext_index(
            "items_fts",
            ITEMS,
            vec![rizzdb_core::ColumnId::new(1), rizzdb_core::ColumnId::new(3)],
        )
        .expect("items_fts index");
    engine
        .create_json_bitmap_index("items_jbm", ITEMS, rizzdb_core::ColumnId::new(3))
        .expect("items_jbm index");
    let side_tables = setup_side_tables(&engine);
    let (lines, _) = engine.create_table(lines_table()).expect("lines table");
    // Two ordered indexes from the setup, and a run-time one created and dropped by a separate
    // stream (so the driver's other choices stay independent).
    let ordered = setup_ordered_indexes(&engine, lines);
    let ddl_tables = [ITEMS, side_tables.side, lines];
    let mut ddl_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x23_1dc0_ffee);
    let mut run_time: Option<rizzdb_core::IndexId> = None;
    // Separate streams decide patches of `items`, JSON payload mutations, and the `lines` writes,
    // so the driver's other choices stay independent.
    let mut patch_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x22_0bad_cafe);
    let mut payload_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x40_f750_0b1a);
    let mut line_writes: BTreeMap<i64, LineWrite> = BTreeMap::new();
    // Which driver commits also write the side table; a separate stream, so the driver's own
    // choices stay independent.
    let mut side_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x5151_dead_beef);
    // The backup stream's own random stream.
    let mut backup_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x26_bac0_0b5e);
    // The side table's writes by commit timestamp, acknowledged or in flight; after a recovery,
    // those at or below its `visible_ts` (inserts, updates of `v` and `w`, deletes).
    let mut side_writes: BTreeMap<i64, SideWrite> = BTreeMap::new();
    let mut next_id = rows;
    let mut stats = CrashStats::default();
    let mut checked = 0;
    let mut file_states = FileStates::new();
    check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
    for iter in 0..iterations {
        let targeting_iter0 = target_coverage && iter == 0;
        let targeting_last_ack = target_coverage
            && !backups
            && async_ratio == 0.0
            && iter > 0
            && iter + 1 == iterations
            && stats.at_acknowledged == 0;
        // LSM storage does many more operations per commit (flushes, compactions): a
        // longer budget gives each iteration a comparable number of commits.
        let budget = if lsm { 20_000 } else { 2_000 };
        if !targeting_iter0 && !targeting_last_ack {
            let min_ops = if target_coverage && iterations >= 8 {
                if lsm { 3_000 } else { 300 }
            } else {
                20
            };
            vfs.halt_after(rng.random_range(min_ops..budget));
        }
        let mut acknowledged = engine.visible_ts();
        let mut in_flight: Option<Commit> = None;
        let mut unsynced = Unsynced::default();
        let mut iter_commits = 0usize;
        let mut commits_since_checkpoint: Option<usize> = None;
        let mut override_crash_seed: Option<u64> = None;
        let mut async_burst_commits: Option<usize> = None;
        'run: loop {
            if targeting_last_ack && iter_commits >= 10 {
                vfs.halt_after(0);
                break 'run;
            }
            let in_async_burst = async_burst_commits.is_some();
            if !in_async_burst && rng.random_bool(0.05) {
                // A halt inside this round hits the builds in their current steps.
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
            let force_sync_ddl = targeting_iter0
                && !backups
                && async_ratio == 0.0
                && (stats.index_creates == 0 || stats.index_drops == 0);
            if !in_async_burst
                && (force_sync_ddl || ddl_rng.random_bool(0.01))
                && !engine.poisoned()
            {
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
                        let (table, columns, unique) = if force_sync_ddl {
                            DDL_TARGETS[0]
                        } else {
                            DDL_TARGETS[ddl_rng.random_range(0..DDL_TARGETS.len())]
                        };
                        engine
                            .create_ordered_index(
                                DDL_NAME,
                                ddl_tables[usize::from(table)],
                                columns
                                    .iter()
                                    .map(|c| rizzdb_core::ColumnId::new(*c))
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
                    Err(Error::Io(_) | Error::Poisoned) if vfs.halted() => break 'run,
                    Err(e) => panic!("index DDL: {e:?}"),
                }
            }
            if !in_async_burst && lsm && rng.random_bool(0.02) {
                engine.maintain_storage();
            }
            if !in_async_burst && rng.random_bool(0.01) {
                engine.gc();
            }
            if !in_async_burst && lsm && !engine.poisoned() {
                check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
            }
            let sync_ready_for_checkpoint = targeting_iter0
                && !backups
                && async_ratio == 0.0
                && commits_since_checkpoint.is_none()
                && stats.item_patches > 0
                && stats.line_inserts > 0
                && stats.line_patches > 0
                && stats.side_updates > 0
                && stats.side_deletes > 0
                && stats.index_creates > 0
                && stats.index_drops > 0
                && stats.clean_row_index_checks > 0;
            let async_ready_for_checkpoint = targeting_iter0
                && !backups
                && async_ratio > 0.0
                && async_burst_commits.is_none()
                && iter_commits >= 2
                && !side_writes.is_empty();
            let force_checkpoint = sync_ready_for_checkpoint || async_ready_for_checkpoint;
            if force_checkpoint && lsm && !engine.poisoned() {
                engine.maintain_storage();
                check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
            }
            // An LSM loop checkpoints ten times as often, so most recoveries find persisted
            // representations (loaded after every such recovery) and halts land in
            // representation writes; the reference loop keeps the lower rate.
            if !in_async_burst
                && (force_checkpoint || rng.random_bool(if lsm { 0.03 } else { 0.003 }))
            {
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
                    iter_commits += 1;
                }
                unsynced.fold(&mut contents, engine.durable_ts());
                if let Some(commit) = interleaved.in_flight {
                    stats.unknown_outcomes += 1;
                    in_flight = Some(commit);
                    break 'run;
                }
                match result {
                    Ok(()) => {}
                    // Only the halt fails a checkpoint here (including through its drain's own
                    // WAL sync, which poisons).
                    Err(Error::Io(_) | Error::Poisoned) if vfs.halted() => break 'run,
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
                if sync_ready_for_checkpoint {
                    commits_since_checkpoint = Some(0);
                }
                if async_ready_for_checkpoint {
                    async_burst_commits = Some(0);
                    continue 'run;
                }
            }
            // The backup stream, on its own random stream. A backup into a second file system,
            // halted on either side: the driver's halt may land in it, and half of the backups
            // also halt their destination. The crashed destination is refused or recovers to the
            // model at `T` (`check_backup_restore`).
            let targeted_backup = targeting_iter0 && backups && iter_commits >= 2;
            if backups
                && (targeted_backup || backup_rng.random_bool(0.01))
                && !engine.poisoned()
                && !vfs.halted()
            {
                stats.backups += 1;
                let dest = SimVfs::new(backup_rng.random());
                if targeted_backup {
                    if stats.backups_restored == 0 {
                        // First targeted backup: complete backup restored to `T`.
                    } else if stats.backup_halts[1] == 0 {
                        // Second targeted backup: halt destination before manifest sync.
                        dest.halt_after(1);
                    } else if stats.backup_halts[0] == 0 {
                        // Third targeted backup: halt source inside `Vfs::export`.
                        vfs.halt_on_next("export", "");
                    }
                } else if backup_rng.random_bool(0.5) {
                    dest.halt_after(backup_rng.random_range(0..200));
                }
                let result =
                    engine.backup(Arc::new(dest.clone()), rizzdb_txn::BackupOptions::default());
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
                if targeted_backup
                    && (stats.backups_restored == 0
                        || stats.backup_halts[1] == 0
                        || stats.backup_halts[0] == 0)
                {
                    continue 'run;
                }
            }
            let mut tx = engine.begin();
            let mut changes = Vec::new();
            let mut item_patches = 0;
            let force_item_patch =
                targeting_iter0 && !backups && async_ratio == 0.0 && stats.item_patches == 0;
            let item_ops = if in_async_burst {
                rng.random_range(1..=2)
            } else {
                rng.random_range(1..=10)
            };
            for step in 0..item_ops {
                let key = if force_item_patch && step == 0 {
                    0
                } else {
                    rng.random_range(0..next_id)
                };
                let result = if !(force_item_patch && step == 0) && rng.random_bool(0.2) {
                    let row = gen_row(&mut rng, &zipf, next_id);
                    next_id += 1;
                    changes.push(change_of(&row));
                    tx.insert(ITEMS, row).map(|_| ())
                } else {
                    match tx.get_by_pk(ITEMS, &[Value::Int64(key)]) {
                        // An LSM table's run read after the halt (the reference authority
                        // reads memory): the run ends like a failed commit.
                        // An `Io` before the halt (a lost run file) is a bug.
                        Err(Error::Io(_)) if vfs.halted() => break 'run,
                        Err(e) => panic!("read: {e:?}"),
                        Ok(None) => Ok(()),
                        Ok(Some((rid, _)))
                            if !(force_item_patch && step == 0) && rng.random_bool(0.15) =>
                        {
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
                            let mutate_payload = payload_rng.random_bool(0.4);
                            if mutate_payload {
                                values[3] = if payload_rng.random_bool(0.25) {
                                    Value::Null
                                } else {
                                    const PHRASES: [&str; 4] = [
                                        "quantum ledger",
                                        "cobalt falcon",
                                        "alpine compass",
                                        "velvet summit",
                                    ];
                                    let phrase =
                                        PHRASES[payload_rng.random_range(0..PHRASES.len())];
                                    let text = format!(
                                        r#"{{"n":{},"tag":"t{}","note":"{phrase}"}}"#,
                                        payload_rng.random_range(0..1000),
                                        payload_rng.random_range(0..10),
                                    );
                                    Value::Json(
                                        rizzdb_core::Json::parse(&text).expect("valid JSON"),
                                    )
                                };
                            }
                            let row = rizzdb_core::Row::new(values);
                            changes.push(change_of(&row));
                            // Half of the updates are patches of the changed slots.
                            if (force_item_patch && step == 0) || patch_rng.random_bool(0.5) {
                                let mut slots = Vec::new();
                                if named {
                                    slots.push((
                                        rizzdb_core::ColumnId::new(1),
                                        row.values()[1].clone(),
                                    ));
                                }
                                slots
                                    .push((rizzdb_core::ColumnId::new(2), row.values()[2].clone()));
                                if mutate_payload {
                                    slots.push((
                                        rizzdb_core::ColumnId::new(3),
                                        row.values()[3].clone(),
                                    ));
                                }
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
                    Err(Error::Io(_)) if vfs.halted() => break 'run,
                    Err(e) => panic!("single driver: no conflicts: {e:?}"),
                }
            }
            if changes.is_empty() {
                continue;
            }
            // Multi-table transaction (single driver: the commit's timestamp is the next one).
            // Half of the side writes insert; the others update `w` (crossing the bands at 3 and
            // 10), `v`, both, or delete a live row.
            let mut side_write = if targeting_iter0 && !backups && !in_async_burst {
                let live = side_state(&side_writes);
                if live.len() < 2 {
                    Some(SideWrite::Insert)
                } else if async_ratio == 0.0 && stats.side_updates == 0 {
                    let k = *live.keys().next().expect("a live key");
                    Some(SideWrite::Update(k, Some(1), Some(5)))
                } else if async_ratio == 0.0 && stats.side_deletes == 0 {
                    let k = *live.keys().next().expect("a live key");
                    Some(SideWrite::Delete(k))
                } else {
                    None
                }
            } else {
                None
            };
            if side_write.is_none() {
                side_write = side_rng.random_bool(0.3).then(|| {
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
            }
            if let Some(write) = side_write {
                let key = ts_key(acknowledged.next());
                let written = match write {
                    SideWrite::Insert => tx.insert(side_tables.side, side_row(key)).map(|_| ()),
                    SideWrite::Update(k, v, w) => {
                        match tx.get_by_pk(side_tables.side, &[Value::Int64(k)]) {
                            Ok(Some((rid, _))) => {
                                let mut slots = Vec::new();
                                if let Some(v) = v {
                                    slots.push((rizzdb_core::ColumnId::new(1), Value::Int64(v)));
                                }
                                if let Some(w) = w {
                                    slots.push((rizzdb_core::ColumnId::new(2), Value::Int64(w)));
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
                    // A run-time unique `side(v)` (building, before its validation fails it)
                    // refuses a repeated `v`; the transaction goes on without it.
                    Err(Error::UniqueViolation { .. }) => {
                        side_write = None;
                        stats.unique_refusals += 1;
                    }
                    Err(Error::Io(_)) if vfs.halted() => break 'run,
                    Err(e) => panic!("side write: {e:?}"),
                }
            }
            // The lines of this commit, or a patch of an earlier line.
            let order = i64::try_from(acknowledged.next().get()).expect("timestamp fits i64");
            let forced_line = if targeting_iter0 && !backups && async_ratio == 0.0 {
                if stats.line_inserts == 0 {
                    Some(LineWrite::Insert)
                } else if stats.line_patches == 0 {
                    line_writes
                        .iter()
                        .find(|(_, w)| matches!(w, LineWrite::Insert))
                        .map(|(o, _)| LineWrite::Patch(*o, 0))
                } else {
                    None
                }
            } else {
                None
            };
            let line_write = forced_line.or_else(|| match patch_rng.random_range(0..10) {
                0 | 1 => Some(LineWrite::Insert),
                // Any inserted order (not only the first 8).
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
            });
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
                Err(Error::Io(_)) if vfs.halted() => break 'run,
                Err(e) => panic!("lines write: {e:?}"),
            }
            let durability =
                if in_async_burst || (async_ratio > 0.0 && rng.random_bool(async_ratio)) {
                    rizzdb_txn::Durability::Async
                } else {
                    rizzdb_txn::Durability::Sync
                };
            tx.set_durability(durability);
            if targeting_iter0
                && !backups
                && async_ratio == 0.0
                && commits_since_checkpoint.is_some_and(|n| n >= 1)
            {
                vfs.halt_on_next("sync_data", "wal-");
            }
            let committed = tx.commit();
            if !in_async_burst && lsm && !engine.poisoned() {
                check_installs(&engine, &vfs, &mut validator, &mut checked, &mut stats);
            }
            match committed {
                Ok(Some(ts)) => {
                    assert_eq!(ts, acknowledged.next(), "dense commits");
                    acknowledged = ts;
                    iter_commits += 1;
                    if let Some(n) = &mut commits_since_checkpoint {
                        *n += 1;
                    }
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
                    if durability == rizzdb_txn::Durability::Async {
                        stats.async_commits += 1;
                    } else {
                        assert!(
                            engine.durable_ts() >= ts,
                            "an acknowledged Sync commit is durable"
                        );
                    }
                    if let Some(burst) = &mut async_burst_commits {
                        *burst += 1;
                        if *burst >= 4
                            && let Some(chosen) = find_torn_group_crash_seed(
                                &vfs,
                                engine.durable_ts(),
                                acknowledged,
                                seed ^ 0x7ea4_5eed,
                            )
                        {
                            override_crash_seed = Some(chosen);
                            vfs.halt_after(0);
                            break 'run;
                        }
                        if *burst >= 18 {
                            vfs.halt_after(0);
                            break 'run;
                        }
                    } else if !vfs.halted()
                        && !engine.poisoned()
                        && (stats.commits % 32 == 16
                            || (targeting_iter0
                                && !backups
                                && async_ratio == 0.0
                                && stats.clean_row_index_checks == 0))
                    {
                        for idx in [INDEX, items_id, side_tables.side_index] {
                            match engine.check_bitmap_index_clean_rows(idx) {
                                Ok(()) => stats.clean_row_index_checks += 1,
                                Err(msg) if msg == "the index is not attached" => {}
                                Err(_) if vfs.halted() => break 'run,
                                Err(msg) => {
                                    panic!("clean-row bitmap check of {idx:?} at {ts}: {msg}")
                                }
                            }
                        }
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
                Err(Error::Poisoned | Error::Io(_)) if vfs.halted() => break 'run,
                // A stalled commit's help (LSM) does I/O: after the halt it fails and is
                // waited out until the stall timeout.
                Err(Error::WriteStalled(_)) if vfs.halted() => break 'run,
                Err(e) => panic!("commit: {e:?}"),
            }
        }
        validator.drain();
        // Everything at or below `durable_ts` survives the crash.
        let durable = engine.durable_ts();
        unsynced.fold(&mut contents, durable);
        if targeting_iter0 && override_crash_seed.is_none() && in_flight.is_some() {
            override_crash_seed =
                find_in_flight_crash_seed(&vfs, durable, acknowledged, seed ^ 0xa11_f119);
        }
        // Kept until the recovery's re-persist is checked: a file the crashed manifest names
        // may have a `written_at` only this history covers.
        let previous = validator;
        if lsm {
            let s = engine.lsm_stats();
            stats.flushes += s.flushes;
            stats.compactions += s.compactions;
            stats.intra_l0_merges += s.compactions_by_kind[4];
        }
        // No checkpoint fell back for a derived entry it could not build (an engine bug the
        // release fallback would hide).
        assert_eq!(engine.checkpoint_stats().derived_mismatches, 0);
        if std::env::var("RIZZDB_DEBUG_CRASH").is_ok() {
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
        let crash_seed = override_crash_seed.unwrap_or_else(|| rng.random());
        vfs = vfs.crash(crash_seed);
        let (_, persisted) = recovered_entries(&vfs);
        engine = Engine::open(
            Arc::new(vfs.clone()),
            crash_config(storage, preallocate, &vfs),
        )
        .expect("recover");
        // The representations the chosen manifest persisted are loaded and attached when `open`
        // returns; no forbidden fallback.
        assert_no_content_fallback(&engine);
        let loaded: BTreeSet<_> = engine
            .recovery_report()
            .derived_loaded
            .iter()
            .copied()
            .collect();
        // Every persisted representation loads.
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
        // `side_v` (two positions, one banded) loaded from its file.
        if loaded.contains(&rizzdb_log::manifest::RepKey::Index(side_tables.side_index)) {
            stats.side_v_loaded += 1;
        }
        // Both representations of `items` loaded from their files.
        if [INDEX, items_id]
            .iter()
            .all(|i| loaded.contains(&rizzdb_log::manifest::RepKey::Index(*i)))
        {
            stats.items_both_loaded += 1;
        }
        assert_eq!(
            engine.checkpoint_stats().derived_mismatches,
            0,
            "re-persist"
        );
        let verify_report = engine
            .verify(VerifyOptions::default())
            .expect("post-crash verify");
        assert!(
            verify_report.is_ok(),
            "post-crash verify findings: {:?}",
            verify_report.findings
        );
        let scrub_report = engine.scrub_step().expect("post-crash scrub_step");
        assert!(
            scrub_report.is_ok(),
            "post-crash scrub_step findings: {:?}",
            scrub_report.findings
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
        // The run-time index as recovered (an unknown create outcome or a failed unique build);
        // every ready ordered index equals a fresh build of its table, and the setup's two are
        // ready.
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
        stats
            .index_oracle
            .add(&rizzdb_txn::testing::check_engine_indexes_vs_scan(
                &engine,
                seed ^ (iter as u64).wrapping_mul(0x517c_c1b7_2722_0a95),
            ));
        stats.iterations += 1;
    }
    stats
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

/// Crash points in every build step: from one fixture (`rows` loaded `items`, checkpointed),
/// each run creates an ordered index (a non-unique `items(category, value)`, or with `unique` a
/// unique `items(value)`, which fails over the fixture's duplicates), halts the file system
/// after `k` more operations while it steps the build (with a commit changing an indexed row
/// between steps), crashes, recovers and waits for the build: the index must be ready and equal
/// a fresh build of the recovered table, or (unique) have failed with `UniqueViolation` and be
/// dropped. `k` sweeps the operations of one uninterrupted build in steps of `stride`.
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
    use rizzdb_core::ColumnId;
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
            tx.update(ITEMS, rid, rizzdb_core::Row::new(values))
                .expect("update");
            let (rid, old) = tx
                .get_by_pk(ITEMS, &[Value::Int64(2)])
                .expect("read")
                .expect("row 2");
            let mut values = old.values().to_vec();
            values[2] = Value::Int64(-1);
            tx.update(ITEMS, rid, rizzdb_core::Row::new(values))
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
        // the build; `seed ^ k` only picks the crash's unsynced survivors.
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
            if step == rizzdb_txn::Step::Done || phase.is_none() {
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
                if tx
                    .update(ITEMS, rid, rizzdb_core::Row::new(values))
                    .is_err()
                {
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
                    rizzdb_log::files::parse_file_name(n).is_some()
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
                assert!(
                    engine.begin_read_only().index_readable(i),
                    "the recovered index is readable"
                );
                let (n, _) = check_ordered_indexes(&engine, &[ITEMS]);
                assert_eq!(n, 2, "primary key and recovered index are checked");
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

/// Backup crash safety (as [`build_crash_points`]): from one fixture (`rows` loaded `items` and
/// a small table `bk`, checkpointed with flushes, then four `bk` commits after each open, so
/// the backup has runs and a WAL tail), each run halts the **source** after `k` operations of
/// one backup (first sweep), or the **destination** (second sweep), while a backup hook commits
/// a `bk` row before every export (above `T`). Then:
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
    let bk_row = |k: i64| rizzdb_core::Row::new(vec![Value::Int64(k), Value::Int64(k)]);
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
                if !matches!(point, rizzdb_txn::BackupPoint::Export(_)) {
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
            let result =
                engine.backup(Arc::new(dest.clone()), rizzdb_txn::BackupOptions::default());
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

/// Outcomes of [`multi_writer_crash_loop`].
#[derive(Debug, Default)]
pub struct MultiWriterCrashStats {
    /// Crash/recover rounds completed.
    pub iterations: usize,
    /// Acknowledged `Durability::Sync` writer commits across all threads.
    pub sync_commits: usize,
    /// Acknowledged `Durability::Async` writer commits across all threads.
    pub async_commits: usize,
    /// Acknowledged `Engine::bulk_load` table loads across all rounds.
    pub bulk_loads: usize,
    /// Dynamic index `CREATE` / `DROP` DDL operations committed.
    pub index_ddl: usize,
    /// `ALTER TABLE` operations committed on `items`.
    pub schema_alters: usize,
    /// Checkpoints completed before a halt.
    pub checkpoints: usize,
    /// Clean-row bitmap checks completed on `items_category` with live dirty rows.
    pub clean_row_checks: usize,
    /// Ready ordered indexes verified against a fresh scan after recovery.
    pub ordered_checked: usize,
    /// Full-text index recovery verifications completed.
    pub fts_checked: usize,
    /// Dynamic JSON bitmap index recovery verifications completed.
    pub json_bitmap_checked: usize,
    /// Full index-versus-scan oracle totals across all four index families after recovery.
    pub index_oracle: rizzdb_txn::testing::IndexOracleStats,
}

fn mw_json_payload(word_idx: usize, tier_idx: usize, n: i64) -> rizzdb_core::Json {
    const WORDS: [&str; 4] = ["quartz", "falcon", "velvet", "cobalt"];
    const TIERS: [&str; 3] = ["gold", "silver", "bronze"];
    let w = WORDS[word_idx % WORDS.len()];
    let t = TIERS[tier_idx % TIERS.len()];
    let raw = if n % 11 == 0 {
        // Periodic JSON schema shift (mixed type on `extra`, nested array/object) to exercise
        // shredded JSON column blocks across flushes and compactions (`docs/internals/indexes-and-segments.md`).
        format!(r#"{{"word":"{w}","tier":"{t}","n":{n},"nested":{{"flag":true}},"extra":"shift"}}"#)
    } else {
        format!(r#"{{"word":"{w}","tier":"{t}","n":{n},"nested":{{"flag":false}},"extra":{n}}}"#)
    };
    rizzdb_core::Json::parse(&raw).expect("valid multi-writer JSON payload")
}

/// Multi-writer crash/recover campaign (`docs/internals/mvcc-and-transactions.md`, `ADR-0011`, `docs/internals/indexes-and-segments.md`, `docs/internals/indexes-and-segments.md`, `docs/internals/storage-and-wal.md`):
/// `writers` concurrent threads execute `Sync` and `Async` group-commit transactions (including
/// column patches) alongside a concurrent DDL/maintenance worker executing `Engine::bulk_load`,
/// `CREATE`/`DROP INDEX` (ordered, FTS, JSON bitmap), `ALTER TABLE`, and `checkpoint` until a
/// `SimVfs` halt, followed by power-loss crash recovery and full state + index verification.
///
/// # Panics
///
/// On any lost acknowledged `Sync` commit, `ShadowValidator` violation, or post-crash row/index
/// divergence.
pub fn multi_writer_crash_loop(
    rows: i64,
    writers: usize,
    iterations: usize,
    seed: u64,
    storage: RowStorage,
) -> MultiWriterCrashStats {
    use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, RowId, Value};
    use rizzdb_txn::{Durability, JsonBitmapPred};
    use std::sync::{Barrier, Mutex};

    assert!(rows >= 32, "rows ({rows}) must be >= 32");
    assert!(writers >= 2, "writers ({writers}) must be >= 2");

    let mw_config = |vfs: &SimVfs| {
        let mut cfg = crash_config(storage, false, vfs);
        if storage == RowStorage::Column {
            cfg.lsm.group_entries = [16, 16];
            cfg.lsm.group_bytes = [256, 256];
            cfg.lsm.max_group_entries = 16;
        }
        cfg
    };

    let mut vfs = SimVfs::new(seed);
    let mut engine =
        Arc::new(Engine::create(Arc::new(vfs.clone()), mw_config(&vfs)).expect("create"));
    engine
        .create_table(crate::data::items_table())
        .expect("create items");

    // Partition keys `16..rows` across writers so each key has a single `Sync` owner (exact
    // ground-truth durability oracle without serializing group commit), while keys `0..16` are
    // contested across all writers (`Sync` + `Async`).
    type FourCols = [Value; 4];
    type OracleMap = BTreeMap<i64, (FourCols, Option<FourCols>)>;
    let mut initial_oracle: OracleMap = BTreeMap::new();
    {
        let mut tx = engine.begin();
        for k in 0..rows {
            let cat = format!("c{:02}", k % 8);
            let payload = Value::Json(mw_json_payload(k as usize, (k as usize) / 2, k));
            let vals = [
                Value::Int64(k),
                Value::text(&cat),
                Value::Int64(k * 10),
                payload,
            ];
            tx.insert(ITEMS, Row::new(vals.to_vec()))
                .expect("seed insert");
            if k >= 16 {
                initial_oracle.insert(k, (vals, None));
            }
        }
        tx.commit().expect("seed commit");
    }

    // Base indexes spanning every engine index family: bitmap, ordered, full-text, and JSON bitmap.
    let (bmp_id, _) = engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("create bitmap index");
    assert_eq!(bmp_id, INDEX);
    let (base_ord, _) = engine
        .create_ordered_index(
            "items_cat_val",
            ITEMS,
            vec![ColumnId::new(1), ColumnId::new(2)],
            false,
        )
        .expect("create ordered index");
    engine
        .wait_index_ready(base_ord, Duration::from_secs(60))
        .expect("ordered ready");
    engine
        .create_fulltext_index("items_fts", ITEMS, vec![ColumnId::new(1), ColumnId::new(3)])
        .expect("create fts index");
    engine
        .create_json_bitmap_index("items_jbm", ITEMS, ColumnId::new(3))
        .expect("create json bitmap index");

    let oracle = Arc::new(Mutex::new(initial_oracle));
    let acked_bulk: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let mut added_col: Option<ColumnId> = None;
    let mut dyn_index: Option<rizzdb_core::IndexId> = None;
    let mut stats = MultiWriterCrashStats::default();
    let mut master_rng = ChaCha8Rng::seed_from_u64(seed ^ 0x4d57_c2a5);

    for iter in 0..iterations {
        let mut validator = ShadowValidator::attach(&engine).expect("attach shadow validator");
        let barrier = Arc::new(Barrier::new(writers + 1));
        let sync_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let async_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut handles = Vec::with_capacity(writers);
        for wid in 0..writers {
            let e = Arc::clone(&engine);
            let vfs_w = vfs.clone();
            let bar = Arc::clone(&barrier);
            let orc = Arc::clone(&oracle);
            let sc = Arc::clone(&sync_count);
            let ac = Arc::clone(&async_count);
            let w_seed = seed
                .wrapping_add((iter as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
                .wrapping_add((wid as u64 + 1).wrapping_mul(0xbf58_476d_1ce4_e5b9));

            handles.push(std::thread::spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(w_seed);
                let owned: Vec<i64> = (16..rows)
                    .filter(|&k| (k as usize) % writers == wid)
                    .collect();
                bar.wait();

                for step in 0..24usize {
                    if vfs_w.halted() {
                        break;
                    }
                    if !owned.is_empty() && rng.random_bool(0.7) {
                        let k = owned[rng.random_range(0..owned.len())];
                        let mut tx = e.begin();
                        tx.set_durability(Durability::Sync);
                        let Ok(def) = tx.table_def(ITEMS) else {
                            break;
                        };
                        let ncols = def.columns.len();
                        let fetched = match tx.get_by_pk(ITEMS, &[Value::Int64(k)]) {
                            Ok(Some(pair)) => pair,
                            Ok(None) => panic!("partitioned key {k} missing before crash"),
                            Err(_) if vfs_w.halted() => break,
                            Err(err) => panic!("unexpected get_by_pk error: {err:?}"),
                        };
                        let (rid, old_row) = fetched;
                        let new_cat = format!("c{:02}", (k + step as i64 + wid as i64) % 8);
                        let new_val = (iter as i64 * 10_000) + (step as i64 * 100) + k;
                        let new_json = Value::Json(mw_json_payload(
                            step + wid + iter,
                            step + (k as usize),
                            new_val,
                        ));
                        let four: FourCols = [
                            Value::Int64(k),
                            Value::text(&new_cat),
                            Value::Int64(new_val),
                            new_json,
                        ];

                        let write_res = if rng.random_bool(0.35) {
                            tx.update_columns(
                                ITEMS,
                                rid,
                                &[
                                    (ColumnId::new(1), four[1].clone()),
                                    (ColumnId::new(2), four[2].clone()),
                                    (ColumnId::new(3), four[3].clone()),
                                ],
                            )
                        } else {
                            let mut full = four.to_vec();
                            for slot in 4..ncols {
                                full.push(
                                    old_row
                                        .values()
                                        .get(slot)
                                        .cloned()
                                        .unwrap_or(Value::Int64(0)),
                                );
                            }
                            tx.update(ITEMS, rid, Row::new(full))
                        };
                        if write_res.is_err() {
                            break;
                        }

                        orc.lock().expect("oracle").get_mut(&k).expect("key").1 =
                            Some(four.clone());
                        match tx.commit() {
                            Ok(Some(_)) => {
                                let mut g = orc.lock().expect("oracle");
                                let entry = g.get_mut(&k).expect("key");
                                entry.0 = four;
                                entry.1 = None;
                                sc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(None) => {
                                orc.lock().expect("oracle").get_mut(&k).expect("key").1 = None;
                            }
                            Err(Error::WriteConflict { .. } | Error::SchemaChanged { .. }) => {
                                orc.lock().expect("oracle").get_mut(&k).expect("key").1 = None;
                            }
                            Err(
                                Error::CommitOutcomeUnknown
                                | Error::Io(_)
                                | Error::Poisoned
                                | Error::WriteStalled(_)
                                | Error::SnapshotTooOld { .. }
                                | Error::LockNotAvailable { .. },
                            ) if vfs_w.halted() => {
                                break;
                            }
                            Err(err) => panic!("unexpected partitioned Sync commit error: {err:?}"),
                        }
                    } else {
                        // Contested key `0..16` mixing `Async` and `Sync` commits.
                        let k = rng.random_range(0..16i64);
                        let is_async = rng.random_bool(0.5);
                        let mut tx = e.begin();
                        tx.set_durability(if is_async {
                            Durability::Async
                        } else {
                            Durability::Sync
                        });
                        let Ok(def) = tx.table_def(ITEMS) else {
                            break;
                        };
                        let ncols = def.columns.len();
                        let cur = match tx.get_by_pk(ITEMS, &[Value::Int64(k)]) {
                            Ok(v) => v,
                            Err(_) if vfs_w.halted() => break,
                            Err(err) => panic!("contested get_by_pk: {err:?}"),
                        };
                        let mut vals = vec![
                            Value::Int64(k),
                            Value::text(&format!("c{:02}", (k + step as i64) % 8)),
                            Value::Int64(step as i64),
                            Value::Json(mw_json_payload(step, wid, k)),
                        ];
                        while vals.len() < ncols {
                            vals.push(Value::Int64(0));
                        }
                        let wres = match cur {
                            None => tx.insert(ITEMS, Row::new(vals)).map(|_| ()),
                            Some((rid, _)) if rng.random_bool(0.25) => tx.delete(ITEMS, rid),
                            Some((rid, _)) => tx.update(ITEMS, rid, Row::new(vals)),
                        };
                        if wres.is_err() {
                            continue;
                        }
                        match tx.commit() {
                            Ok(Some(_)) => {
                                if is_async {
                                    ac.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                } else {
                                    sc.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                            Ok(None)
                            | Err(
                                Error::WriteConflict { .. }
                                | Error::DuplicateKey { .. }
                                | Error::SchemaChanged { .. },
                            ) => {}
                            Err(
                                Error::CommitOutcomeUnknown
                                | Error::Io(_)
                                | Error::Poisoned
                                | Error::WriteStalled(_)
                                | Error::SnapshotTooOld { .. }
                                | Error::LockNotAvailable { .. },
                            ) if vfs_w.halted() => {
                                break;
                            }
                            Err(err) => panic!("unexpected contested commit error: {err:?}"),
                        }
                    }
                }
            }));
        }

        // Coordinator / DDL / bulk_load / checkpoint thread running concurrently with writers.
        // Round 0 completes one guaranteed cycle of `bulk_load`, `ALTER TABLE`, and index DDL
        // before halting mid-checkpoint; subsequent rounds arm `halt_after` immediately after
        // releasing the writer barrier and rotate coordinator op order across `iter % 4` so
        // simulated power losses hit mid-`bulk_load`, mid-`ALTER TABLE`, mid-index-DDL, and
        // mid-group-commit.
        barrier.wait();
        if iter > 0 {
            vfs.halt_after(master_rng.random_range(4..65));
        }

        for step in 0..4usize {
            if vfs.halted() {
                break;
            }
            match (iter + step) % 4 {
                0 => {
                    let bulk_name = format!("mw_bulk_{iter}");
                    if let Ok((bt, _)) = engine.create_table(small_table(&bulk_name)) {
                        let load_rows = (0..32i64)
                            .map(|k| Row::new(vec![Value::Int64(k), Value::Int64(k * 3)]));
                        if let Ok(n) = engine.bulk_load(bt, load_rows) {
                            assert_eq!(n, 32);
                            acked_bulk.lock().expect("bulk").push((bulk_name, n));
                            stats.bulk_loads += 1;
                        }
                    }
                }
                1 => {
                    if let Some(col_id) = added_col
                        && iter % 2 == 1
                    {
                        if engine
                            .rename_column(ITEMS, col_id, &format!("mw_renamed_{iter}"))
                            .is_ok()
                        {
                            stats.schema_alters += 1;
                        }
                    } else if let Ok((cid, _)) = engine.add_column(
                        ITEMS,
                        ColumnDef {
                            name: format!("mw_extra_{iter}"),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        Value::Int64(iter as i64),
                    ) {
                        added_col = Some(cid);
                        stats.schema_alters += 1;
                    }
                }
                2 => {
                    if let Some(old_id) = dyn_index.take() {
                        if engine.drop_index(old_id).is_ok() {
                            stats.index_ddl += 1;
                        }
                    } else {
                        let created = match iter % 3 {
                            0 => engine
                                .create_ordered_index(
                                    &format!("mw_dyn_ord_{iter}"),
                                    ITEMS,
                                    vec![ColumnId::new(2)],
                                    false,
                                )
                                .map(|(id, _)| id),
                            1 => engine
                                .create_fulltext_index(
                                    &format!("mw_dyn_fts_{iter}"),
                                    ITEMS,
                                    vec![ColumnId::new(3)],
                                )
                                .map(|(id, _)| id),
                            _ => engine
                                .create_json_bitmap_index(
                                    &format!("mw_dyn_jbm_{iter}"),
                                    ITEMS,
                                    ColumnId::new(3),
                                )
                                .map(|(id, _)| id),
                        };
                        if created.is_ok() {
                            stats.index_ddl += 1;
                        }
                    }
                }
                _ => {
                    if engine.checkpoint().is_ok() {
                        stats.checkpoints += 1;
                    }
                }
            }
        }

        if iter == 0 {
            vfs.halt_after(master_rng.random_range(12..90));
        }
        if !vfs.halted() {
            let _ = engine.checkpoint();
        }

        for h in handles {
            h.join().expect("writer thread panicked");
        }
        stats.sync_commits += sync_count.load(std::sync::atomic::Ordering::Relaxed);
        stats.async_commits += async_count.load(std::sync::atomic::Ordering::Relaxed);

        validator.drain();
        drop(validator);
        drop(engine);

        // Crash and recover!
        vfs = vfs.crash(master_rng.random());
        engine = Arc::new(
            Engine::open(Arc::new(vfs.clone()), mw_config(&vfs))
                .expect("recover multi-writer crash"),
        );

        // Wait for any surviving ordered indexes to finish building.
        let ordered_ids: Vec<rizzdb_core::IndexId> = engine
            .begin_read_only()
            .indexes_of(ITEMS)
            .into_iter()
            .filter(|d| matches!(d.kind, rizzdb_core::IndexKind::Ordered { .. }))
            .map(|d| d.id)
            .collect();
        for oid in ordered_ids {
            let _ = engine.wait_index_ready(oid, Duration::from_secs(60));
        }

        // Refresh `dyn_index`, `added_col`, and `jbm_id` from recovered catalog.
        let jbm_id = {
            let ro = engine.begin_read_only();
            dyn_index = ro
                .indexes_of(ITEMS)
                .into_iter()
                .find(|d| d.name.starts_with("mw_dyn_"))
                .map(|d| d.id);
            added_col = ro.table_def(ITEMS).ok().and_then(|def| {
                def.columns
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, c)| c.name.starts_with("mw_"))
                    .map(|(idx, _)| ColumnId::new(idx as u16))
            });
            ro.index("public", "items_jbm").expect("items_jbm durable")
        };

        // 1. Verify every partitioned `Sync` commit survived (`acked` or `in_flight`) and schema
        // slot count matches the recovered table definition.
        {
            let ro = engine.begin_read_only();
            let def = ro.table_def(ITEMS).expect("items table_def");
            let expected_cols = def.columns.len();
            let scanned = ro.scan(ITEMS).expect("scan items");
            let mut by_key: BTreeMap<i64, (RowId, Row)> = BTreeMap::new();
            for (rid, r) in scanned {
                assert_eq!(r.values().len(), expected_cols, "recovered row width");
                let Value::Int64(k) = r.values()[0] else {
                    panic!("expected Int64 PK");
                };
                assert!(by_key.insert(k, (rid, r)).is_none(), "duplicate PK {k}");
            }

            let mut g = oracle.lock().expect("oracle");
            for (&k, entry) in g.iter_mut() {
                let (_, row) = by_key
                    .get(&k)
                    .unwrap_or_else(|| panic!("partitioned key {k} lost on crash iter {iter}"));
                let got: FourCols = [
                    row.values()[0].clone(),
                    row.values()[1].clone(),
                    row.values()[2].clone(),
                    row.values()[3].clone(),
                ];
                assert!(
                    got == entry.0 || entry.1.as_ref() == Some(&got),
                    "key {k} diverged after crash iter {iter}: got={got:?}, acked={:?}, in_flight={:?}",
                    entry.0,
                    entry.1
                );
                entry.0 = got;
                entry.1 = None;
            }

            // 2. Verify every acknowledged `bulk_load` auxiliary table survived intact.
            for (bname, blen) in acked_bulk.lock().expect("bulk").iter() {
                let btid = ro
                    .table(&rizzdb_core::ObjectName::in_public(bname))
                    .unwrap_or_else(|e| panic!("acked bulk table {bname} missing: {e:?}"));
                assert_eq!(ro.scan(btid).expect("scan bulk").len(), *blen);
            }

            // 3. Verify `items_fts` exact document set against full scan.
            let fts_hits = ro
                .fts_search("items_fts", "quartz", None, 128)
                .expect("fts_search");
            let got_fts: Vec<RowId> = fts_hits.matched.iter().map(RowId::new).collect();
            let want_fts: Vec<RowId> = by_key
                .values()
                .filter(|(_, r)| {
                    let Value::Json(j) = &r.values()[3] else {
                        return false;
                    };
                    rizzdb_core::json_extract_typed(j, "word", DataType::Text).ok()
                        == Some(Value::text("quartz"))
                })
                .map(|(rid, _)| *rid)
                .collect();
            let mut sorted_want_fts = want_fts;
            sorted_want_fts.sort();
            assert_eq!(got_fts, sorted_want_fts, "FTS post-crash mismatch");
            stats.fts_checked += 1;

            // 4. Verify `items_jbm` exact candidate set against full scan.
            let gold = [Value::text("gold")];
            let jbm_cands = ro
                .json_bitmap_eval(
                    jbm_id,
                    &[JsonBitmapPred::Values {
                        path: "tier",
                        values: &gold,
                    }],
                )
                .expect("json_bitmap_eval");
            let got_jbm: Vec<RowId> = jbm_cands.iter().map(RowId::new).collect();
            let mut want_jbm: Vec<RowId> = by_key
                .values()
                .filter(|(_, r)| {
                    let Value::Json(j) = &r.values()[3] else {
                        return false;
                    };
                    rizzdb_core::json_extract_typed(j, "tier", DataType::Text).ok()
                        == Some(Value::text("gold"))
                })
                .map(|(rid, _)| *rid)
                .collect();
            want_jbm.sort();
            assert_eq!(got_jbm, want_jbm, "JSON bitmap post-crash mismatch");
            stats.json_bitmap_checked += 1;
        }

        // 5. Verify ready ordered indexes against a fresh table scan.
        let (ord_n, _) = check_ordered_indexes(&engine, &[ITEMS]);
        assert!(ord_n >= 1, "base ordered index must be ready and checked");
        stats.ordered_checked += ord_n;

        // 6. Attach `items_category` bitmap index, check full freshness, then hold a snapshot,
        // commit one partitioned mutation so a live dirty row exists, and check
        // `check_bitmap_index_clean_rows`!
        assert!(engine.wait_for_index(INDEX, engine.visible_ts(), Duration::from_secs(60)));
        engine
            .check_bitmap_index_fresh(INDEX)
            .expect("bitmap fresh after recovery");
        stats
            .index_oracle
            .add(&rizzdb_txn::testing::check_engine_indexes_vs_scan(
                &engine,
                seed ^ (iter as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
            ));
        {
            let _pin = engine.begin_read_only();
            let mut tx = engine.begin();
            let (rid, old_row) = tx
                .get_by_pk(ITEMS, &[Value::Int64(16)])
                .expect("pk 16")
                .expect("row 16");
            let mut vals = old_row.values().to_vec();
            vals[1] = Value::text(&format!("c{:02}", (iter + 3) % 8));
            let updated_four: FourCols = [
                vals[0].clone(),
                vals[1].clone(),
                vals[2].clone(),
                vals[3].clone(),
            ];
            tx.update(ITEMS, rid, Row::new(vals)).expect("dirty update");
            tx.commit().expect("dirty commit");
            oracle
                .lock()
                .expect("oracle")
                .insert(16, (updated_four, None));
            assert!(engine.wait_for_index(INDEX, engine.visible_ts(), Duration::from_secs(60)));
            engine
                .check_bitmap_index_clean_rows(INDEX)
                .expect("clean-row bitmap check with pinned dirty row");
            stats.clean_row_checks += 1;
        }

        stats.iterations += 1;
    }

    stats
}
