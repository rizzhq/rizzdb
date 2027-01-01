//! `LsmAuthority` unit tests: the authority-equivalence proptest
//! against the reference authority, driven through the test hooks (freeze, flush, compaction,
//! checkpoints, GC prunes); `get_by_key`'s excluded-reader rule; more than `max_frozen` frozen
//! memtables; the retained log's coarsening; the dirty rule; the lost-run scenario.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, DataType, IndexId, Key, KeyRange, TableId, TableStorage};
use rizzdb_log::manifest::LsmTreeKind;
use rizzdb_log::{RowMutation, SimVfs};

use super::*;
use crate::authority::Prev;
use crate::reference::RefAuthority;
use crate::table::{ReadCache, ScanRequest, TableReaderExt};

const KEYS: i64 = 12;
const PK: IndexId = IndexId::ZERO;

fn pk_entry(pk: &Key, seq: u64) -> Key {
    let mut bytes = Vec::with_capacity(pk.as_bytes().len() + rizzdb_core::key::ROW_SUFFIX);
    bytes.extend_from_slice(pk.as_bytes());
    bytes.extend_from_slice(&seq.to_be_bytes());
    Key::from_bytes(&bytes)
}

/// The table traits the equivalence harness drives on both authorities.
trait Storage: TableReader + ApplySink + Gc + DurableComponent + TableProbe {}
impl<T: TableReader + ApplySink + Gc + DurableComponent + TableProbe> Storage for T {}

fn def() -> TableDef {
    TableDef {
        id: TableId::new(3),
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(PK),
        storage: TableStorage::Lsm,
        evolution: Default::default(),
        constraints: Default::default(),
    }
}

fn tiny() -> LsmConfig {
    LsmConfig {
        memory_budget: 1 << 20,
        block_bytes: 128,
        run_target_bytes: 512,
        level_base_bytes: 1_024,
        level_ratio: 2,
        l0_trigger: 2,
        // Column runs of several blocks (matching the 128-byte entry blocks).
        group_entries: [4, 4],
        group_bytes: [128, 128],
        ..LsmConfig::default()
    }
    .with_memtable_bytes(2_048)
}

/// `tiny` with memtables that never freeze on their own (deterministic tests).
fn roomy() -> LsmConfig {
    tiny().with_memtable_bytes(1 << 20)
}

fn ts(t: u64) -> Timestamp {
    Timestamp::new(t)
}

fn row(k: i64, v: u64) -> Row {
    let text = if v.is_multiple_of(5) {
        Value::Null
    } else {
        Value::text(&"x".repeat((v % 9) as usize))
    };
    Row::new(vec![Value::Int64(k), text])
}

/// An LSM authority and its manifest over a fresh `SimVfs` database.
struct Fixture {
    vfs: Arc<dyn Vfs>,
    /// `vfs` as the simulated file system (corruption tests overwrite run files).
    sim: SimVfs,
    manifest: crate::authority::ManifestMutex,
    lsm: LsmAuthority,
    env: Arc<LsmEnv>,
    locks: Arc<LockStats>,
    config: LsmConfig,
    def: TableDef,
}

impl Fixture {
    fn new(config: LsmConfig) -> Self {
        Self::with_def(config, def())
    }

    /// Builds a fixture over a table of `def` (a column-primary `def` writes column runs).
    fn with_def(config: LsmConfig, def: TableDef) -> Self {
        let sim = SimVfs::new(7);
        let vfs: Arc<dyn Vfs> = Arc::new(sim.clone());
        let checkpointer = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
        let env = LsmEnv::new(vfs.clone(), checkpointer.retire_queue(), &config);
        let locks = Arc::new(LockStats::new(false));
        let lsm = LsmAuthority::new(def.clone(), ts(0), 0, &config, env.clone(), locks.clone())
            .with_batch(3);
        lsm.start_storage();
        Self {
            vfs,
            sim,
            manifest: crate::authority::ManifestMutex::new(checkpointer),
            lsm,
            env,
            locks,
            config,
            def,
        }
    }

    /// The engine checkpoint's protocol for this one table at `c` (= `applied`): capture,
    /// `write_checkpoint` for a dirty ticket (its runs are never the checkpoint's files), the
    /// edit applied to the current entry, install, `installed`. Returns the edit.
    fn checkpoint(&self, next_sequence: u64) -> ComponentEdit {
        let c = crate::table::coverage_of(&self.lsm).upper;
        let ticket = self.lsm.begin_checkpoint(c, next_sequence);
        let edit = if ticket.dirty {
            let mut files = ComponentFiles::new(&self.manifest, &*self.vfs, None);
            let edit = self.lsm.write_checkpoint(&ticket, c, &mut files).unwrap();
            assert!(files.created().is_empty(), "flush outputs are the flush's");
            edit
        } else if ticket.keeps_wal {
            // The engine's carry-forward of a ticket that keeps the WAL (work item 9).
            ComponentEdit::RaiseReplayFrom {
                ts: Timestamp::ZERO,
                next_sequence: 0,
            }
        } else {
            ComponentEdit::RaiseReplayFrom {
                ts: c,
                next_sequence,
            }
        };
        self.install(&edit);
        edit
    }

    fn install(&self, edit: &ComponentEdit) {
        let id = self.lsm.def.id;
        let mut m = lock_manifest(&self.manifest);
        let mut next = m.current().clone();
        let entry = edit.apply(id, next.tables.get(&id)).unwrap();
        next.tables.insert(id, entry);
        m.install(next).unwrap();
        self.lsm.installed(&m.current().tables[&id]);
    }

    fn entry(&self) -> Option<LsmEntry> {
        match lock_manifest(&self.manifest)
            .current()
            .tables
            .get(&self.lsm.def.id)
        {
            Some(TableComponent::Lsm(e)) => Some(e.clone()),
            _ => None,
        }
    }

    /// A recovery-style open of the current manifest entry.
    fn reopen(&self) -> LsmAuthority {
        let entry = self.entry().expect("an entry");
        LsmAuthority::open(
            self.def.clone(),
            ts(0),
            &entry,
            &self.config,
            self.env.clone(),
            self.locks.clone(),
        )
        .unwrap()
    }
}

/// Applies one commit to both authorities with the `prev`s read from the reference.
fn commit(
    authorities: &[&dyn Storage],
    reference: &RefAuthority,
    at: Timestamp,
    mutations: &[RowMutation],
) {
    if mutations.is_empty() {
        return; // a commit that does not touch the table applies nothing
    }
    let now = crate::table::coverage_of(reference).upper;
    let tdef = reference.def();
    let prevs: Vec<Option<(u32, Option<Key>)>> = mutations
        .iter()
        .map(|m| {
            let old = reference.get(now, m.row_id).unwrap()?;
            let len = u32::try_from(rizzdb_log::codec::row_len(&old)).unwrap();
            Some((len, tdef.key_of(&old)))
        })
        .collect();
    let deltas: Vec<Vec<crate::authority::IndexDelta>> = mutations
        .iter()
        .zip(&prevs)
        .map(|(m, p)| {
            let Some(pk_id) = tdef.primary_key_index else {
                return Vec::new();
            };
            match (&m.op, p) {
                (MutationOp::Put(row), None) => tdef
                    .key_of(row)
                    .map(|k| crate::authority::IndexDelta {
                        index: pk_id,
                        old: None,
                        new: Some(pk_entry(&k, m.row_id.sequence)),
                    })
                    .into_iter()
                    .collect(),
                (MutationOp::Delete, Some((_, Some(k)))) => vec![crate::authority::IndexDelta {
                    index: pk_id,
                    old: Some(pk_entry(k, m.row_id.sequence)),
                    new: None,
                }],
                _ => Vec::new(),
            }
        })
        .collect();
    let applied: Vec<Applied<'_>> = mutations
        .iter()
        .zip(&prevs)
        .zip(&deltas)
        .map(|((m, p), index)| Applied {
            mutation: m,
            row: crate::authority::put_row(m),
            prev: p.as_ref().map(|(len, key)| Prev {
                len: *len,
                key: key.as_ref(),
            }),
            index,
        })
        .collect();
    for a in authorities {
        a.apply(at, &applied);
    }
}

fn put(seq: u64, row: Row) -> RowMutation {
    RowMutation {
        table: TableId::new(3),
        row_id: row_id(seq),
        op: MutationOp::Put(row),
    }
}

fn delete(seq: u64) -> RowMutation {
    RowMutation {
        table: TableId::new(3),
        row_id: row_id(seq),
        op: MutationOp::Delete,
    }
}

/// Collects a columnar scan as `(RowId, values)` rows.
fn column_scan_rows(
    a: &dyn Storage,
    t: Timestamp,
    columns: &[ColumnId],
    filter: &[rizzdb_core::ValueRange],
    max: usize,
) -> Vec<(RowId, Vec<Value>)> {
    let def = def();
    let projection = Projection::Columns { def: &def, columns };
    let mut scan = a
        .scan(
            t,
            ScanRequest {
                range: crate::table::RowIdRange::all(),
                projection,
                filter,
                text_filters: &[],
                json_filters: &[],
                json_projs: &[],
                resources: None,
            },
        )
        .unwrap();
    let mut out = Vec::new();
    loop {
        let chunk = scan.next_chunk(max).unwrap();
        let batch = chunk.fetched.into_batch().unwrap();
        assert!(
            batch.row_ids.len() <= max,
            "a chunk examines at most max rows"
        );
        out.extend(batch.rows());
        if !chunk.more {
            return out;
        }
    }
}

/// Columnar scan equivalence (without the overlay): `column_scan` of the
/// authority equals the projection and filter of the reference's `scan` at `t`.
fn assert_column_scans_equal(lsm: &dyn Storage, reference: &RefAuthority, t: Timestamp) {
    use std::ops::Bound;
    // A chunk of no sequences is refused on both (code review of items 3a–3b).
    let d = def();
    for a in [lsm, reference as &dyn Storage] {
        let projection = Projection::Columns {
            def: &d,
            columns: &[ColumnId::ZERO],
        };
        let mut scan = a
            .scan(
                t,
                ScanRequest {
                    range: crate::table::RowIdRange::all(),
                    projection,
                    filter: &[],
                    text_filters: &[],
                    json_filters: &[],
                    json_projs: &[],
                    resources: None,
                },
            )
            .unwrap();
        assert!(matches!(scan.next_chunk(0), Err(Error::Unsupported { .. })));
    }
    let all = crate::table::read_all(reference, t, WORK_BOUND).unwrap();
    let filters = [
        None,
        Some(rizzdb_core::ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(Value::Int64(2)),
            upper: Bound::Excluded(Value::Int64(6)),
        }),
        Some(rizzdb_core::ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Excluded(Value::Int64(KEYS + 5)),
            upper: Bound::Unbounded,
        }),
        Some(rizzdb_core::ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::text("xxxx")),
            upper: Bound::Unbounded,
        }),
    ];
    for columns in [
        vec![ColumnId::ZERO],
        vec![ColumnId::new(1), ColumnId::ZERO],
        vec![],
    ] {
        for filter in &filters {
            let want: Vec<(RowId, Vec<Value>)> = all
                .iter()
                .filter(|(_, r)| {
                    filter
                        .as_ref()
                        .is_none_or(|f| f.matches(&r.values()[f.column.index()]))
                })
                .map(|(id, r)| {
                    (
                        *id,
                        columns
                            .iter()
                            .map(|c| r.values()[c.index()].clone())
                            .collect(),
                    )
                })
                .collect();
            for max in [1, 3, 1_000] {
                assert_eq!(
                    column_scan_rows(
                        lsm,
                        t,
                        &columns,
                        filter.as_ref().map_or(&[][..], std::slice::from_ref),
                        max
                    ),
                    want,
                    "column scan of {columns:?} filtered by {filter:?} in chunks of {max} at {t}"
                );
            }
        }
    }
}

/// Every read of exit criterion 2 at `t`, equal on both authorities.
fn assert_reads_equal(lsm: &dyn Storage, reference: &RefAuthority, t: Timestamp, seqs: u64) {
    for s in 0..seqs {
        assert_eq!(
            lsm.get(t, row_id(s)).unwrap(),
            reference.get(t, row_id(s)).unwrap(),
            "get({s}) at {t}"
        );
    }
    for k in -1..=KEYS {
        let key = Key::encode(reference.def(), &[Value::Int64(k)]).unwrap();
        assert_eq!(
            lsm.index_probe(t, PK, &key).unwrap(),
            reference.index_probe(t, PK, &key).unwrap(),
            "index_probe({k}) at {t}"
        );
        assert_eq!(
            lsm.index_get(t, PK, &key, None).unwrap(),
            reference.index_get(t, PK, &key, None).unwrap(),
            "index_get({k}) at {t}"
        );
    }
    for max in 1..=5 {
        assert_eq!(
            crate::table::read_all(lsm, t, max).unwrap(),
            crate::table::read_all(reference, t, max).unwrap(),
            "scan in chunks of {max} at {t}"
        );
    }
    // The columnar scan equals the projection of the scan, for column subsets,
    // filters on both columns (inside and outside every zone) and chunk sizes.
    assert_column_scans_equal(lsm, reference, t);
    // Every chunk returns only visible rows in RowId order, and resumes after its last key.
    let first = crate::table::scan_chunk(lsm, t, None, 2).unwrap();
    assert!(first.rows.windows(2).all(|w| w[0].0 < w[1].0));
    // A chunk of no chains is refused: `resume_after: None` would read as the end of the
    // table (code review of item 8, M2).
    for a in [lsm, reference as &dyn Storage] {
        assert!(matches!(
            crate::table::scan_chunk(a, t, None, 0),
            Err(Error::Unsupported { .. })
        ));
    }
    // `multi_get` equals a `get` per id (absent, deleted and updated ids
    // included), both projections; partial `RowId` ranges, projected and filtered.
    let d = def();
    let columns = [ColumnId::new(1), ColumnId::ZERO];
    let projected = Projection::Columns {
        def: &d,
        columns: &columns,
    };
    for step in 1..=3 {
        let ids: Vec<RowId> = (0..seqs + 2).step_by(step).map(row_id).collect();
        let want: Vec<(RowId, Row)> = ids
            .iter()
            .filter_map(|id| Some((*id, reference.get(t, *id).unwrap()?)))
            .collect();
        for a in [lsm, reference as &dyn Storage] {
            let rows: Vec<(RowId, Row)> = a
                .multi_get(t, &ids, Projection::Rows, ReadCache::Fill, None)
                .unwrap()
                .into_rows()
                .into_iter()
                .map(|(id, _, row)| (id, row))
                .collect();
            assert_eq!(rows, want, "multi_get of every {step}th id at {t}");
            let batch = a
                .multi_get(t, &ids, projected, ReadCache::Fill, None)
                .unwrap()
                .into_batch()
                .unwrap();
            let want_cols: Vec<(RowId, Vec<Value>)> = want
                .iter()
                .map(|(id, r)| {
                    (
                        *id,
                        columns.iter().map(|c| r.slot(&d, *c).clone()).collect(),
                    )
                })
                .collect();
            assert_eq!(batch.rows(), want_cols, "projected multi_get at {t}");
        }
    }
    let filter = rizzdb_core::ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(2)),
        upper: Bound::Unbounded,
    };
    for (after, until) in [(None, Some(5)), (Some(1), Some(6)), (Some(3), None)] {
        let range = crate::table::RowIdRange {
            after: after.map(row_id),
            until: until.map(row_id),
        };
        let mut seen = Vec::new();
        for a in [lsm, reference as &dyn Storage] {
            let mut cursor = a
                .scan(
                    t,
                    ScanRequest {
                        range,
                        projection: projected,
                        filter: std::slice::from_ref(&filter),
                        text_filters: &[],
                        json_filters: &[],
                        json_projs: &[],
                        resources: None,
                    },
                )
                .unwrap();
            let mut rows = Vec::new();
            loop {
                let chunk = cursor.next_chunk(2).unwrap();
                rows.extend(chunk.fetched.into_batch().unwrap().rows());
                if !chunk.more {
                    break;
                }
            }
            seen.push(rows);
        }
        assert_eq!(
            seen[0], seen[1],
            "scan of {range:?}, projected and filtered, at {t}"
        );
    }
    let range = |lower: Bound<i64>, upper: Bound<i64>| {
        let (l, u) = (
            lower.map(|v| [Value::Int64(v)]),
            upper.map(|v| [Value::Int64(v)]),
        );
        KeyRange::from_values(
            reference.def(),
            l.as_ref().map(|v| &v[..]),
            u.as_ref().map(|v| &v[..]),
        )
        .unwrap()
    };
    let ranges = [
        KeyRange::all(),
        range(Bound::Included(3), Bound::Excluded(9)),
        range(Bound::Excluded(5), Bound::Unbounded),
        range(Bound::Unbounded, Bound::Included(4)),
    ];
    for r in &ranges {
        let ir = r.to_index_range();
        assert_eq!(
            crate::chunked::collect_index_range(lsm, t, PK, &ir).unwrap(),
            crate::chunked::collect_index_range(reference, t, PK, &ir).unwrap(),
            "index_range({r:?}) at {t}"
        );
        // Projected key ranges (the LSM table decodes the slots only) in
        // chunks of 1, 2 and 5 keys.
        for max in [1, 2, 5] {
            let mut seen = Vec::new();
            for a in [lsm, reference as &dyn Storage] {
                let mut cursor = a.index_range(t, PK, &ir, projected, None).unwrap();
                let mut rows = Vec::new();
                loop {
                    let chunk = cursor.next_chunk(max).unwrap();
                    rows.extend(chunk.fetched.into_batch().unwrap().rows());
                    if !chunk.more {
                        break;
                    }
                }
                seen.push(rows);
            }
            assert_eq!(
                seen[0], seen[1],
                "projected index_range({r:?}) in chunks of {max} at {t}"
            );
        }
    }
}

fn assert_gc_state_equal(
    lsm: &dyn Storage,
    reference: &RefAuthority,
    seqs: u64,
    horizon: Timestamp,
) {
    let ids: Vec<RowId> = (0..seqs).map(row_id).collect();
    for max in [1, 3, 1_000] {
        assert_eq!(
            lsm.retained_values(horizon, ColumnId::new(1), &Value::Null, &ids, max)
                .unwrap(),
            reference
                .retained_values(horizon, ColumnId::new(1), &Value::Null, &ids, max)
                .unwrap(),
            "retained_values at {horizon} max {max}"
        );
    }
    let c = crate::table::coverage_of(lsm);
    assert_eq!(c, crate::table::coverage_of(reference));
    for (v, k) in [(c.lower, c.upper), (c.lower, horizon), (horizon, c.upper)] {
        assert_eq!(
            lsm.retained_bytes(v, k),
            reference.retained_bytes(v, k),
            "retained_bytes({v}, {k})"
        );
    }
    assert_eq!(lsm.live_bytes(), reference.live_bytes());
}

/// One random history: commits (inserts, updates, deletes, a delete and an insert of one key in
/// one commit), freezes, flushes, compactions of either tree, checkpoints, GC prunes; after
/// every step every read at three covered snapshots and the GC-dependent results are equal.
fn run_equivalence(seed: u64, steps: usize) -> BTreeMap<&'static str, usize> {
    run_equivalence_on(seed, steps, TableStorage::Lsm)
}

/// [`run_equivalence`] on a table of `storage` (`Column` uses column-format row runs).
fn run_equivalence_on(
    seed: u64,
    steps: usize,
    storage: TableStorage,
) -> BTreeMap<&'static str, usize> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let f = Fixture::with_def(tiny(), TableDef { storage, ..def() });
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone()).with_batch(3);
    let mut now = 0u64;
    let mut kinds = BTreeMap::<&str, usize>::new();
    for step in 0..steps {
        // Every interesting kind at least once (a random history of ~100 steps missed the 4 %
        // checkpoint about 2 % of the time, so the coverage assertion below was flaky).
        let forced = [
            (steps / 5, 70),
            (steps / 4, 80),
            (steps / 3, 91),
            (steps / 2, 96),
        ];
        let roll = forced
            .iter()
            .find(|(at, _)| *at == step)
            .map_or_else(|| rng.random_range(0..100), |(_, roll)| *roll);
        let kind = match roll {
            0..60 => {
                now += 1;
                let t = ts(now);
                let prev = ts(now - 1);
                let mut muts = Vec::new();
                let mut touched = std::collections::BTreeSet::new();
                for _ in 0..rng.random_range(1..=3) {
                    let k = rng.random_range(0..KEYS);
                    let key = Key::encode(reference.def(), &[Value::Int64(k)]).unwrap();
                    let owner = reference.index_get(prev, PK, &key, None).unwrap();
                    match owner {
                        Some((id, _)) if touched.contains(&id.sequence) => {}
                        Some((id, _)) => {
                            touched.insert(id.sequence);
                            match rng.random_range(0..3) {
                                0 => muts.push(put(id.sequence, row(k, rng.random()))),
                                1 => muts.push(delete(id.sequence)),
                                _ => {
                                    // Delete and re-insert the key in one commit.
                                    muts.push(delete(id.sequence));
                                    let s = reference.allocate_sequence();
                                    assert_eq!(f.lsm.allocate_sequence(), s);
                                    touched.insert(s);
                                    muts.push(put(s, row(k, rng.random())));
                                }
                            }
                        }
                        None => {
                            if muts.iter().any(|m: &RowMutation| {
                                matches!(&m.op, MutationOp::Put(r) if r.values()[0] == Value::Int64(k))
                            }) {
                                continue;
                            }
                            let s = reference.allocate_sequence();
                            assert_eq!(f.lsm.allocate_sequence(), s);
                            touched.insert(s);
                            muts.push(put(s, row(k, rng.random())));
                        }
                    }
                }
                muts.sort_by_key(|m| m.row_id);
                commit(&[&f.lsm, &reference], &reference, t, &muts);
                "commit"
            }
            60..68 => {
                // A commit that does not touch the table: no apply (docs/internals/storage-and-wal.md).
                now += 1;
                "empty"
            }
            68..76 => {
                f.lsm.freeze();
                "freeze"
            }
            76..84 => {
                f.lsm.flush_oldest(&f.manifest).unwrap();
                "flush"
            }
            84..90 => {
                let tree = if rng.random() {
                    Tree::Rows
                } else {
                    Tree::Index(PK)
                };
                if f.lsm.compact(tree, &f.manifest).unwrap() {
                    "compaction"
                } else {
                    "no compaction"
                }
            }
            90..94 => {
                f.checkpoint(f.lsm.committed_next.load(Ordering::Relaxed));
                "checkpoint"
            }
            _ => {
                let lower = crate::table::coverage_of(&f.lsm).lower.get();
                let h = ts(rng.random_range(lower..=now));
                while f.lsm.prune(h, 3).more {}
                while reference.prune(h, 3).more {}
                "gc"
            }
        };
        *kinds.entry(kind).or_default() += 1;
        // The model's `visible_ts` is `now` (docs/internals/storage-and-wal.md: the coverage upper bound);
        // `applied_through` lags it after commits that do not touch the table.
        let c = rizzdb_core::SnapshotInterval {
            lower: f.lsm.lower(),
            upper: ts(now),
        };
        let seqs = reference.allocate_sequence();
        f.lsm.allocate_sequence();
        for t in [
            c.lower,
            ts(rng.random_range(c.lower.get()..=c.upper.get())),
            c.upper,
        ] {
            assert_reads_equal(&f.lsm, &reference, t, seqs);
        }
        assert_gc_state_equal(&f.lsm, &reference, seqs, c.lower);
        let h = ts(rng.random_range(c.lower.get()..=c.upper.get()));
        assert_gc_state_equal(&f.lsm, &reference, seqs, h);
        let _ = step;
    }
    // The run reached every interesting kind.
    for k in ["commit", "freeze", "flush", "checkpoint", "gc"] {
        assert!(kinds.contains_key(k), "seed {seed}: no {k} in {kinds:?}");
    }
    // A reopen from the final manifest entry reads what the authority reads at the entry's
    // replay point once the memtables are flushed: freeze (a checkpoint keeps a small active
    // memtable in the WAL, work item 9), checkpoint (flushing every frozen memtable), then
    // compare the reopened authority at the checkpoint.
    f.lsm.freeze();
    f.checkpoint(f.lsm.committed_next.load(Ordering::Relaxed));
    let reopened = f.reopen();
    let c = crate::table::coverage_of(&f.lsm).upper;
    assert_eq!(crate::table::coverage_of(&reopened).upper, c);
    assert_eq!(
        crate::table::read_all(&reopened, c, 4).unwrap(),
        crate::table::read_all(&reference, c, 4).unwrap()
    );
    assert_eq!(reopened.live_bytes(), reference.live_bytes());
    kinds
}

/// Spec "Read paths", review 13b-6/13b-2.7: a reader whose pin was excluded (below the
/// horizon) and whose row version a flush dropped gets `SnapshotTooOld`, never corruption; a
/// key-tree entry without its row at or above the horizon is `StorageCorrupted`.
#[test]
fn get_by_key_reports_an_excluded_reader_and_corruption() {
    // Crafted delete below supplies a mismatched `prev.key` to exercise LSM missing-row
    // corruption detection directly (bypassing the PK row cache).
    let mut cfg = roomy();
    cfg.row_cache_bytes = 0;
    let f = Fixture::new(cfg);
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let s = reference.allocate_sequence();
    f.lsm.allocate_sequence();
    for t in 1..=3u64 {
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(t),
            &[put(s, row(1, t))],
        );
    }
    // GC at 3, then a flush drops the versions at 1 and 2 (memtable drop rule, H = 3).
    while f.lsm.prune(ts(3), 8).more {}
    assert!(f.lsm.freeze());
    assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    let key = Key::encode(reference.def(), &[Value::Int64(1)]).unwrap();
    assert_eq!(f.lsm.index_probe(ts(1), PK, &key).unwrap(), Some(row_id(s)));
    assert!(matches!(
        f.lsm.index_get(ts(1), PK, &key, None),
        Err(Error::SnapshotTooOld { requested, horizon }) if requested == ts(1) && horizon == ts(3)
    ));
    assert_eq!(
        f.lsm.index_get(ts(3), PK, &key, None).unwrap(),
        Some((row_id(s), row(1, 3)))
    );
    // A crafted miss: a delete without a PK tombstone leaves key 1 owned by a tombstoned row.
    let m = delete(s);
    let other = Key::encode(reference.def(), &[Value::Int64(99)]).unwrap();
    f.lsm.apply(
        ts(4),
        &[Applied {
            mutation: &m,
            row: crate::authority::put_row(&m),
            prev: Some(Prev {
                len: 3,
                key: Some(&other),
            }),
            index: &[],
        }],
    );
    let Err(Error::StorageCorrupted(c)) = f.lsm.index_get(ts(4), PK, &key, None) else {
        panic!("a key without its row at or above the horizon is corruption");
    };
    let (file, reason) = (c.file, c.reason);
    assert_eq!(file, "table t");
    assert!(reason.contains("has no row at 4"), "{reason}");
    assert!(matches!(
        crate::chunked::collect_index_range(&f.lsm, ts(4), PK, &KeyRange::all()),
        Err(Error::StorageCorrupted(_))
    ));
}

/// docs/internals/storage-and-wal.md: the key tree holds `Key` bytes, so text keys with embedded NULs
/// and shared prefixes order as their values do, in memtables and in runs: point reads, a
/// delete, and key ranges (in chunks of the fixture's three keys) equal the reference table.
#[test]
fn text_keys_with_nuls_order_by_value_in_the_key_tree() {
    let mut def = def();
    def.columns[0].data_type = DataType::Text;
    def.columns[1].data_type = DataType::Int64;
    let f = Fixture::with_def(roomy(), def.clone());
    let reference = RefAuthority::new(def.clone(), ts(0), 0, f.locks.clone());
    let keys = ["a\0b", "", "b", "a", "a\0", "\0", "a\0\0", "ab"];
    for (t, k) in (1u64..).zip(keys) {
        let s = reference.allocate_sequence();
        assert_eq!(f.lsm.allocate_sequence(), s);
        let r = Row::new(vec![Value::text(k), Value::Int64(t.cast_signed())]);
        commit(&[&f.lsm, &reference], &reference, ts(t), &[put(s, r)]);
        if t == 4 {
            assert!(f.lsm.freeze());
            assert!(
                f.lsm.flush_oldest(&f.manifest).unwrap(),
                "half the keys in a run"
            );
        }
    }
    let at = ts(9);
    let key = |k: &str| Key::encode(&def, &[Value::text(k)]).unwrap();
    let (id, _) = reference
        .index_get(ts(8), PK, &key("a\0"), None)
        .unwrap()
        .unwrap();
    commit(
        &[&f.lsm, &reference],
        &reference,
        at,
        &[delete(id.sequence)],
    );
    for k in keys.iter().chain(&["a\0\0\0", "c"]) {
        assert_eq!(
            f.lsm.index_get(at, PK, &key(k), None).unwrap(),
            reference.index_get(at, PK, &key(k), None).unwrap(),
            "{k:?}"
        );
    }
    let mut sorted: Vec<&str> = keys.iter().copied().filter(|k| *k != "a\0").collect();
    sorted.sort_unstable();
    let ranges = [
        KeyRange::all(),
        KeyRange::from_values(
            &def,
            Bound::Excluded(&[Value::text("a")]),
            Bound::Included(&[Value::text("a\0\0")]),
        )
        .unwrap(),
    ];
    for range in &ranges {
        let ir = range.to_index_range();
        let lsm = crate::chunked::collect_index_range(&f.lsm, at, PK, &ir).unwrap();
        assert_eq!(
            lsm,
            crate::chunked::collect_index_range(&reference, at, PK, &ir).unwrap()
        );
        let texts: Vec<Value> = lsm.iter().map(|(_, r)| r.values()[0].clone()).collect();
        let mut by_value = texts.clone();
        by_value.sort();
        assert_eq!(texts, by_value, "key order is value order");
    }
    let all =
        crate::chunked::collect_index_range(&f.lsm, at, PK, &ranges[0].to_index_range()).unwrap();
    let texts: Vec<Value> = all.iter().map(|(_, r)| r.values()[0].clone()).collect();
    assert_eq!(
        texts,
        sorted.iter().map(|k| Value::text(k)).collect::<Vec<_>>()
    );
}

/// Review 13b-8: more than `max_frozen` frozen memtables (the limit is soft): reads stay exact,
/// flushes take the oldest first and leave level 0 newest first.
#[test]
fn more_frozen_memtables_than_max_frozen_read_exactly_and_flush_oldest_first() {
    let f = Fixture::new(roomy());
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let mut t = 0;
    for round in 0..5 {
        for k in 0..3 {
            t += 1;
            let s = reference.allocate_sequence();
            f.lsm.allocate_sequence();
            commit(
                &[&f.lsm, &reference],
                &reference,
                ts(t),
                &[put(s, row(round * 3 + k, t))],
            );
        }
        assert!(f.lsm.freeze());
    }
    assert_eq!(f.lsm.status().frozen, 5);
    assert!(f.lsm.status().frozen > f.config.max_frozen);
    assert_reads_equal(&f.lsm, &reference, ts(t), 15);
    let mut flushed = Vec::new();
    while f.lsm.flush_oldest(&f.manifest).unwrap() {
        let d = f.lsm.durability.lock();
        flushed.push(d.uninstalled.last().unwrap().freeze_ts);
        drop(d);
        assert_reads_equal(&f.lsm, &reference, ts(t), 15);
    }
    assert_eq!(flushed, [ts(3), ts(6), ts(9), ts(12), ts(15)]);
    let status = f.lsm.status();
    assert_eq!(
        (status.frozen, status.row_runs[0], status.key_runs[0]),
        (0, 5, 5)
    );
    let l0: Vec<Timestamp> = f
        .lsm
        .load()
        .version
        .rows()
        .level(0)
        .iter()
        .map(|h| h.props().max_ts)
        .collect();
    assert_eq!(l0, [ts(15), ts(12), ts(9), ts(6), ts(3)]);
    // The creating checkpoint names all five, newest first.
    let ComponentEdit::Replace(TableComponent::Lsm(e)) = f.checkpoint(15) else {
        panic!("an entry-less table's checkpoint creates its entry")
    };
    assert_eq!(e.rows.levels[0].len(), 5);
    assert_eq!(f.lsm.status().uninstalled, 0);
}

/// Spec "Retained bytes" (review 13b-13): with a cap of 8, `prune` coarsens the oldest entries
/// pairwise, at most `max` merges per hold, down to `cap / 2`; every `cum_at(x)` equals the
/// exact value at the newest kept timestamp at or below `x` (an undercount of at most the
/// merged entries' bytes), and the newest entry stays exact.
#[test]
fn the_retained_log_coarsens_with_a_cap_of_8() {
    let mut log = RetainedLog::new(8);
    let mut exact = Vec::new();
    let mut cum = 0;
    for t in 1..=20u64 {
        log.push(ts(t), t);
        log.push(ts(t), 1); // one commit, two superseded versions
        cum += t + 1;
        exact.push((ts(t), cum));
    }
    assert_eq!(log.len(), 20);
    let mut holds = 0;
    loop {
        let merged = log.coarsen(3);
        assert!(merged <= 3, "at most `max` merges per hold");
        if merged == 0 && !log.coarsening() {
            break;
        }
        holds += 1;
    }
    assert!(holds > 1, "coarsening is spread over holds");
    assert!(log.len() <= 4, "{}", log.len());
    let kept: Vec<Timestamp> = log.kept().iter().map(|e| e.0).collect();
    let exact_at = |x: Timestamp| exact.iter().rev().find(|e| e.0 <= x).map_or(0, |e| e.1);
    for x in 0..=21u64 {
        let k = kept.iter().rev().find(|k| **k <= ts(x));
        let expected = k.map_or(log.popped_cum, |k| exact_at(*k));
        assert_eq!(log.cum_at(ts(x)), expected, "cum_at({x})");
        assert!(log.cum_at(ts(x)) <= exact_at(ts(x)));
    }
    assert_eq!(log.cum_at(ts(20)), cum);
    // Popping below a horizon still works after coarsening.
    assert!(!log.pop(ts(20), 100));
    assert_eq!(log.cum_at(ts(20)), cum);
    assert_eq!(log.len(), 0);

    // Through the authority: the cap applies in `prune`, outside the commit section.
    let f = Fixture::new(roomy());
    let lsm = f.lsm.with_retained_cap(8);
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let s = reference.allocate_sequence();
    lsm.allocate_sequence();
    commit(&[&lsm, &reference], &reference, ts(1), &[put(s, row(1, 1))]);
    for t in 2..=30u64 {
        commit(&[&lsm, &reference], &reference, ts(t), &[put(s, row(1, t))]);
    }
    assert_eq!(lsm.retained_len(), 29);
    assert_eq!(
        lsm.retained_bytes(ts(0), ts(30)),
        reference.retained_bytes(ts(0), ts(30))
    );
    for _ in 0..20 {
        lsm.prune(ts(0), 4);
    }
    assert!(lsm.retained_len() <= 4);
    let r = reference.retained_bytes(ts(0), ts(30));
    assert_eq!(
        lsm.retained_bytes(ts(0), ts(30)),
        r,
        "the newest entry stays exact"
    );
}

/// Agent code review of item 7 (finding L8): a coarsening hold moves at most a window's
/// entries (`2 × max`, plus an O(window) gap drain), however long the log, so a sweep is O(n);
/// mid-sweep (with the gap in place) pushes, pops and `cum_at` see exactly the kept entries.
#[test]
fn coarsening_moves_a_bounded_number_of_entries_per_hold() {
    let max = 4;
    let mut log = RetainedLog::new(1_024);
    let mut t = 0u64;
    for _ in 0..1_100 {
        t += 1;
        log.push(ts(t), t % 7 + 1);
    }
    let mut holds = 0;
    let mut horizon = 0u64;
    while holds == 0 || log.coarsening() {
        let before = log.moved;
        assert!(log.coarsen(max) <= max);
        assert!(
            log.moved - before <= 4 * 2 * max,
            "hold {holds} moved {}",
            log.moved - before
        );
        holds += 1;
        if holds % 7 == 0 {
            t += 1;
            log.push(ts(t), 3);
        }
        if holds % 11 == 0 {
            horizon += 2;
            log.pop(ts(horizon), 1);
        }
        // Readers see the kept entries (the gap skipped), in order.
        let kept = log.kept();
        assert!(kept.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1));
        assert_eq!(log.len(), kept.len());
        for x in [0, horizon, t / 3, t / 2, t - 1, t, t + 1] {
            let expected = kept
                .iter()
                .rev()
                .find(|e| e.0 <= ts(x))
                .map_or(log.popped_cum, |e| e.1);
            assert_eq!(log.cum_at(ts(x)), expected, "cum_at({x}) at hold {holds}");
        }
        assert!(holds < 10_000, "the coarsening ends");
    }
    assert!(log.len() <= 512, "{}", log.len());
    assert!(holds > 50, "spread over holds: {holds}");
}

/// Review of 13b item 5: under a stuck horizon (a pin at 0) with more updating commits per GC
/// pass than one prune step handles, `prune` reports more work until the coarsening ends, so
/// a pass (prune until `!more`) leaves at most `cap` entries; the sweep removes the smallest
/// deltas anywhere in the log, the newest entry stays exact and every other horizon is an
/// undercount.
#[test]
fn the_retained_log_stays_bounded_under_a_stuck_horizon() {
    let f = Fixture::new(roomy());
    let lsm = f.lsm.with_retained_cap(8);
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let s = reference.allocate_sequence();
    lsm.allocate_sequence();
    commit(&[&lsm, &reference], &reference, ts(1), &[put(s, row(1, 1))]);
    let mut t = 1;
    for _pass in 0..10 {
        for _ in 0..13 {
            t += 1;
            commit(&[&lsm, &reference], &reference, ts(t), &[put(s, row(1, t))]);
        }
        let mut steps = 0;
        while lsm.prune(ts(0), 2).more {
            steps += 1;
            assert!(steps < 1_000, "a pass ends");
        }
        assert!(lsm.retained_len() <= 8, "{}", lsm.retained_len());
        let exact = reference.retained_bytes(ts(0), ts(t));
        assert_eq!(
            lsm.retained_bytes(ts(0), ts(t)),
            exact,
            "the newest stays exact"
        );
        for x in 1..t {
            let (a, e) = (
                lsm.retained_bytes(ts(0), ts(x)),
                reference.retained_bytes(ts(0), ts(x)),
            );
            assert!(a <= e, "an undercount at {x}");
        }
    }
}

/// Spec "Durability methods" (review of 13b item 1, finding 1): `dirty = needs_write ||
/// frozen || uninstalled`: an empty entry-less table is dirty and gets an empty creating
/// `Replace`; a table with an entry and nothing pending is clean; frozen memtables and
/// uninstalled runs (the re-persist window, before storage starts) make it dirty.
#[test]
fn the_dirty_rule_follows_entries_frozen_and_uninstalled_runs() {
    let f = Fixture::new(roomy());
    assert!(f.lsm.needs_write());
    let ticket = f.lsm.begin_checkpoint(ts(0), 0);
    assert!(ticket.dirty, "an empty entry-less table is dirty");
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(0), &mut files).unwrap();
    let ComponentEdit::Replace(TableComponent::Lsm(e)) = &edit else {
        panic!("{edit:?}")
    };
    assert_eq!(e.rows, LsmTree::default());
    f.install(&edit);
    assert!(!f.lsm.needs_write());
    assert!(
        !f.lsm.begin_checkpoint(ts(0), 0).dirty,
        "nothing pending: clean"
    );

    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let s = reference.allocate_sequence();
    f.lsm.allocate_sequence();
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(1),
        &[put(s, row(1, 1))],
    );
    assert!(f.lsm.freeze());
    assert!(f.lsm.begin_checkpoint(ts(1), 1).dirty, "a frozen memtable");

    // A recovering authority (storage not started) installs flushes in memory only.
    let g = Fixture::new(roomy());
    g.checkpoint(0);
    g.lsm.storage.store(false, Ordering::Release);
    let reference = RefAuthority::new(def(), ts(0), 0, g.locks.clone());
    let s = reference.allocate_sequence();
    g.lsm.allocate_sequence();
    commit(
        &[&g.lsm, &reference],
        &reference,
        ts(1),
        &[put(s, row(1, 1))],
    );
    assert!(g.lsm.freeze());
    assert!(g.lsm.flush_oldest(&g.manifest).unwrap());
    assert_eq!(g.lsm.status().uninstalled, 1);
    assert!(g.lsm.active_is_empty());
    let ticket = g.lsm.begin_checkpoint(ts(1), 1);
    assert!(ticket.dirty, "uninstalled runs alone make the table dirty");
    let mut files = ComponentFiles::new(&g.manifest, &*g.vfs, None);
    let edit = g.lsm.write_checkpoint(&ticket, ts(1), &mut files).unwrap();
    let ComponentEdit::AddL0Runs { runs, ts: at, .. } = &edit else {
        panic!("{edit:?}")
    };
    let of = |k| runs.iter().filter(|(t, _)| *t == k).count();
    assert_eq!(
        (of(LsmTreeKind::Rows), of(LsmTreeKind::Index(PK)), *at),
        (1, 1, ts(1))
    );
    g.install(&edit);
    assert_eq!(g.lsm.status().uninstalled, 0);
    assert_eq!(g.reopen().get(ts(1), row_id(s)).unwrap(), Some(row(1, 1)));
}

/// Work item 9 ("Write amplification with checkpoints", rule A): after the storage starts, a
/// checkpoint leaves a small active memtable of a table with an entry active and carries the
/// entry unchanged (the WAL keeps the memtable); frozen memtables at or below `C` are still
/// flushed with their own installs; the memtable is frozen at the WAL bound, for an entry-less
/// table and before the storage starts.
#[test]
fn checkpoints_keep_small_memtables_in_the_wal() {
    let f = Fixture::new(roomy());
    let wal = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    f.env.wal.set(wal.clone()).unwrap();
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let put_at = |t: u64, k: i64| {
        let s = reference.allocate_sequence();
        f.lsm.allocate_sequence();
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(t),
            &[put(s, row(k, t))],
        );
        s
    };
    // An entry-less table freezes its memtable at the creating checkpoint.
    let s1 = put_at(1, 1);
    let ticket = f.lsm.begin_checkpoint(ts(1), 1);
    assert!(ticket.dirty && !ticket.keeps_wal, "{ticket:?}");
    assert_eq!(f.lsm.status().frozen, 1);
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(1), &mut files).unwrap();
    f.install(&edit);
    assert_eq!(f.entry().unwrap().replay_from, ts(1));

    // A small active memtable stays active: the ticket is clean and keeps the WAL.
    let s2 = put_at(2, 2);
    let ticket = f.lsm.begin_checkpoint(ts(2), 2);
    assert!(!ticket.dirty && ticket.keeps_wal, "{ticket:?}");
    assert_eq!(f.lsm.status().frozen, 0);
    assert!(!f.lsm.active_is_empty());
    f.checkpoint(2);
    assert_eq!(
        f.entry().unwrap().replay_from,
        ts(1),
        "not raised past the memtable"
    );
    assert_eq!(f.reopen().get(ts(1), row_id(s1)).unwrap(), Some(row(1, 1)));

    // A frozen memtable (the WAL-retention or budget rule) is flushed with its own install;
    // the active one stays.
    assert!(f.lsm.freeze());
    let s3 = put_at(3, 3);
    let ticket = f.lsm.begin_checkpoint(ts(3), 3);
    assert!(ticket.dirty && ticket.keeps_wal, "{ticket:?}");
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(3), &mut files).unwrap();
    assert_eq!(
        edit,
        ComponentEdit::RaiseReplayFrom {
            ts: Timestamp::ZERO,
            next_sequence: 0
        }
    );
    f.install(&edit);
    assert_eq!(
        f.entry().unwrap().replay_from,
        ts(2),
        "the flushed freeze point"
    );
    let reopened = f.reopen();
    assert_eq!(reopened.get(ts(2), row_id(s2)).unwrap(), Some(row(2, 2)));
    assert_eq!(
        reopened.get(ts(2), row_id(s3)).unwrap(),
        None,
        "in the WAL only"
    );

    // At half of `checkpoint_wal_bytes` of WAL behind, the checkpoint freezes and raises.
    wal.fetch_add(f.config.checkpoint_wal_bytes / 2, Ordering::Relaxed);
    let ticket = f.lsm.begin_checkpoint(ts(3), 3);
    assert!(ticket.dirty && !ticket.keeps_wal, "{ticket:?}");
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(3), &mut files).unwrap();
    f.install(&edit);
    assert_eq!(f.entry().unwrap().replay_from, ts(3));
    assert!(f.lsm.active_is_empty() && f.lsm.status().frozen == 0);
    assert_eq!(f.reopen().get(ts(3), row_id(s3)).unwrap(), Some(row(3, 3)));

    // Below the bound again, but before the storage starts (recovery's re-persist): frozen.
    let s4 = put_at(4, 4);
    f.lsm.storage.store(false, Ordering::Release);
    let ticket = f.lsm.begin_checkpoint(ts(4), 4);
    assert!(!ticket.keeps_wal, "{ticket:?}");
    assert_eq!(f.lsm.status().frozen, 1);
    f.lsm.storage.store(true, Ordering::Release);
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(4), &mut files).unwrap();
    f.install(&edit);
    assert_eq!(f.entry().unwrap().replay_from, ts(4));
    assert_eq!(f.reopen().get(ts(4), row_id(s4)).unwrap(), Some(row(4, 4)));
}

/// Work item 9: a flush install of a held table between the capture and the install (the
/// storage task) moves the entry; the checkpoint's no-op edit keeps the newer entry. The WAL
/// bound is measured from where `replay_from` stands: a memtable whose first entry comes late
/// after a checkpoint is frozen once the table holds back half the bound, however young the
/// memtable.
#[test]
fn held_tickets_keep_newer_flush_installs_and_measure_from_replay_from() {
    let f = Fixture::new(roomy());
    let wal = Arc::new(std::sync::atomic::AtomicU64::new(0));
    f.env.wal.set(wal.clone()).unwrap();
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let put_at = |t: u64, k: i64| {
        let s = reference.allocate_sequence();
        f.lsm.allocate_sequence();
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(t),
            &[put(s, row(k, t))],
        );
        s
    };
    f.checkpoint(0); // the creating entry at 0, WAL position 0
    let s1 = put_at(1, 1);
    let ticket = f.lsm.begin_checkpoint(ts(1), 1);
    assert!(ticket.keeps_wal && !ticket.dirty);
    // The storage task flushes the table before the checkpoint installs.
    assert!(f.lsm.freeze());
    assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    assert_eq!(f.entry().unwrap().replay_from, ts(1));
    f.install(&ComponentEdit::RaiseReplayFrom {
        ts: Timestamp::ZERO,
        next_sequence: 0,
    });
    {
        let m = lock_manifest(&f.manifest);
        f.lsm.installed(&m.current().tables[&f.lsm.def.id]);
    }
    assert_eq!(
        f.entry().unwrap().replay_from,
        ts(1),
        "the newer entry kept"
    );
    assert_eq!(f.reopen().get(ts(1), row_id(s1)).unwrap(), Some(row(1, 1)));

    // The table's WAL position is the flush's freeze point (0). Much later in the WAL, a
    // first write: young, but the table holds back the WAL from its `replay_from`.
    wal.store(f.config.checkpoint_wal_bytes / 2, Ordering::Relaxed);
    put_at(2, 2);
    let ticket = f.lsm.begin_checkpoint(ts(2), 2);
    assert!(!ticket.keeps_wal && ticket.dirty, "{ticket:?}");
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(2), &mut files).unwrap();
    f.install(&edit);
    assert_eq!(f.entry().unwrap().replay_from, ts(2));
    // Now the position is the capture's: a write right after is held again.
    put_at(3, 3);
    assert!(f.lsm.begin_checkpoint(ts(3), 3).keeps_wal);
}

/// Per-tree level-0 push-down rules (docs/internals/storage-and-wal.md): a tombstone-heavy flushed key-tree run over an
/// L1 is not pushed
/// down while the key tree has write traffic (an insert in the active memtable, so a key-tree
/// flush is coming), and leaves with that flush's run by the byte rule; an update-only memtable
/// is row-tree traffic only and does not hold the key tree's idle push-down back (it gets no
/// flush of its own, so `checkpoint_wal_bytes` of WAL later the key tree is idle).
#[test]
fn no_level_zero_push_down_while_the_tree_has_traffic() {
    let f = Fixture::new(roomy());
    // The WAL append counter, driven by the test.
    let wal = Arc::new(std::sync::atomic::AtomicU64::new(0));
    assert!(f.env.wal.set(wal.clone()).is_ok());
    let quiet = || wal.fetch_add(1 << 30, std::sync::atomic::Ordering::Relaxed);
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    f.checkpoint(0);
    let mut seqs = Vec::new();
    let mut t = 0;
    let mut commit_one = |m: RowMutation| {
        t += 1;
        commit(&[&f.lsm, &reference], &reference, ts(t), &[m]);
        t
    };
    let mut new_seq = |seqs: &mut Vec<u64>| {
        let s = reference.allocate_sequence();
        f.lsm.allocate_sequence();
        seqs.push(s);
        s
    };
    let tombstone_heavy_l0 = |seqs: &mut Vec<u64>,
                              new_seq: &mut dyn FnMut(&mut Vec<u64>) -> u64,
                              commit_one: &mut dyn FnMut(RowMutation) -> u64,
                              base: i64| {
        for half in [0..5, 5..10] {
            for k in half {
                let s = new_seq(seqs);
                commit_one(put(s, row(base + k, 1)));
            }
            assert!(f.lsm.freeze());
            assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
        }
        assert!(
            f.lsm.compact(Tree::Index(PK), &f.manifest).unwrap(),
            "into L1"
        );
        assert!(f.lsm.status().key_runs[1] >= 1);
        let n = seqs.len();
        for &s in &seqs[n - 10..n - 6] {
            commit_one(delete(s));
        }
        assert!(f.lsm.freeze());
        assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    };
    // Key-tree traffic: an insert in the active memtable.
    tombstone_heavy_l0(&mut seqs, &mut new_seq, &mut commit_one, 0);
    let s = new_seq(&mut seqs);
    let now = commit_one(put(s, row(100, 1)));
    while f.lsm.prune(ts(now), 8).more {}
    assert_eq!(
        f.lsm.status().key_runs[0],
        1,
        "one tombstone-heavy level-0 run"
    );
    assert!(
        !f.lsm.compact(Tree::Index(PK), &f.manifest).unwrap(),
        "no push-down under key-tree traffic"
    );
    assert_eq!(f.lsm.status().key_runs[0], 1);
    assert!(f.lsm.freeze());
    assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    assert_eq!(
        f.lsm.status().key_runs[0],
        2,
        "the insert flushed a key run"
    );
    // Two level-0 runs (`l0_trigger` under tiny settings) over a small level 1: the byte
    // rule's L0 → L1 merge takes the tombstones down with the insert's run.
    assert!(
        f.lsm.compact(Tree::Index(PK), &f.manifest).unwrap(),
        "merged into level 1 by the byte rule"
    );
    assert_eq!(f.lsm.status().key_runs[0], 0);
    // Row-tree traffic only: an update in the active memtable.
    tombstone_heavy_l0(&mut seqs, &mut new_seq, &mut commit_one, 200);
    let now = commit_one(put(seqs[5], row(5, 2)));
    while f.lsm.prune(ts(now), 8).more {}
    assert_eq!(f.lsm.status().key_runs[0], 1);
    quiet();
    // Other compactions of the key tree (its deeper levels) may come first.
    for _ in 0..8 {
        if f.lsm.status().key_runs[0] == 0 || !f.lsm.compact(Tree::Index(PK), &f.manifest).unwrap()
        {
            break;
        }
    }
    assert_eq!(
        f.lsm.status().key_runs[0],
        0,
        "update-only traffic does not hold the key tree's push-down back"
    );
    assert_reads_equal(&f.lsm, &reference, ts(now), seqs.len() as u64);
}

/// The lost-run scenario (review of 13b item 1, finding 1; item 5 acceptance) through the
/// hooks: an entry-less table, a capture at `C`, an in-memory flush of R2 frozen at `f2 > C`
/// between the capture and the install, the creating `Replace` at `C` (cannot name R2); a
/// later checkpoint at `C2 > f2` with the table otherwise clean must be dirty and return
/// `AddL0Runs { [R2], ts: C2 }`, so the manifest names R2 and an authority opened from it
/// alone (no WAL) reads R2's rows. (End to end with WAL truncation and a crash:
/// `tests/lsm.rs`.)
#[test]
fn the_lost_run_scenario() {
    let f = Fixture::new(roomy());
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    let seq = || {
        f.lsm.allocate_sequence();
        reference.allocate_sequence()
    };
    let (a, b) = (seq(), seq());
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(1),
        &[put(a, row(1, 1))],
    );
    // Capture at C = 1 (freezes R1's memtable).
    let ticket = f.lsm.begin_checkpoint(ts(1), 1);
    assert!(ticket.dirty);
    // Between capture and install: a commit, a freeze at f2 = 2, both memtables flushed in
    // memory (no entry yet).
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(2),
        &[put(b, row(2, 2))],
    );
    assert!(f.lsm.freeze());
    assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    assert_eq!(f.lsm.status().uninstalled, 2);
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(1), &mut files).unwrap();
    let ComponentEdit::Replace(TableComponent::Lsm(e)) = &edit else {
        panic!("{edit:?}")
    };
    assert_eq!(
        e.rows.levels[0].len(),
        1,
        "R2 (f2 > C) cannot be named at C"
    );
    f.install(&edit);
    assert_eq!(f.lsm.status().uninstalled, 1);
    // A later commit of another table only (no apply here, docs/internals/storage-and-wal.md); the table is
    // otherwise clean at C2 = 3.
    assert!(f.lsm.active_is_empty() && f.lsm.status().frozen == 0);
    let ticket = f.lsm.begin_checkpoint(ts(3), 2);
    assert!(ticket.dirty, "uninstalled runs make the ticket dirty");
    let mut files = ComponentFiles::new(&f.manifest, &*f.vfs, None);
    let edit = f.lsm.write_checkpoint(&ticket, ts(3), &mut files).unwrap();
    let ComponentEdit::AddL0Runs { runs, ts: at, .. } = &edit else {
        panic!("{edit:?}")
    };
    let rows = runs.iter().filter(|(t, _)| *t == LsmTreeKind::Rows).count();
    assert_eq!((rows, *at), (1, ts(3)));
    f.install(&edit);
    let entry = f.entry().unwrap();
    assert_eq!(entry.replay_from, ts(3));
    assert_eq!(entry.rows.levels[0].len(), 2);
    // Recovery from the manifest alone reads R2's row.
    let reopened = f.reopen();
    assert_eq!(reopened.get(ts(3), row_id(b)).unwrap(), Some(row(2, 2)));
    assert_eq!(reopened.get(ts(3), row_id(a)).unwrap(), Some(row(1, 1)));
}

/// The configuration's derived sizes (spec "Memory budget").
#[test]
fn the_configuration_derives_its_sizes() {
    let c = LsmConfig::standard();
    assert_eq!(c.write_buffer_bytes(), 48 << 20);
    assert_eq!(c.memtable_bytes(), 12 << 20);
    assert_eq!(
        c.cache_bytes(),
        rizzdb_core::default_cache_ceiling(256 << 20)
    );
    let small = LsmConfig {
        memory_budget: 64 << 20,
        ..LsmConfig::standard()
    };
    assert_eq!(small.memtable_bytes(), 3 << 20);
    // `RIZZDB_LSM_TINY=1` makes `default()` tiny (exit criterion 10's CI job).
    assert_eq!(
        LsmConfig::default(),
        if crate::lsm_tiny() {
            LsmConfig::tiny()
        } else {
            LsmConfig::standard()
        }
    );
    assert_eq!(LsmConfig::tiny().memtable_bytes(), 4 << 10);
    assert_eq!(tiny().memtable_bytes(), 2_048);
}

/// Review 13b-2.5 (test plan, "Compaction mutex"): a task's step and a helper's steps on one
/// tree continue the same compaction (the shared per-tree state), never start a second one;
/// a task step while another holder has the mutex does nothing. Flush steps are shared the
/// same way (review 13b-10): a helper continues the task's in-progress flush.
#[test]
fn task_and_helper_steps_continue_one_flush_and_one_compaction() {
    let f = Fixture::new(roomy());
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    f.checkpoint(0); // an entry
    let mut t = 0;
    let mut seqs = Vec::new();
    for round in 0..2u64 {
        for k in 0..700i64 {
            t += 1;
            let m = if round == 0 {
                let s = reference.allocate_sequence();
                f.lsm.allocate_sequence();
                seqs.push(s);
                put(s, row(k, round))
            } else {
                put(seqs[usize::try_from(k).unwrap()], row(k, round))
            };
            commit(&[&f.lsm, &reference], &reference, ts(t), &[m]);
        }
        assert!(f.lsm.freeze());
        // A task step reports `Busy` when another holder runs the flush.
        let held = f.lsm.flush.lock();
        assert_eq!(
            f.lsm.flush_step(&f.manifest, true).unwrap(),
            FlushStep::Busy
        );
        drop(held);
        // The task starts the flush; the helper (blocking, no backoff) finishes it.
        assert_eq!(
            f.lsm.flush_step(&f.manifest, true).unwrap(),
            FlushStep::Stepped
        );
        let mut steps = 1;
        while f.lsm.flush_step(&f.manifest, false).unwrap() != FlushStep::Installed {
            steps += 1;
        }
        assert!(steps > 2, "a flush of 700 entries takes several steps");
    }
    assert_eq!(f.lsm.status().flushes, 2);
    assert_eq!(f.lsm.status().row_runs[0], 2);
    // The task picks and starts the level-0 merge; the helper continues it to its install.
    assert_eq!(
        f.lsm.compact_step(Tree::Rows, &f.manifest, true).unwrap(),
        CompactStep::Stepped
    );
    let slot = f.lsm.compaction_state(Tree::Rows);
    let held = slot.lock();
    assert_eq!(
        f.lsm.compact_step(Tree::Rows, &f.manifest, true).unwrap(),
        CompactStep::Busy,
        "a task step skips while another holder has the mutex and reports Busy"
    );
    drop(held);
    let mut steps = 1;
    loop {
        match f.lsm.compact_step(Tree::Rows, &f.manifest, false).unwrap() {
            CompactStep::Stepped => steps += 1,
            CompactStep::Finished(installed) => {
                assert!(installed);
                break;
            }
            CompactStep::Nothing | CompactStep::Busy => panic!("the compaction was lost"),
        }
    }
    assert!(steps > 2, "{steps}");
    let status = f.lsm.status();
    assert_eq!((status.compactions, status.row_runs[0]), (1, 0));
    assert_reads_equal(&f.lsm, &reference, ts(t), 700);
}

/// Columnar scan zone-map shadowing: a block whose zone map excludes the filter still takes
/// part in the merge. Row 0's old version `"zz"` (matches `v ≥ "m"`) is in an older run; its
/// newer version `"a"` is in a newer run whose only block the zone excludes. The scan returns
/// nothing at the newer snapshot and the old row at the older one (must-fail: skipping the
/// excluded block would return `"zz"` at both).
#[test]
fn a_zone_excluded_block_still_hides_older_versions() {
    use std::ops::Bound;
    let f = Fixture::with_def(
        tiny(),
        TableDef {
            storage: TableStorage::Column,
            ..def()
        },
    );
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone()).with_batch(3);
    let s = f.lsm.allocate_sequence();
    reference.allocate_sequence();
    let text = |v: &str| Row::new(vec![Value::Int64(0), Value::text(v)]);
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(1),
        &[put(s, text("zz"))],
    );
    f.lsm.freeze();
    while f.lsm.flush_oldest(&f.manifest).unwrap() {}
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(2),
        &[put(s, text("a"))],
    );
    f.lsm.freeze();
    while f.lsm.flush_oldest(&f.manifest).unwrap() {}
    assert_eq!(f.lsm.status().row_runs[0], 2, "two level-0 row runs");
    let filter = rizzdb_core::ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Included(Value::text("m")),
        upper: Bound::Unbounded,
    };
    let before = f.env.counters.column_values_skipped.load(Ordering::Relaxed);
    assert!(
        column_scan_rows(
            &f.lsm,
            ts(2),
            &[ColumnId::new(1)],
            std::slice::from_ref(&filter),
            10
        )
        .is_empty()
    );
    assert!(
        f.env.counters.column_values_skipped.load(Ordering::Relaxed) > before,
        "the newer run's block was skipped by its zone"
    );
    assert_eq!(
        column_scan_rows(
            &f.lsm,
            ts(1),
            &[ColumnId::new(1)],
            std::slice::from_ref(&filter),
            10
        ),
        vec![(row_id(s), vec![Value::text("zz")])]
    );
    assert_column_scans_equal(&f.lsm, &reference, ts(2));
}

/// Review of 8, 7b, 9 (M1): a backfill install that comes after its index was dropped (the
/// build raced the drop) installs nothing and does not re-attach the tree: `UnknownIndex`,
/// the runs retired, no index tree in the version, the entry still listing the tree only
/// until its next edit.
#[test]
fn a_backfill_install_after_the_drop_installs_nothing() {
    let f = Fixture::new(roomy());
    let index = rizzdb_core::IndexDef {
        id: rizzdb_core::IndexId::new(1),
        name: "i".to_owned(),
        table: f.def.id,
        kind: rizzdb_core::IndexKind::ordered_plain(
            vec![rizzdb_core::ColumnId::new(1)],
            vec![false],
            false,
        ),
    };
    f.lsm.index_added(&index, &f.def, ts(0)).unwrap();
    f.checkpoint(0); // the entry lists the tree (Building), `replay_from` 0 = `T0`
    let mut files = Vec::new();
    let mut entries = vec![Ok((
        Box::<[u8]>::from(&[0x01, 0x80, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0][..]),
        0u64,
    ))]
    .into_iter();
    let runs = f
        .lsm
        .backfill_write(index.id, ts(0), &mut entries, true, &f.manifest, &mut files)
        .unwrap();
    assert_eq!(runs.len(), 1);
    f.lsm.index_dropped(index.id, ts(2));
    let err = f
        .lsm
        .install_backfill(index.id, ts(0), &runs, &f.manifest)
        .unwrap_err();
    assert!(matches!(err, Error::UnknownIndex { .. }), "{err:?}");
    assert_eq!(f.lsm.status().index_trees, 0);
    assert!(!f.lsm.index_complete(index.id));
    f.lsm.set_index_complete(index.id);
    assert!(
        !f.lsm.index_complete(index.id),
        "L2: no flag for a dropped index"
    );
    assert!(f.entry().unwrap().index_state(index.id).is_some());
    f.checkpoint(0);
    assert!(
        f.entry().unwrap().index_state(index.id).is_none(),
        "the next edit drops the tree"
    );
}

/// Deterministic regression test: if an ordered index is dropped after a compaction finishes
/// writing its output run(s) and right before `install_compaction`, the install path must retire
/// the allocated output files and disarm `Compaction`'s `DropBomb` rather than panicking.
#[test]
fn install_compaction_on_dropped_index_retires_files_and_disarms_drop_bomb() {
    let f = Fixture::new(tiny());
    let index = rizzdb_core::IndexDef {
        id: rizzdb_core::IndexId::new(1),
        name: "i".to_owned(),
        table: f.def.id,
        kind: rizzdb_core::IndexKind::ordered_plain(
            vec![rizzdb_core::ColumnId::new(1)],
            vec![false],
            false,
        ),
    };
    let tree = Tree::Index(index.id);
    f.lsm.index_added(&index, &f.def, ts(0)).unwrap();
    f.lsm.index_backfilled(index.id);
    f.lsm.set_index_complete(index.id);
    f.checkpoint(0);

    // Flush enough separate L0 runs into the ordered index tree to trigger a non-trivial merge
    // compaction (allocating at least one new output file so `Compaction`'s `DropBomb` is armed).
    for batch in 0..6u64 {
        for j in 0..4u64 {
            let t = batch * 4 + j + 1;
            let s = f.lsm.allocate_sequence();
            let r = row(i64::try_from(t).unwrap(), t);
            let m = put(s, r);
            let mut key = Vec::with_capacity(16);
            key.extend_from_slice(&j.to_be_bytes());
            key.extend_from_slice(&s.to_be_bytes());
            f.lsm.apply(
                ts(t),
                &[Applied {
                    mutation: &m,
                    row: crate::authority::put_row(&m),
                    prev: None,
                    index: &[crate::authority::IndexDelta {
                        index: index.id,
                        old: None,
                        new: Some(Key::from_bytes(&key)),
                    }],
                }],
            );
        }
        f.lsm.freeze();
        f.lsm.flush_oldest(&f.manifest).unwrap();
    }

    // Plan and step the compaction all the way to `is_done() == true` while the index still exists,
    // then drop the index right before calling `install_compaction`.
    let slot = f.lsm.compaction_state(tree);
    let _guard = slot.lock();
    let levels = f
        .lsm
        .load()
        .version
        .get(tree)
        .expect("ordered index tree present")
        .clone();
    let plan = rizzdb_lsm::Picker::level0(&levels, ts(24)).expect("L0 compaction plan");
    let mut job = rizzdb_lsm::Compaction::new(plan, &f.lsm.config.compaction());
    while !job.is_done() {
        job.step(&*f.env.vfs, &mut || LsmAuthority::allocate(&f.manifest))
            .unwrap();
    }
    let allocated = job.files().to_vec();
    assert!(
        !allocated.is_empty(),
        "merge compaction must allocate output run files so Compaction DropBomb is armed"
    );

    // Simulate `DROP INDEX` committing before `install_compaction` checks live index trees.
    f.lsm.index_dropped(index.id, ts(25));
    let installed = f.lsm.install_compaction(tree, &f.manifest, job).unwrap();
    assert!(!installed, "dropped index compaction must not install");
    drop(_guard);

    // Every allocated output file must have been queued for retirement and cleaned up.
    f.manifest.lock().cleanup();
    for id in allocated {
        let name = rizzdb_log::files::file_name(id, rizzdb_log::files::FileKind::Run);
        assert!(
            !f.vfs.exists(&name).unwrap(),
            "retired output run {name} must be removed on cleanup"
        );
    }
}

/// Unit-level differential & column-scan oracle tests selected structurally by
/// `[profile.differentials]` (`test(/::diff::/)`).
#[path = "."]
mod diff {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 24,
            ..rizzdb_seed::proptest_config()
        })]

        /// Authority equivalence against the reference authority through test hooks.
        #[test]
        fn slow_lsm_authority_equals_the_reference(seed in any::<u64>()) {
            run_equivalence(seed, 100);
        }

        /// Authority equivalence with column-format row runs.
        #[test]
        fn slow_column_authority_equals_the_reference(seed in any::<u64>()) {
            run_equivalence_on(seed, 100, TableStorage::Column);
        }
    }

    /// A seeded long run in which compactions do happen (the proptest's runs may be too short).
    #[test]
    fn slow_a_long_history_compacts_and_stays_equal() {
        let mut compactions = 0;
        for seed in 0..2 {
            compactions += run_equivalence(seed, 300)
                .get("compaction")
                .copied()
                .unwrap_or(0);
        }
        assert!(compactions > 0, "the long runs compact");
        // Compactions occur at these settings: drive one deterministically.
        let f = Fixture::new(tiny());
        let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
        f.checkpoint(0); // the creating entry
        for t in 1..=40u64 {
            let s = reference.allocate_sequence();
            f.lsm.allocate_sequence();
            commit(
                &[&f.lsm, &reference],
                &reference,
                ts(t),
                &[put(s, row(i64::try_from(t).unwrap(), t))],
            );
            if t % 10 == 0 {
                f.lsm.freeze();
                f.lsm.flush_oldest(&f.manifest).unwrap();
            }
        }
        assert!(f.lsm.compact(Tree::Rows, &f.manifest).unwrap());
        assert_eq!(f.lsm.status().compactions, 1);
        assert_reads_equal(&f.lsm, &reference, ts(40), 41);
        // The compaction's install edited the durable entry: the inputs are gone from level 0.
        let entry = f.entry().unwrap();
        assert!(entry.rows.levels.len() > 1);
    }

    #[test]
    fn maintenance_consumer_guard_scales_cluster_bytes_and_releases() {
        let mut cfg = tiny();
        cfg.memory_budget = 16 << 20; // MaintenanceRecovery share = 1 MiB
        cfg.cluster_bytes = 2 << 20;
        let f = Fixture::new(cfg);
        let mm = &f.env.memory;
        assert_eq!(
            mm.share(rizzdb_core::MemoryClass::MaintenanceRecovery),
            1 << 20
        );
        assert_eq!(
            mm.active_consumers(rizzdb_core::MemoryClass::MaintenanceRecovery),
            0
        );
        assert_eq!(f.lsm.effective_cluster_bytes(), 1 << 20);

        let c1 = mm.register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        assert_eq!(f.lsm.effective_cluster_bytes(), 1 << 20);
        let c2 = mm.register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        assert_eq!(f.lsm.effective_cluster_bytes(), 512 << 10);
        let c3 = mm.register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let c4 = mm.register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        assert_eq!(f.lsm.effective_cluster_bytes(), 256 << 10);
        drop((c1, c2, c3, c4));
        assert_eq!(
            mm.active_consumers(rizzdb_core::MemoryClass::MaintenanceRecovery),
            0
        );
        assert_eq!(f.lsm.effective_cluster_bytes(), 1 << 20);
    }

    #[test]
    fn column_cluster_headroom_preserves_maintenance_recovery_budget() {
        let mut cfg = tiny();
        cfg.memory_budget = 256 << 20; // MaintenanceRecovery share = 16 MiB
        cfg.cluster_bytes = 8 << 20;
        let f = Fixture::new(cfg);
        let mm = &f.env.memory;
        let share = mm.share(rizzdb_core::MemoryClass::MaintenanceRecovery);
        assert_eq!(share, 16 << 20);

        // Simulate a concurrent 8 MiB column flush holding half the share: a second 8 MiB
        // flush must shrink to leave 512 KiB headroom instead of draining the class to 0 B.
        let _held = mm
            .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, 8 << 20)
            .expect("first 8 MiB cluster fits");
        let shrunk = f
            .lsm
            .shrink_column_cluster_for_headroom(8 << 20, 16 << 10, 0);
        assert_eq!(shrunk, (8 << 20) - (512 << 10));
        let _second = mm
            .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, shrunk as u64)
            .expect("second shrunk cluster fits");
        assert_eq!(
            mm.remaining(rizzdb_core::MemoryClass::MaintenanceRecovery),
            512 << 10
        );
    }

    /// Columnar scan tests over run format 2 (`colscan_tests.rs`).
    #[path = "colscan_tests.rs"]
    mod colscan_tests;
}

#[test]
fn lsm_index_chunk_row_cache_hit_preserves_commit_ts() {
    for storage in [TableStorage::Lsm, TableStorage::Column] {
        let mut d = def();
        d.storage = storage;
        let mut cfg = roomy();
        cfg.row_cache_bytes = 64 << 10;
        let f = Fixture::with_def(cfg, d.clone());
        let reference = RefAuthority::new(d.clone(), ts(0), 0, f.locks.clone());

        let s1 = reference.allocate_sequence();
        assert_eq!(f.lsm.allocate_sequence(), s1);
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(2),
            &[put(s1, row(10, 1))],
        );

        let s2 = reference.allocate_sequence();
        assert_eq!(f.lsm.allocate_sequence(), s2);
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(5),
            &[put(s2, row(20, 2))],
        );

        // Flush so rows live in runs (and are eligible for RowCache population).
        f.lsm.freeze();
        f.lsm.flush_oldest(&f.manifest).unwrap();

        // Warm RowCache for BOTH rows: row 10 via unprojected index_get, row 20 via projected
        // index_get(..., Some(&[0, 1])) — verifying both fill paths and the 100%-hit fast path.
        let k10 = d.key_of(&row(10, 1)).unwrap();
        let k20 = d.key_of(&row(20, 2)).unwrap();
        assert_eq!(
            f.lsm.index_get(ts(5), PK, &k10, None).unwrap(),
            reference.index_get(ts(5), PK, &k10, None).unwrap()
        );
        assert_eq!(
            f.lsm.index_get(ts(5), PK, &k20, Some(&[0, 1])).unwrap(),
            reference.index_get(ts(5), PK, &k20, Some(&[0, 1])).unwrap()
        );

        // index_range with Projection::Rows at ts(5) must preserve commit_ts = ts(2) & ts(5).
        let read_all = |auth: &dyn TableReader, at: Timestamp| {
            let full = KeyRange::all();
            let mut cur = auth
                .index_range(at, PK, &full, Projection::Rows, None)
                .unwrap();
            let mut out = Vec::new();
            loop {
                let ch = cur.next_chunk(16).unwrap();
                if let crate::table::Fetched::Rows(c) = ch.fetched {
                    out.extend(c);
                }
                if !ch.more {
                    break;
                }
            }
            out
        };
        let lsm_rows = read_all(&f.lsm, ts(5));
        let ref_rows = read_all(&reference, ts(5));
        assert_eq!(lsm_rows, ref_rows, "storage={storage:?}");
        assert_eq!(lsm_rows[0].1, ts(2), "row 10 must keep commit_ts=2");
        assert_eq!(lsm_rows[1].1, ts(5), "row 20 must keep commit_ts=5");

        // Update cached row 10 at ts(6): RowCache update_if_present must advance commit_ts.
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(6),
            &[put(s1, row(10, 9))],
        );
        let lsm_after = read_all(&f.lsm, ts(6));
        let ref_after = read_all(&reference, ts(6));
        assert_eq!(lsm_after, ref_after, "storage={storage:?} after update");
        assert_eq!(lsm_after[0].1, ts(6), "row 10 commit_ts must update to 6");
        assert_eq!(lsm_after[1].1, ts(5), "row 20 commit_ts must remain 5");
    }
}

#[test]
fn filtered_row_scan_type_mismatch_and_dropped_column_parity() {
    use rizzdb_core::ValueRange;
    use std::ops::Bound;

    for storage in [TableStorage::Lsm, TableStorage::Column] {
        let mut d = TableDef {
            id: TableId::new(3),
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "drop_me".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
                ColumnDef {
                    name: "score".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(PK),
            storage,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        d.evolution.dropped.insert(ColumnId::new(1), ts(1));

        let f = Fixture::with_def(roomy(), d.clone());
        let reference = RefAuthority::new(d.clone(), ts(0), 0, f.locks.clone());
        let s1 = reference.allocate_sequence();
        assert_eq!(f.lsm.allocate_sequence(), s1);
        let r1 = Row::new(vec![Value::Int64(1), Value::Null, Value::Int64(42)]);
        commit(&[&f.lsm, &reference], &reference, ts(1), &[put(s1, r1)]);

        // 1. Direct TypeMismatch on live Int64 column.
        let bad_live = [ValueRange {
            column: ColumnId::new(2),
            lower: Bound::Included(Value::text("not_an_int")),
            upper: Bound::Unbounded,
        }];
        for (label, auth) in [
            ("lsm", &f.lsm as &dyn TableReader),
            ("ref", &reference as &dyn TableReader),
        ] {
            let err = auth
                .scan(
                    ts(1),
                    ScanRequest {
                        projection: Projection::FilteredRows { def: &d },
                        filter: &bad_live,
                        ..ScanRequest::rows(crate::RowIdRange::all())
                    },
                )
                .err()
                .unwrap_or_else(|| panic!("{label} ({storage:?}): expected TypeMismatch"));
            assert!(
                matches!(err, rizzdb_core::Error::TypeMismatch { .. }),
                "{label} ({storage:?}): got {err:?}"
            );
        }

        // 2. Dropped-column filter first, followed by TypeMismatch on live column:
        // must validate all filters before short-circuiting on the dropped column.
        let dropped_then_bad = [
            ValueRange {
                column: ColumnId::new(1),
                lower: Bound::Included(Value::Int64(0)),
                upper: Bound::Included(Value::Int64(10)),
            },
            ValueRange {
                column: ColumnId::new(2),
                lower: Bound::Included(Value::text("wrong")),
                upper: Bound::Unbounded,
            },
        ];
        for (label, auth) in [
            ("lsm", &f.lsm as &dyn TableReader),
            ("ref", &reference as &dyn TableReader),
        ] {
            let err = auth
                .scan(
                    ts(1),
                    ScanRequest {
                        projection: Projection::FilteredRows { def: &d },
                        filter: &dropped_then_bad,
                        ..ScanRequest::rows(crate::RowIdRange::all())
                    },
                )
                .err()
                .unwrap_or_else(|| {
                    panic!("{label} ({storage:?}): expected TypeMismatch after dropped filter")
                });
            assert!(
                matches!(err, rizzdb_core::Error::TypeMismatch { .. }),
                "{label} ({storage:?}): got {err:?}"
            );
        }

        // 3. Valid dropped-column filter (non-null range excludes NULL default -> empty).
        let dropped_only = [ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::Int64(0)),
            upper: Bound::Included(Value::Int64(10)),
        }];
        for (label, auth) in [
            ("lsm", &f.lsm as &dyn TableReader),
            ("ref", &reference as &dyn TableReader),
        ] {
            let mut cur = auth
                .scan(
                    ts(1),
                    ScanRequest {
                        projection: Projection::FilteredRows { def: &d },
                        filter: &dropped_only,
                        ..ScanRequest::rows(crate::RowIdRange::all())
                    },
                )
                .unwrap();
            let chunk = cur.next_chunk(16).unwrap();
            let crate::table::Fetched::Rows(rows) = chunk.fetched else {
                panic!("{label}: expected Fetched::Rows");
            };
            assert!(
                rows.is_empty(),
                "{label} ({storage:?}): dropped column NULL must not match [0, 10]"
            );
        }
    }
}

#[test]
fn ref_authority_apply_allows_same_ts_multi_batch_replay() {
    let d = def();
    let f = Fixture::with_def(roomy(), d.clone());
    let reference = RefAuthority::new(d.clone(), ts(0), 0, f.locks.clone());

    let s1 = reference.allocate_sequence();
    assert_eq!(f.lsm.allocate_sequence(), s1);
    let s2 = reference.allocate_sequence();
    assert_eq!(f.lsm.allocate_sequence(), s2);

    let r1 = row(1, 1);
    let r2 = row(2, 2);

    // Apply two chunks at the same commit_ts (chunked WAL replay contract).
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(7),
        &[put(s1, r1.clone())],
    );
    commit(
        &[&f.lsm, &reference],
        &reference,
        ts(7),
        &[put(s2, r2.clone())],
    );
    assert_eq!(f.lsm.applied_through(), ts(7));
    assert_eq!(reference.applied_through(), ts(7));
    assert_eq!(f.lsm.get(ts(7), RowId::new(s1)).unwrap(), Some(r1.clone()));
    assert_eq!(
        reference.get(ts(7), RowId::new(s1)).unwrap(),
        Some(r1.clone())
    );
    assert_eq!(f.lsm.get(ts(7), RowId::new(s2)).unwrap(), Some(r2.clone()));
    assert_eq!(
        reference.get(ts(7), RowId::new(s2)).unwrap(),
        Some(r2.clone())
    );
}

#[test]
fn table_reader_index_range_unknown_index_and_empty_range_parity() {
    let missing_ix = IndexId::new(99);
    let empty_range = KeyRange {
        lower: std::ops::Bound::Included(Key::from_bytes(&[0x02])),
        upper: std::ops::Bound::Included(Key::from_bytes(&[0x01])),
    };
    assert!(empty_range.is_empty());
    let full_range = KeyRange::all();
    let bad_cols = [ColumnId::new(42)];

    for storage in [TableStorage::Lsm, TableStorage::Column] {
        let mut d = def();
        d.storage = storage;
        let f = Fixture::with_def(roomy(), d.clone());
        let reference = RefAuthority::new(d.clone(), ts(0), 0, f.locks.clone());

        for (label, auth) in [
            ("lsm", &f.lsm as &dyn TableReader),
            ("ref", &reference as &dyn TableReader),
        ] {
            // UnknownIndex must fire eagerly on both empty and non-empty ranges.
            for (rlabel, range) in [("empty", &empty_range), ("full", &full_range)] {
                assert!(
                    matches!(
                        auth.index_entries(
                            ts(0),
                            missing_ix,
                            range,
                            None,
                            crate::ScanDir::Forward,
                            8
                        ),
                        Err(rizzdb_core::Error::UnknownIndex { index }) if index == missing_ix
                    ),
                    "{label} ({storage:?}) index_entries {rlabel}"
                );
                assert!(
                    matches!(
                        auth.index_entries_count(
                            ts(0),
                            missing_ix,
                            range,
                            None,
                            &rizzdb_core::ctx::Unmetered { micros: 0 }
                        ),
                        Err(rizzdb_core::Error::UnknownIndex { index }) if index == missing_ix
                    ),
                    "{label} ({storage:?}) index_entries_count {rlabel}"
                );
                assert!(
                    matches!(
                        auth.index_range(ts(0), missing_ix, range, Projection::Rows, None),
                        Err(rizzdb_core::Error::UnknownIndex { index }) if index == missing_ix
                    ),
                    "{label} ({storage:?}) index_range {rlabel}"
                );
            }
            // Invalid projection must be rejected before UnknownIndex.
            assert!(
                matches!(
                    auth.index_range(
                        ts(0),
                        missing_ix,
                        &full_range,
                        Projection::Columns {
                            def: &d,
                            columns: &bad_cols,
                        },
                        None,
                    ),
                    Err(rizzdb_core::Error::UnknownColumnName { .. })
                ),
                "{label} ({storage:?}) projection check precedes UnknownIndex"
            );
        }
    }
}

#[test]
fn lsm_multi_get_read_cache_no_fill_parity_row_column_and_json() {
    fn assert_fetched_eq(a: &crate::table::Fetched, b: &crate::table::Fetched, msg: &str) {
        match (a, b) {
            (crate::table::Fetched::Rows(ra), crate::table::Fetched::Rows(rb)) => {
                assert_eq!(ra, rb, "{msg}");
            }
            (crate::table::Fetched::Columns(ba), crate::table::Fetched::Columns(bb)) => {
                assert_eq!(ba, bb, "{msg}");
            }
            _ => panic!("{msg}: Fetched variant mismatch"),
        }
    }

    for storage in [TableStorage::Lsm, TableStorage::Column] {
        let d = TableDef {
            id: TableId::new(3),
            name: rizzdb_core::ObjectName::in_public("t_json"),
            columns: vec![
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "doc".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(PK),
            storage,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let f = Fixture::with_def(roomy(), d.clone());
        let reference = RefAuthority::new(d.clone(), ts(0), 0, f.locks.clone());

        let mut ids = Vec::new();
        for i in 1..=8i64 {
            let s = reference.allocate_sequence();
            assert_eq!(f.lsm.allocate_sequence(), s);
            let doc = rizzdb_core::Json::parse(&format!(r#"{{"n":{i},"tag":"v{i}"}}"#)).unwrap();
            let r = Row::new(vec![Value::Int64(i), Value::Json(doc)]);
            commit(
                &[&f.lsm, &reference],
                &reference,
                ts(i as u64),
                &[put(s, r)],
            );
            ids.push(RowId::new(s));
        }
        // Add a second version for row 0 before flushing so the flushed column group is
        // non-dense (`m.distinct < m.entries`), exercising `ChunkMode::NoFill` Sequences verification.
        let doc_upd = rizzdb_core::Json::parse(r#"{"n":101,"tag":"updated"}"#).unwrap();
        commit(
            &[&f.lsm, &reference],
            &reference,
            ts(9),
            &[put(
                ids[0].sequence,
                Row::new(vec![Value::Int64(1), Value::Json(doc_upd)]),
            )],
        );
        // Flush memtable to on-disk runs so multi_get reads from runs via BlockCache.
        f.lsm.freeze();
        f.lsm.flush_oldest(&f.manifest).unwrap();

        let cols = [ColumnId::ZERO, ColumnId::new(1)];
        let json_projs = [rizzdb_core::JsonPathProj {
            column: ColumnId::new(1),
            path: "n".to_owned(),
            target_type: DataType::Int64,
        }];

        // 1. NoFill must NOT insert blocks or mutate hit/miss stats, and must match RefAuthority.
        let stats_before = f.env.cache.stats();
        let got_rows_nf = f
            .lsm
            .multi_get(ts(9), &ids, Projection::Rows, ReadCache::NoFill, None)
            .unwrap();
        let got_cols_nf = f
            .lsm
            .multi_get(
                ts(9),
                &ids,
                Projection::Columns {
                    def: &d,
                    columns: &cols,
                },
                ReadCache::NoFill,
                None,
            )
            .unwrap();
        let got_json_nf = f
            .lsm
            .multi_get_columns_with_json(
                ts(9),
                &ids,
                &d,
                &cols,
                &json_projs,
                ReadCache::NoFill,
                None,
            )
            .unwrap();
        let stats_after_nf = f.env.cache.stats();
        assert_eq!(
            stats_after_nf.inserts, stats_before.inserts,
            "storage={storage:?}: ReadCache::NoFill must insert zero blocks into BlockCache"
        );
        assert_eq!(
            stats_after_nf.blocks, stats_before.blocks,
            "storage={storage:?}: ReadCache::NoFill must keep resident BlockCache blocks unchanged"
        );

        // 2. Fill must return identical data AND populate BlockCache.
        let got_rows_fill = f
            .lsm
            .multi_get(ts(9), &ids, Projection::Rows, ReadCache::Fill, None)
            .unwrap();
        let got_cols_fill = f
            .lsm
            .multi_get(
                ts(9),
                &ids,
                Projection::Columns {
                    def: &d,
                    columns: &cols,
                },
                ReadCache::Fill,
                None,
            )
            .unwrap();
        let got_json_fill = f
            .lsm
            .multi_get_columns_with_json(ts(9), &ids, &d, &cols, &json_projs, ReadCache::Fill, None)
            .unwrap();
        let stats_after_fill = f.env.cache.stats();
        assert!(
            stats_after_fill.inserts > stats_before.inserts,
            "storage={storage:?}: ReadCache::Fill must populate BlockCache"
        );

        let ref_rows = reference
            .multi_get(ts(9), &ids, Projection::Rows, ReadCache::Fill, None)
            .unwrap();
        let ref_cols = reference
            .multi_get(
                ts(9),
                &ids,
                Projection::Columns {
                    def: &d,
                    columns: &cols,
                },
                ReadCache::Fill,
                None,
            )
            .unwrap();
        let ref_json = reference
            .multi_get_columns_with_json(ts(9), &ids, &d, &cols, &json_projs, ReadCache::Fill, None)
            .unwrap();

        assert_fetched_eq(&got_rows_nf, &ref_rows, &format!("{storage:?} rows nf"));
        assert_fetched_eq(&got_rows_fill, &ref_rows, &format!("{storage:?} rows fill"));
        assert_fetched_eq(&got_cols_nf, &ref_cols, &format!("{storage:?} cols nf"));
        assert_fetched_eq(&got_cols_fill, &ref_cols, &format!("{storage:?} cols fill"));
        assert_eq!(got_json_nf, ref_json, "storage={storage:?} json nf vs ref");
        assert_eq!(
            got_json_fill, ref_json,
            "storage={storage:?} json fill vs ref"
        );
    }
}

#[test]
fn install_compaction_on_dropped_index_tree_disarms_and_retires_outputs() {
    let f = Fixture::new(roomy());
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone());
    f.checkpoint(0);
    // Produce two overlapping L0 runs on the key tree so compaction merges into a newly allocated
    // output file (arming Compaction's DropBomb rather than performing a trivial move).
    let mut t = 0u64;
    for round in 0..2u64 {
        for k in 0..64i64 {
            t += 1;
            let s = reference.allocate_sequence();
            f.lsm.allocate_sequence();
            let k_val = k * 2 + i64::try_from(round).unwrap();
            commit(
                &[&f.lsm, &reference],
                &reference,
                ts(t),
                &[put(s, row(k_val, round))],
            );
        }
        assert!(f.lsm.freeze());
        assert!(f.lsm.flush_oldest(&f.manifest).unwrap());
    }
    let root = f.lsm.load();
    let levels = root.version.tree(Tree::Index(PK));
    let plan = rizzdb_lsm::Picker::level0(levels, ts(t)).expect("level-0 plan");
    drop(root);
    let mut job = rizzdb_lsm::Compaction::new(plan, &f.lsm.config.compaction());
    while !job.is_done() {
        job.step(&*f.env.vfs, &mut || LsmAuthority::allocate(&f.manifest))
            .unwrap();
    }
    assert!(
        !job.files().is_empty(),
        "compaction must allocate at least one output file so DropBomb is armed"
    );
    let retired_ids = job.files().to_vec();
    let dropped_tree = Tree::Index(IndexId::new(99));
    let slot = f.lsm.compaction_state(dropped_tree);
    let _guard = slot.lock();
    let installed = f
        .lsm
        .install_compaction(dropped_tree, &f.manifest, job)
        .unwrap();
    assert!(!installed, "dropped index tree must not install compaction");
    drop(_guard);
    let queued = f.env.retire.queued();
    for id in &retired_ids {
        assert!(
            queued.contains(&(*id, rizzdb_log::files::FileKind::Run)),
            "aborted compaction output {id:?} must be queued for retirement"
        );
    }
    crate::authority::lock_manifest(&f.manifest).cleanup();
    let remaining: Vec<String> = f.vfs.list().unwrap();
    for id in retired_ids {
        let name = rizzdb_log::files::file_name(id, rizzdb_log::files::FileKind::Run);
        assert!(
            !remaining.contains(&name),
            "aborted compaction output {name} must be deleted after cleanup"
        );
    }
}
