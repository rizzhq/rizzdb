use super::*;
use crate::catalog::{CatalogEntry, CatalogSnapshot};
use crate::reference::RefAuthority;
use crate::repr::RepId;
use rizzdb_base::sync::{AtomicU64, Mutex, lock};
use rizzdb_core::{CatalogVersion, ColumnDef, ColumnId, DataType, TableDef, TxnId};
use rizzdb_index::rep::Lifecycle;
use rizzdb_index::sync_rep::{SyncReps, SyncStats};
use rizzdb_log::CommitRecord;

pub(crate) const T: TableId = TableId::ZERO;

/// Commit `ts` puts row 0 with category `cat`.
pub(crate) fn commit(ts: u64, cat: &str) -> CommitRecord {
    CommitRecord {
        commit_ts: Timestamp::new(ts),
        txn_id: TxnId::new(ts),
        catalog_version: CatalogVersion::new(1),
        mutations: vec![RowMutation {
            table: T,
            row_id: RowId::new(0),
            op: MutationOp::Put(Row::new(vec![Value::Int64(0), Value::text(cat)])),
        }],
    }
}

/// A modelled engine around one index: the catalog snapshot (tables synchronize internally),
/// the commit section's synchronous set holding the index writer (a loom mutex), `visible_ts`,
/// the index's shared state, and the statistics handles of the framework and of the index
/// writer (Phase 29c, B8: the set, so the prune runs the engine's install step).
pub(crate) struct Model {
    pub store: CatalogSnapshot,
    pub section: Mutex<SyncReps>,
    pub visible: AtomicU64,
    pub shared: Arc<IndexShared>,
    pub locks: LockStats,
    pub sync_stats: SyncStats,
    pub index_stats: std::sync::Arc<IndexStats>,
}

impl Model {
    /// `Txn::publish`'s order under the section: authority apply, synchronous apply
    /// (`SyncReps::apply`: root, then `applied`), then `visible_ts`; what the section retired is
    /// dropped after the mutex, as the commit guard does.
    pub fn commit(&self, ts: u64, cat: &str) {
        let mut section = lock(&self.section);
        let record = commit(ts, cat);
        self.store.apply_test_commit(&record);
        let record = Record::Commit(record);
        let images = vec![None; 1];
        section.apply(&record, &images, &self.locks, &self.sync_stats);
        self.assert_attached();
        self.visible.store(ts, Ordering::Release);
        let retired = section.take_retired();
        drop(section);
        drop(retired);
    }

    /// Phase 24b: a commit of row 0 = `row` at `ts`, in [`Self::commit`]'s order.
    pub fn commit_row(&self, ts: u64, row: Row) {
        let mut section = lock(&self.section);
        let record = CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(0),
                op: MutationOp::Put(row),
            }],
        };
        self.store.apply_test_commit(&record);
        let record = Record::Commit(record);
        section.apply(&record, &[None], &self.locks, &self.sync_stats);
        self.assert_attached();
        self.visible.store(ts, Ordering::Release);
        let retired = section.take_retired();
        drop(section);
        drop(retired);
    }

    /// Review of item 2, finding 1: `SyncReps::apply` catches a panic in the writer's apply and
    /// disconnects the index instead of unwinding, so the model checks after every apply that
    /// no disconnect happened (a panicking apply would otherwise pass as a quiet disconnect).
    fn assert_attached(&self) {
        assert_eq!(
            self.sync_stats
                .disconnects
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the model's apply disconnected the index"
        );
        assert_eq!(self.shared.rep.lifecycle(), Lifecycle::Attached);
    }

    /// One prune install step at `horizon`: the batch from a root, the keep-sets from the
    /// authority (no lock held), the install under the section ([`install_step`], the
    /// engine's).
    pub fn prune(&self, horizon: Timestamp) {
        let _selected = self.prune_position(0, horizon);
    }

    /// [`Self::prune`] of position `p` (Phase 24b). Returns the rows its batch selected.
    pub fn prune_position(&self, p: usize, horizon: Timestamp) -> usize {
        let epoch = self.shared.rep.epoch();
        let batch = {
            let root = self.shared.rep.root.load(&self.locks);
            let Root::Live(root) = &*root else {
                return 0;
            };
            select_batch(root, p, horizon, &PruneCursor::default(), 8)
        };
        if batch.is_empty() {
            return 0;
        }
        let seqs: Vec<u64> = batch.iter().map(|(_, s)| *s).collect();
        let ids: Vec<RowId> = seqs.iter().map(|seq| RowId::new(*seq)).collect();
        let position = &self.shared.positions[p];
        let retained = self
            .store
            .table(T)
            .gc
            .retained_values(horizon, position.column, &self.shared.defaults[p], &ids, 8)
            .unwrap();
        let keeps = keeps_of(retained, position);
        let mut section = lock(&self.section);
        let outcome = install_step(
            &mut section,
            RepId::Index(self.shared.def.id),
            epoch,
            &self.shared,
            p,
            horizon,
            &batch[..keeps.examined],
            &keeps,
            PruneCursor::default(),
            8,
            &self.locks,
            &self.sync_stats,
        );
        let retired = section.take_retired();
        drop(section);
        drop(retired);
        assert!(
            matches!(outcome, InstallOutcome::Installed { .. }),
            "the model's install neither skips nor disconnects: {outcome:?}"
        );
        batch.len()
    }

    /// Row 0's category at `ts` from the authority.
    pub fn value_at(&self, ts: Timestamp) -> Option<Value> {
        self.code_at(0, ts)
    }

    /// Row 0's code at position `p` at `ts` from the authority (Phase 24b: its band if
    /// `p` is banded).
    pub fn code_at(&self, p: usize, ts: Timestamp) -> Option<Value> {
        self.store
            .table(T)
            .reader
            .get(ts, RowId::new(0))
            .expect("the reference authority never fails a read")
            .map(|row| self.shared.test_row_code(p, &row).into_owned())
    }
}

/// Row 0 = "a" at 2; an index built and attached at 2 (`visible_ts = 2`); then the commits
/// `(ts, cat)` of `history`, applied in order.
pub(crate) fn setup(history: &[(u64, &str)]) -> Arc<Model> {
    let model = setup_with(
        vec![ColumnDef {
            name: "cat".to_owned(),
            data_type: DataType::Text,
            nullable: false,
        }],
        vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
        Row::new(vec![Value::Int64(0), Value::text("a")]),
    );
    for (ts, cat) in history {
        model.commit(*ts, cat);
    }
    model
}

/// Row 0 = `first` at 2 in a table of `id` and `columns`; an index of `positions` built and
/// attached at 2 (`visible_ts = 2`).
pub(crate) fn setup_with(
    columns: Vec<ColumnDef>,
    positions: Vec<rizzdb_core::BitmapColumn>,
    first: Row,
) -> Arc<Model> {
    let mut all = vec![ColumnDef {
        name: "id".to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    }];
    all.extend(columns);
    let table = TableDef {
        id: T,
        name: "t".to_owned(),
        columns: all,
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    };
    let mut store = CatalogSnapshot::default();
    let authority = std::sync::Arc::new(crate::Table::new(
        T,
        std::sync::Arc::new(RefAuthority::new(
            table.clone(),
            Timestamp::new(1),
            0,
            std::sync::Arc::default(),
        )),
        None,
    ));
    store.add_table(
        CatalogEntry {
            commit_ts: Timestamp::new(1),
            version: CatalogVersion::new(1),
            def: table,
        },
        authority,
    );
    store.apply_test_commit(&CommitRecord {
        commit_ts: Timestamp::new(2),
        txn_id: TxnId::new(2),
        catalog_version: CatalogVersion::new(1),
        mutations: vec![RowMutation {
            table: T,
            row_id: RowId::new(0),
            op: MutationOp::Put(first.clone()),
        }],
    });
    let defaults = vec![Value::Null; positions.len()];
    let def = IndexDef {
        id: IndexId::ZERO,
        name: "i".to_owned(),
        table: T,
        kind: rizzdb_core::IndexKind::Bitmap { columns: positions },
    };
    let shared = Arc::new(IndexShared::new(def, defaults));
    let locks = LockStats::default();
    let index_stats = std::sync::Arc::<IndexStats>::default();
    let mut writer = IndexWriter::for_tests(
        shared.clone(),
        index_stats.clone(),
        T,
        u32::MAX - 1,
        Timestamp::new(2),
    );
    writer.load(0, &first);
    let mut section = SyncReps::new(None);
    writer.attach(&locks, &mut section.retired, Timestamp::new(2));
    section.insert(Box::new(writer));
    drop(section.take_retired());
    Arc::new(Model {
        store,
        section: Mutex::new(section),
        visible: AtomicU64::new(2),
        shared,
        locks,
        sync_stats: SyncStats::default(),
        index_stats,
    })
}

/// Superset at `ts` from `root` for row 0 (its value there, `None`: absent) and exactness
/// if row 0 is outside D.
pub(crate) fn assert_exact_or_dirty(root: &IndexRoot, value: Option<&Value>, ts: Timestamp) {
    assert_exact_or_dirty_at(root, 0, value, ts);
}

/// [`assert_exact_or_dirty`] at position `p` (Phase 24b).
pub(crate) fn assert_exact_or_dirty_at(
    root: &IndexRoot,
    p: usize,
    value: Option<&Value>,
    ts: Timestamp,
) {
    if let Some(v) = value {
        assert!(
            root.position(p)
                .bitmaps
                .get(v)
                .is_some_and(|b| b.contains(0)),
            "row 0 = {v:?} at {ts} has no bit at position {p}"
        );
    }
    if !root.position(p).dirty.contains(0) {
        for (v, bits) in root.position(p).bitmaps.iter() {
            assert!(
                !bits.contains(0) || Some(v) == value,
                "clean row 0 has a bit for {v:?} at {ts} but is {value:?}"
            );
        }
    }
}

/// Commit (bit and D in one root) ∥ reader at a fresh snapshot: the reader is covered, and
/// the one root it loads has row 0's bit for its value at `read_ts` and is exact if row 0
/// is clean (port of `loom_capture_is_atomic_with_coverage`). Fails if the writer publishes
/// the bit and D in two roots (checked by hand: a root published between the bit insert and
/// the D insert).
#[test]
fn loom_index_root_capture_is_atomic() {
    loom::model(|| {
        let model = setup(&[]);
        let m = model.clone();
        let committer = loom::thread::spawn(move || m.commit(3, "b"));
        let ts = Timestamp::new(model.visible.load(Ordering::Acquire));
        let root = model
            .shared
            .rep
            .covered(&model.locks, ts)
            .unwrap_or_else(|c| panic!("fresh snapshot {ts} not covered: {c:?}"));
        assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
        drop(root);
        committer.join().unwrap();
    });
}

/// Per-row prune at 3 (batch from a root, keep-sets at `C`, install under the section) ∥ a
/// commit putting row 0 = "c" at 4: the superset invariant holds afterwards at every
/// covered snapshot, and row 0 is dirty or exact (port of
/// `loom_prune_never_removes_a_bit_set_by_a_newer_pump`). Fails without the `dirty_since ≤
/// C` check (checked by hand: the install then removes the bit of "c").
#[test]
fn loom_per_row_prune_skips_rows_changed_after_capture() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let model = setup(&[(3, "b")]); // row 0 dirty: a and b, since 3
        let m = model.clone();
        let committer = loom::thread::spawn(move || m.commit(4, "c"));
        model.prune(Timestamp::new(3));
        committer.join().unwrap();
        let root = model
            .shared
            .rep
            .covered(&model.locks, Timestamp::new(4))
            .unwrap();
        for ts in [3, 4] {
            let ts = Timestamp::new(ts);
            assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
        }
        assert!(
            root.position(0)
                .bitmaps
                .get(&Value::text("c"))
                .is_some_and(|b| b.contains(0)),
            "the bit of the newer commit was pruned"
        );
    });
}

/// Phase 24 (ADR 0031): the same prune at 3 ∥ a commit at 4 that puts row 0's current
/// value "b" again. Committed before the install, the row is in D, so the put is applied
/// as before and the install skips the row (changed after its keep-set); committed after
/// it, the row is clean with its exact bit, so the put is skipped. Either way the superset
/// invariant holds and row 0 is dirty or exact at every covered snapshot, and the bit of
/// "b" stays.
#[test]
fn loom_per_row_prune_with_a_same_value_commit() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let model = setup(&[(3, "b")]); // row 0 dirty: a and b, since 3
        let m = model.clone();
        let committer = loom::thread::spawn(move || m.commit(4, "b"));
        model.prune(Timestamp::new(3));
        committer.join().unwrap();
        let root = model
            .shared
            .rep
            .covered(&model.locks, Timestamp::new(4))
            .unwrap();
        for ts in [3, 4] {
            let ts = Timestamp::new(ts);
            assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
        }
        assert!(
            root.position(0)
                .bitmaps
                .get(&Value::text("b"))
                .is_some_and(|b| b.contains(0)),
            "the bit of the kept value was pruned"
        );
    });
}

/// Phase 24b (exit 7, review round 1 L5 and M5): a two-position index (`cat`, then `n`
/// banded at `[10]`). Row 0 = ("a", 1) at 2 and ("a", 20) at 3, so row 0 is in `D_1` with
/// both bands and outside `D_0`. The prune of position 1 at 3 ∥ a commit at 4 of ("b",
/// 25), which changes position 0 and keeps position 1's band ∥ a reader at snapshot 2,
/// between the old `lower` (2) and the new one (3), reading position 0. The reader either
/// captures a root covering 2 and finds position 0 (and 1) a superset there, exact where
/// clean, or a root whose `lower` the install raised above 2: `NotCovered`, never a wrong
/// answer (review round 2 L1). Afterwards both positions are exact or dirty at 3 and 4,
/// and position 0 keeps the bit of "b" (the install of position 1 never changes it).
#[test]
fn loom_two_positions_prune_one_while_a_commit_changes_the_other() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let bands = rizzdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
        let row =
            |cat: &str, n: i64| Row::new(vec![Value::Int64(0), Value::text(cat), Value::Int64(n)]);
        let model = setup_with(
            vec![
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "n".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            vec![
                rizzdb_core::BitmapColumn::plain(ColumnId::new(1)),
                rizzdb_core::BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(bands),
                },
            ],
            row("a", 1),
        );
        model.commit_row(3, row("a", 20));
        let at_two = [
            model.code_at(0, Timestamp::new(2)),
            model.code_at(1, Timestamp::new(2)),
        ];
        assert_eq!(at_two, [Some(Value::text("a")), Some(Value::Int64(0))]);
        let m = model.clone();
        let committer = loom::thread::spawn(move || m.commit_row(4, row("b", 25)));
        let m = model.clone();
        let reader = loom::thread::spawn(move || {
            let at = Timestamp::new(2);
            match m.shared.rep.covered(&m.locks, at) {
                Ok(root) => {
                    // Only the root before the install covers 2 (the install raises
                    // `lower` to 3).
                    assert_eq!(root.lower, at, "the root before the install");
                    for (p, code) in at_two.iter().enumerate() {
                        assert_exact_or_dirty_at(&root, p, code.as_ref(), at);
                    }
                }
                Err(coverage) => assert!(
                    coverage.is_some_and(|c| c.lower > at),
                    "snapshot {at} not covered only above a raised lower: {coverage:?}"
                ),
            }
        });
        let selected = model.prune_position(1, Timestamp::new(3));
        committer.join().unwrap();
        reader.join().unwrap();
        let root = model
            .shared
            .rep
            .covered(&model.locks, Timestamp::new(4))
            .unwrap();
        for ts in [3, 4] {
            let ts = Timestamp::new(ts);
            for p in 0..2 {
                assert_exact_or_dirty_at(&root, p, model.code_at(p, ts).as_ref(), ts);
            }
        }
        assert!(
            root.position(0)
                .bitmaps
                .get(&Value::text("b"))
                .is_some_and(|b| b.contains(0)),
            "position 0 lost the bit of the newer commit"
        );
        assert!(
            root.position(1)
                .bitmaps
                .get(&Value::Int64(1))
                .is_some_and(|b| b.contains(0)),
            "position 1 lost the bit of its kept band"
        );
        // Review of item 4c: the keep-set at 3 is {band 1} (the version visible at 3 and
        // newer), so an install that handles row 0 removes band 0's bit. It does not when
        // commit 4 moved row 0 in D_1's order before the batch selection (nothing
        // selected) or changed it after the keep-set capture (skipped); row 0 then stays
        // in D_1. Otherwise row 0 leaves D_1 or keeps only band 1.
        let skipped = model
            .index_stats
            .prune_rows_skipped
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0;
        let band0 = root
            .position(1)
            .bitmaps
            .get(&Value::Int64(0))
            .is_some_and(|b| b.contains(0));
        let in_d1 = root.position(1).dirty.contains(0);
        assert!(
            !band0 || skipped || selected == 0,
            "band 0's bit kept by an install that handled row 0"
        );
        assert!(!band0 || in_d1, "a row with a stale bit stays in D_1");
        assert!(!skipped || in_d1, "a skipped row stays in D_1");
        assert!(
            root.lower >= Timestamp::new(3) || selected == 0,
            "the install raised lower"
        );
    });
}
