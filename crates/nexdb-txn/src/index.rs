//! Bitmap indexes as synchronous representations on a persistent root (Phase 11 spec, "Index on
//! a persistent root"; ADR 0008 as amended by ADR 0016), and the index read paths of [`Txn`].
//!
//! Every commit applies to an attached index inside the commit section ([`IndexWriter`], a
//! [`SyncWriter`]): bits, the dirty set D and D's timestamp order are path-copied into the
//! writer's next [`IndexRoot`], published through the index's root cell as one `Arc`. Readers
//! load one root and hold no lock while they read it, so bitmaps and D always come from the same
//! commit (ADR 0008: atomic capture). A new, recovered or rebuilt index is built through the
//! lifecycle handover ([`IndexBuild`]).
//!
//! Invariants (ADR 0008, Phase 7c): for every snapshot in coverage, every row whose visible
//! version has value `v` has its bit in `bitmaps[v]` (superset), and every row outside D has
//! exactly the bit of its visible value. The writer keeps per dirty row the codes it may have
//! bits for (`dirty_values`), so the per-row prune touches only the bits it removes.
//!
//! Locks: the index map is a leaf; readers take only the root cell (a leaf). The per-row prune
//! takes the index's maintenance mutex (GC by `try_lock`), reads its batch from a root and its
//! keep-sets from the authority outside every other lock, and installs under the commit section
//! (at most `work_batch` codes and [`PRUNE_INSTALL_CONTAINERS`] containers).

use std::sync::atomic::AtomicUsize;

#[cfg(all(test, not(loom)))]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(all(test, not(loom)))]
use nexdb_core::Error;
#[cfg(all(test, loom))]
use nexdb_core::IndexDef;
#[cfg(test)]
use nexdb_core::{IndexId, Row, RowId, TableId, Timestamp, Value};
#[cfg(all(test, not(loom)))]
use nexdb_log::CommitRecord;
#[cfg(test)]
use nexdb_log::{MutationOp, Record, RowMutation};

#[cfg(all(test, not(loom)))]
use crate::EngineInner;
#[cfg(all(test, not(loom), debug_assertions))]
use crate::authority::Applied;
#[cfg(all(test, not(loom)))]
use crate::handover::SyncBuild;
#[cfg(all(test, not(loom)))]
use crate::locks::LockClass;
#[cfg(all(test, loom))]
use crate::locks::LockStats;
#[cfg(all(test, not(loom)))]
use crate::repr::RepId;
#[cfg(all(test, not(loom)))]
use crate::root::Lifecycle;
#[cfg(test)]
use crate::root::Root;
#[cfg(test)]
use crate::sync::{Arc, Ordering};
#[cfg(all(test, loom))]
use crate::synchronous::Retired;
#[cfg(any(doc, all(test, loom)))]
use crate::synchronous::SyncWriter;
#[cfg(doc)]
use crate::txn::Txn;

mod check;
mod codes;
mod keep;
mod maintain;
mod read;
mod root;
mod shared;
mod writer;

#[cfg(feature = "testing")]
pub(crate) use check::*;
pub(crate) use codes::*;
pub(crate) use keep::*;
#[cfg(any(doc, feature = "testing"))]
pub(crate) use maintain::*;
pub(crate) use read::*;
pub(crate) use root::*;
pub use shared::*;
pub(crate) use writer::*;

fn bump(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Engine, EngineConfig, ReadTxn};
    use nexdb_core::{ColumnDef, ColumnId, DataType, TableDefInput};
    use nexdb_log::SimVfs;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    const T: TableId = TableId::ZERO;
    const I: IndexId = IndexId::ZERO;

    fn engine_with(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        e.create_index("i", T, ColumnId::new(1)).unwrap();
        e
    }

    fn engine(work_batch: usize) -> Engine {
        engine_with(EngineConfig {
            stream_capacity: 8,
            test: crate::TestHooks {
                work_batch,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        })
    }

    fn attach(e: &Engine) {
        while e.maintain() != crate::Step::Idle {}
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
    }

    fn shared(e: &Engine) -> Arc<IndexShared> {
        e.index_state(I).unwrap()
    }

    /// Runs `f` on the attached writer, under the commit section (no authority read in `f`).
    fn with_writer<R>(e: &Engine, f: impl FnOnce(&mut IndexWriter) -> R) -> R {
        let mut guard = e.commit_section().unwrap();
        let writer = guard
            .sync
            .get_mut(RepId::Index(I))
            .unwrap()
            .as_any_mut()
            .downcast_mut::<IndexWriter>()
            .unwrap();
        f(writer)
    }

    /// Superset invariant and exactness of clean rows (Phase 7c spec, "Dirty set") at `ts`,
    /// from one published root, checked against the authority; whether the index covered `ts`.
    fn check_superset(e: &Engine, ts: Timestamp) -> bool {
        let Ok(root) = shared(e).rep.covered(&e.locks, ts) else {
            return false;
        };
        let committed: BTreeMap<_, _> =
            crate::table::read_all(&*e.table(T).unwrap().reader, ts, crate::locks::WORK_BOUND)
                .unwrap()
                .into_iter()
                .collect();
        // Phase 24b: by code (band) at every position of the index.
        let shared = shared(e);
        for p in 0..shared.positions.len() {
            for (id, row) in &committed {
                let value = &*shared.row_code(p, row);
                assert!(
                    root.position(p)
                        .bitmaps
                        .get(value)
                        .is_some_and(|b| b.contains(id.sequence)),
                    "{id:?} = {value:?} missing at {ts}"
                );
            }
            for (value, bits) in root.position(p).bitmaps.iter() {
                assert!(!bits.is_empty(), "an empty bitmap stays in the map");
                for seq in bits.iter().filter(|s| !root.position(p).dirty.contains(*s)) {
                    let row = committed.get(&RowId::new(seq));
                    assert!(
                        row.is_some_and(|r| *shared.row_code(p, r) == *value),
                        "clean row {seq} has a bit for {value:?} at {ts} but is {row:?}"
                    );
                }
            }
            let by_ts: Vec<u64> = root
                .position(p)
                .dirty_by_ts
                .iter()
                .map(|((_, s), ())| *s)
                .collect();
            let mut sorted = by_ts.clone();
            sorted.sort_unstable();
            assert_eq!(
                sorted,
                root.position(p).dirty.iter().collect::<Vec<_>>(),
                "D and its order"
            );
        }
        true
    }

    /// The writer's private state agrees with the authority at `visible_ts` and with its root:
    /// `latest` holds every row's latest value, D = `dirty_since` = `dirty_values`, a dirty
    /// row's bits are exactly its codes, which include its latest value, and a clean row's
    /// bits are exactly its latest value (Phase 14 item 4: equality, was ⊆).
    fn check_writer(e: &Engine) {
        let ts = e.visible_ts();
        let all =
            crate::table::read_all(&*e.table(T).unwrap().reader, ts, crate::locks::WORK_BOUND)
                .unwrap();
        let positions = shared(e).positions.len();
        for p in 0..positions {
            let rows: BTreeMap<u64, Value> = all
                .iter()
                .map(|(id, row)| (id.sequence, shared(e).row_code(p, row).into_owned()))
                .collect();
            with_writer(e, |w| {
                let max = rows.keys().max().copied().unwrap_or(0) + 64;
                for seq in 0..max {
                    assert_eq!(
                        w.positions[p]
                            .latest
                            .get(seq)
                            .map(|c| w.positions[p].codes.value(c).clone()),
                        rows.get(&seq).cloned(),
                        "latest of {seq}"
                    );
                }
                assert_eq!(w.positions[p].latest.rows(), rows.len() as u64);
                assert_eq!(w.root.rows, rows.len() as u64);
                let dirty: Vec<u64> = w.positions[p].dirty_since.keys().copied().collect();
                assert_eq!(
                    dirty,
                    w.positions[p]
                        .dirty_values
                        .keys()
                        .copied()
                        .collect::<Vec<_>>()
                );
                assert_eq!(dirty, w.root.positions[p].dirty.iter().collect::<Vec<_>>());
                let by_ts: BTreeSet<(Timestamp, u64)> = w.positions[p]
                    .dirty_since
                    .iter()
                    .map(|(s, t)| (*t, *s))
                    .collect();
                assert_eq!(
                    by_ts,
                    w.root.positions[p]
                        .dirty_by_ts
                        .iter()
                        .map(|(k, ())| *k)
                        .collect()
                );
                // Phase 14 item 4: a dirty row's bits are exactly its dirty codes (which include
                // its latest value), a clean row's exactly its latest value.
                w.check_rules_at(p, max);
            });
        }
    }

    fn put(e: &EngineInner, key: i64, cat: i64) -> Timestamp {
        let mut tx = e.begin();
        match tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
            Some((rid, _)) => tx
                .update(T, rid, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                .unwrap(),
            None => {
                tx.insert(T, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                    .unwrap();
            }
        }
        tx.commit().unwrap().unwrap()
    }

    fn delete(e: &EngineInner, key: i64) {
        let mut tx = e.begin();
        if let Some((rid, _)) = tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
            tx.delete(T, rid).unwrap();
            tx.commit().unwrap();
        }
    }

    /// Prunes the authority completely at `horizon`, then runs one index prune pass, calling
    /// `after` after every install.
    fn prune_pass(e: &Engine, horizon: Timestamp, mut after: impl FnMut()) {
        for t in e.tables() {
            while t.gc.prune(horizon, 2).more {}
        }
        e.prune_index(&shared(e), horizon, &mut after);
    }

    /// Phase 11 exit criterion 4 (port of Phase 10's `per_row_prune_matches_p0_dirty_set`):
    /// with `work_batch` 1–3, the superset invariant and exactness outside D hold after every
    /// commit and every prune install, at every pinned snapshot; after complete passes without
    /// concurrent commits D equals P0's rule (rows last touched at or below the horizon that
    /// are reclaimed or settled leave it); the writer's `latest` and `dirty_values` agree with
    /// the authority. Some seeds commit to batch rows between batch selection and keep-set
    /// capture (the prune hook): rows changed after their batch are pruned only of bits no
    /// retained version needs, and stay dirty.
    #[test]
    fn per_row_prune_matches_p0_dirty_set() {
        let (mut passes, mut raced, mut kept, mut skipped) = (0, 0, 0, 0);
        for seed in 0..60 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let e = engine(rng.random_range(1..=3));
            let races = seed % 3 == 0;
            if races {
                let mut hook_rng = ChaCha8Rng::seed_from_u64(seed + 1_000);
                e.set_index_prune_hook(
                    I,
                    Some(Box::new(move |e, batch| {
                        if hook_rng.random_bool(0.3) {
                            let seq = batch[hook_rng.random_range(0..batch.len())];
                            let mut tx = e.begin();
                            let rid = RowId::new(seq);
                            if let Some(row) = tx.get(T, rid).unwrap() {
                                let key = row.values()[0].clone();
                                let cat = Value::Int64(hook_rng.random_range(0..4));
                                tx.update(T, rid, Row::new(vec![key, cat])).unwrap();
                                tx.commit().unwrap();
                            }
                        }
                    })),
                );
            }
            let mut pins: Vec<ReadTxn<'_>> = Vec::new();
            let mut next_id = 0_i64;
            attach(&e);
            for _ in 0..60 {
                match rng.random_range(0..10) {
                    0..=5 => {
                        let key = rng.random_range(0..next_id.max(1));
                        let cat = rng.random_range(0..3);
                        if rng.random_bool(0.3) {
                            put(&e, next_id, cat);
                            next_id += 1;
                        } else if rng.random_bool(0.2) {
                            delete(&e, key);
                        } else {
                            put(&e, key, cat);
                        }
                        check_superset(&e, e.visible_ts());
                    }
                    6 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                    7 if !pins.is_empty() => {
                        pins.swap_remove(rng.random_range(0..pins.len()));
                    }
                    _ => {
                        let horizon = e.horizons().version;
                        let before: BTreeMap<u64, Timestamp> =
                            with_writer(&e, |w| w.positions[0].dirty_since.clone());
                        let visible = e.visible_ts();
                        prune_pass(&e, horizon, || {
                            for pin in &pins {
                                assert!(check_superset(&e, pin.snapshot().read_ts));
                            }
                            assert!(check_superset(&e, e.visible_ts()));
                        });
                        check_writer(&e);
                        if e.visible_ts() != visible {
                            raced += 1;
                            continue; // the hook committed: P0's rule needs a quiet pass
                        }
                        // P0's rule over the whole dirty set, with keep-sets of every row.
                        let all: Vec<u64> = before.keys().copied().collect();
                        let keeps = row_keeps_bounded(
                            &*e.table(T).unwrap().gc,
                            &shared(&e),
                            0,
                            horizon,
                            &all,
                            usize::MAX,
                        )
                        .unwrap();
                        let expected: BTreeMap<u64, Timestamp> = before
                            .into_iter()
                            .filter(|(seq, since)| {
                                !(*since <= horizon
                                    && keeps
                                        .rows
                                        .get(seq)
                                        .is_none_or(|k| k.as_ref().is_some_and(|k| k.settled)))
                            })
                            .collect();
                        assert_eq!(
                            with_writer(&e, |w| w.positions[0].dirty_since.clone()),
                            expected,
                            "seed {seed}"
                        );
                        passes += 1;
                    }
                }
            }
            let st = &e.index_stats;
            kept += st.bits_kept_for_older.load(StdRelaxed);
            skipped += st.prune_rows_skipped.load(StdRelaxed);
        }
        eprintln!("passes {passes}, raced {raced}, kept for older {kept}, rows skipped {skipped}");
        assert!(passes > 200, "complete passes checked: {passes}");
        assert!(
            raced > 20,
            "passes with commits between batch and keep-sets: {raced}"
        );
        assert!(kept > 5, "bits kept for an older retained version: {kept}");
    }

    /// The RFC 8.4 per-row rule: a row changed after its keep-set was captured (`dirty_since
    /// > C`) is skipped by the install: it stays dirty and keeps every bit, including the one
    /// its newer version set (fails with the `dirty_since ≤ C` check removed).
    #[test]
    fn a_row_changed_after_its_keep_set_is_skipped() {
        let e = engine(1_024);
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        let horizon = e.visible_ts();
        let s = shared(&e);
        let root = s.rep.covered(&e.locks, horizon).unwrap();
        let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
        drop(root);
        assert_eq!(batch.len(), 1);
        let seqs: Vec<u64> = batch.iter().map(|(_, s)| *s).collect();
        let keeps = row_keeps_bounded(&*e.table(T).unwrap().gc, &s, 0, horizon, &seqs, 8).unwrap();
        put(&e, 1, 2); // after C, applied before the install
        let (_, done) = with_writer(&e, |w| {
            w.install_prune(
                0,
                horizon,
                &batch,
                &keeps,
                PruneCursor::default(),
                8,
                PRUNE_INSTALL_CONTAINERS,
            )
        });
        assert_eq!(done.codes, 0, "skipped: no code handled");
        assert_eq!(e.index_stats.prune_rows_skipped.load(StdRelaxed), 1);
        with_writer(&e, |w| {
            assert!(w.root.positions[0].dirty.contains(seqs[0]), "still dirty");
            for cat in 0..3 {
                assert!(
                    w.root
                        .position(0)
                        .bitmaps
                        .get(&Value::Int64(cat))
                        .is_some_and(|b| b.contains(seqs[0])),
                    "bit {cat} kept"
                );
            }
        });
        // Without a newer change, the next pass prunes the old bits and cleans the row.
        e.gc();
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(!root.position(0).dirty.contains(seqs[0]));
        assert_eq!(
            root.position(0).bitmaps.len(),
            1,
            "only the latest value's bit"
        );
        drop(root);
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    use std::sync::atomic::Ordering::Relaxed as StdRelaxed;

    /// Code review of items 6 and 7, finding 1: a row whose codes are split across two
    /// installs of one pass (one code per install) keeps code `11` in the first install; if the
    /// second install's keep-set no longer keeps `11` (here a crafted keep-set that reports the
    /// row reclaimed), the row must stay in D with its bit, for a later pass to judge the code
    /// again (fails without the "every remaining code is kept" check). Through the protocol
    /// the keep-set of an unchanged row cannot shrink between installs (see the review log),
    /// so this drives `install_prune` directly.
    #[test]
    fn a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code() {
        let e = engine(1);
        attach(&e);
        put(&e, 1, 11); // code 0
        put(&e, 1, 10); // code 1
        put(&e, 1, 11); // codes {0, 1}, latest 11
        let horizon = e.visible_ts();
        let s = shared(&e);
        let root = s.rep.covered(&e.locks, horizon).unwrap();
        let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
        drop(root);
        let seq = batch[0].1;
        let keeps = row_keeps_bounded(&*e.table(T).unwrap().gc, &s, 0, horizon, &[seq], 8).unwrap();
        let (cursor, done) = with_writer(&e, |w| {
            w.install_prune(0, horizon, &batch, &keeps, PruneCursor::default(), 1, 64)
        });
        assert_eq!(done.codes, 1, "code 0 (11) kept");
        assert!(cursor.in_row.is_some(), "split inside the row");
        let reclaimed = Keeps {
            captured: keeps.captured,
            pruned_at: keeps.pruned_at,
            examined: 1,
            rows: BTreeMap::new(),
        };
        let (_, done) = with_writer(&e, |w| {
            w.install_prune(0, horizon, &batch, &reclaimed, cursor, 1, 64)
        });
        assert_eq!(done.codes, 1, "code 1 (10) removed");
        with_writer(&e, |w| {
            assert!(
                w.root.positions[0].dirty.contains(seq),
                "11 is not in the last keep-set"
            );
            assert!(
                w.root
                    .position(0)
                    .bitmaps
                    .get(&Value::Int64(11))
                    .is_some_and(|b| b.contains(seq))
            );
            assert!(w.root.positions[0].bitmaps.get(&Value::Int64(10)).is_none());
        });
        // The next pass, with the real keep-sets, settles the row.
        prune_pass(&e, e.visible_ts(), || {});
        assert!(check_superset(&e, e.visible_ts()));
        check_writer(&e);
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(!root.position(0).dirty.contains(seq));
    }

    /// Hot row: one row updated through `values` distinct indexed values under a pin, then the
    /// pin released and GC run: every install handles at most `work_batch` codes and copies at
    /// most `PRUNE_INSTALL_CONTAINERS` containers, the row stays in D until its last code is
    /// handled, superset and exactness hold after every install, and at the end D is empty and
    /// only the latest value's bit of the row is left (P0's rule). With `companions`, every
    /// value is also held by another row of the same 2^16 chunk, so removing the hot row's bit
    /// copies a container instead of dropping an emptied chunk. Returns the installs.
    fn hot_row(work_batch: usize, values: i64, companions: bool) -> u64 {
        let e = engine(work_batch);
        put(&e, 0, 0);
        put(&e, 1, 0);
        if companions {
            let mut tx = e.begin();
            for v in 1..=values {
                tx.insert(
                    T,
                    Row::new(vec![Value::Int64(1_000_000 + v), Value::Int64(v)]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        attach(&e);
        let pin = e.begin_read_only();
        for v in 1..=values {
            put(&e, 0, v);
        }
        check_superset(&e, e.visible_ts());
        drop(pin);
        let horizon = e.horizons().version;
        let installs_before = e.sync_stats.prune_installs.load(StdRelaxed);
        let mut installs = 0;
        let s = shared(&e);
        prune_pass(&e, horizon, || {
            installs += 1;
            let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
            let left = with_writer(&e, |w| {
                w.positions[0].dirty_values.get(&0).map(BTreeSet::len)
            });
            assert_eq!(
                root.position(0).dirty.contains(0),
                left.is_some(),
                "the row stays in D until its last code"
            );
            drop(root);
            assert!(check_superset(&e, e.visible_ts()));
        });
        let st = &e.sync_stats;
        assert_eq!(
            st.prune_installs.load(StdRelaxed) - installs_before,
            installs
        );
        assert!(st.max_prune_install.load(StdRelaxed) <= work_batch as u64);
        assert!(st.max_prune_containers.load(StdRelaxed) <= PRUNE_INSTALL_CONTAINERS);
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(
            root.position(0).dirty.is_empty(),
            "settled after the last code"
        );
        let holding: Vec<&Value> = root
            .position(0)
            .bitmaps
            .iter()
            .filter(|(_, b)| b.contains(0))
            .map(|(v, _)| v)
            .collect();
        assert_eq!(
            holding,
            vec![&Value::Int64(values)],
            "only the latest value"
        );
        drop(root);
        check_writer(&e);
        installs
    }

    /// The hot row with the code bound limiting (`work_batch = 7`).
    #[test]
    fn hot_row_prune_installs_are_bounded_in_codes() {
        for companions in [false, true] {
            let installs = hot_row(7, 300, companions);
            assert!(installs >= 301 / 7, "about values / 7 installs: {installs}");
        }
    }

    /// The hot row with the container bound limiting (`work_batch = 1 024`): each removal from
    /// a distinct value's bitmap copies one container, so about values / 64 installs.
    #[test]
    fn hot_row_prune_installs_are_bounded_in_containers() {
        let installs = hot_row(1_024, 2_000, true);
        assert!(
            installs >= 2_000 / PRUNE_INSTALL_CONTAINERS,
            "about values / 64 installs: {installs}"
        );
    }

    /// `ValueCodes` capacity: with a test cap of 4 codes the fifth distinct value fails the
    /// apply, which disconnects the index (the commit succeeds, the engine is not poisoned).
    #[test]
    fn exhausted_value_codes_disconnect_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let e = engine_with(EngineConfig {
            test: crate::TestHooks {
                max_index_codes: 4,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        attach(&e);
        for v in 0..4 {
            put(&e, v, v);
        }
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&e, 9, 9)));
        assert!(caught.is_ok(), "the commit succeeds");
        assert!(!e.poisoned());
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
        assert_eq!(e.index_stats.disconnects.load(StdRelaxed), 1);
        assert_eq!(
            e.begin()
                .get_by_pk(T, &[Value::Int64(9)])
                .unwrap()
                .unwrap()
                .1
                .values()[1],
            Value::Int64(9)
        );
    }

    /// The index task prunes a position when its D is large (`|D_p| > max(4 096, rows / 8)`,
    /// Phase 24b: per position), at the version
    /// horizon GC last pruned the authorities at, loaded fresh at every pass: here GC skipped
    /// the index (its maintenance mutex was held) after publishing the horizon. Below the
    /// trigger, and when nothing is prunable, the step is idle.
    #[test]
    fn the_index_task_prunes_a_large_dirty_set_at_the_version_horizon() {
        let e = engine(1_024);
        let rows = 5_000;
        {
            let mut tx = e.begin();
            for k in 0..rows {
                tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        attach(&e);
        let update = |e: &Engine, keys: std::ops::Range<i64>, cat: i64| {
            let mut tx = e.begin();
            for k in keys {
                let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
                tx.update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        };
        let dirty = |e: &Engine| {
            shared(e)
                .rep
                .covered(&e.locks, e.visible_ts())
                .unwrap()
                .position(0)
                .dirty
                .len()
        };
        update(&e, 0..100, 1);
        let held = e.read_at(e.visible_ts()).unwrap();
        update(&e, 100..rows, 1);
        assert_eq!(dirty(&e), rows as u64);
        let gc_without_the_index = |e: &Engine| {
            let mutex = e.rep_mutex(RepId::Index(I)).unwrap();
            let _busy = mutex.lock().unwrap();
            e.gc(); // publishes the version horizon, skips the busy index
        };
        gc_without_the_index(&e);
        assert_eq!(e.index_stats.prunes_busy.load(StdRelaxed), 1);
        assert_eq!(
            e.version_horizon.load(Ordering::Acquire),
            held.snapshot().read_ts.get()
        );
        // Only the 100 rows changed at or below the held horizon are prunable.
        assert_eq!(e.maintain(), crate::Step::Progress);
        assert_eq!(dirty(&e), (rows - 100) as u64);
        // `maintain()` also steps LSM storage (Phase 13b): settle it first.
        e.maintain_storage();
        assert_eq!(
            e.maintain(),
            crate::Step::Idle,
            "nothing more at this horizon"
        );
        assert!(check_superset(&e, held.snapshot().read_ts));
        drop(held);
        gc_without_the_index(&e);
        assert_eq!(e.maintain(), crate::Step::Progress, "the fresh horizon");
        assert_eq!(dirty(&e), 0);
        assert!(check_superset(&e, e.visible_ts()));
        check_writer(&e);
        // Below the trigger: no pass.
        update(&e, 0..100, 2);
        gc_without_the_index(&e);
        let passes = e.index_stats.size_prunes.load(StdRelaxed);
        e.maintain_storage();
        assert_eq!(e.maintain(), crate::Step::Idle);
        assert_eq!(e.index_stats.size_prunes.load(StdRelaxed), passes);
        assert_eq!(dirty(&e), 100);
    }

    /// Phase 22 item 0: `dirty_inserts` counts rows entering D, once per row until a prune
    /// settles it; a row already in D adds nothing.
    #[test]
    fn dirty_inserts_count_rows_entering_d() {
        let e = engine(1_024);
        put(&e, 1, 0);
        put(&e, 2, 0);
        attach(&e);
        let start = e.index_dirty_inserts(I).unwrap();
        put(&e, 1, 1);
        put(&e, 1, 2); // already in D
        assert_eq!(e.index_dirty_inserts(I), Some(start + 1));
        put(&e, 2, 1);
        delete(&e, 2); // already in D
        assert_eq!(e.index_dirty_inserts(I), Some(start + 2));
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_dirty_len(I), Some(0));
        put(&e, 1, 3); // left D, enters again
        assert_eq!(e.index_dirty_inserts(I), Some(start + 3));
        assert_eq!(e.index_dirty_inserts(IndexId::new(9)), None);
    }

    /// Phase 24 exit 1 (ADR 0031), on the reference, LSM and column-primary storages: random
    /// full-row updates and patches that keep or change `cat`, patches of another column,
    /// deletes, re-inserts, commits of one to three rows, read-only transactions pinned at
    /// past snapshots, and complete prune passes at the oldest pin. After every commit D,
    /// `dirty_inserts` and `unchanged_skips` equal a model of the rule (a row enters D only
    /// when its value changes, or on an insert or a delete; a row in D stays applied as
    /// before; a prune keeps the rows changed after its horizon and, with no pin, empties
    /// D), `check_writer` (with the full `check_rules`) passes, and at the visible snapshot
    /// and every pinned one the root covers the superset check passes and each value's
    /// lookup equals a filtered scan (review of items 1–2, M1). Seeds through
    /// `for_each_seed`, not proptest (spec note 4).
    #[test]
    fn dirty_on_change_matches_a_model_on_every_storage() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| {
                dirty_on_change_history(storage, seed, false);
            });
        }
    }

    /// Phase 24b (exit 1, M5: `apply_mutation`, `unchanged`, the build, the prune's keep-sets):
    /// the same model with the index **banded** at `[1]` (`cat` 0 is band 0, `cat` 1 and 2
    /// band 1, computed by the model's own comparison), created through `create_bitmap_index`
    /// (logged). A put or patch that keeps the band is skipped and counted even when `cat`
    /// changes; a crossing enters D; lookups by band equal a filtered scan.
    #[test]
    fn dirty_on_change_by_band_matches_a_model_on_every_storage() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| {
                dirty_on_change_history(storage, seed, true);
            });
        }
    }

    fn dirty_on_change_history(storage: crate::RowStorage, seed: u64, banded: bool) {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(seed)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        if banded {
            let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
            e.create_bitmap_index(
                "i",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                }],
            )
            .unwrap();
        } else {
            e.create_index("i", T, ColumnId::new(1)).unwrap();
        }
        attach(&e);
        // The model's code of a `cat`: the value, or its band (its own comparison).
        let code = |cat: i64| if banded { i64::from(cat >= 1) } else { cat };
        let codes = if banded { 0..2 } else { 0..3 };
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        // The model: key -> (RowId, cat) of live rows; D as sequence -> the timestamp of the
        // row's newest applied mutation; the counters.
        let mut live: BTreeMap<i64, (RowId, i64)> = BTreeMap::new();
        let mut d: BTreeMap<u64, Timestamp> = BTreeMap::new();
        let (mut inserts, mut skips) = (0_u64, 0_u64);
        let (inserts0, skips0) = (
            e.index_dirty_inserts(I).unwrap(),
            e.index_unchanged_skips(I).unwrap(),
        );
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        // Review of items 1–2 (M1): read-only transactions pinned at past snapshots, held
        // across commits and prunes; every snapshot the root still covers is checked.
        let mut pins: Vec<crate::Txn<'_>> = Vec::new();
        let (mut kept, mut changed, mut other, mut multi, mut checked_pins) = (0, 0, 0, 0, 0);
        for _ in 0..200 {
            let mut tx = e.begin();
            // One to three distinct keys per commit.
            let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..24_i64))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            multi += usize::from(keys.len() > 1);
            let mut applied: Vec<u64> = Vec::new();
            for k in keys {
                let cat = rng.random_range(0..3_i64);
                match (live.get(&k).copied(), rng.random_range(0..10)) {
                    (None, _) => {
                        let id = tx.insert(T, row(k, cat, 0)).unwrap();
                        live.insert(k, (id, cat));
                        applied.push(id.sequence);
                    }
                    (Some((id, _)), 0) => {
                        tx.delete(T, id).unwrap();
                        live.remove(&k);
                        applied.push(id.sequence);
                    }
                    (Some((id, _)), 1..=2) => {
                        // A patch of another column: never a change, never a counted skip.
                        tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(cat))])
                            .unwrap();
                        other += 1;
                    }
                    (Some((id, old)), n) => {
                        if n < 6 {
                            tx.update(T, id, row(k, cat, n)).unwrap();
                        } else {
                            tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                                .unwrap();
                        }
                        live.insert(k, (id, cat));
                        if d.contains_key(&id.sequence) {
                            applied.push(id.sequence); // a row in D is applied as before
                        } else if code(old) == code(cat) {
                            skips += 1;
                            kept += 1;
                        } else {
                            applied.push(id.sequence);
                            changed += 1;
                        }
                    }
                }
            }
            let ts = tx.commit().unwrap().unwrap();
            for seq in applied {
                if d.insert(seq, ts).is_none() {
                    inserts += 1;
                }
            }
            if pins.len() < 3 && rng.random_bool(0.1) {
                pins.push(e.begin_read_only());
            }
            if !pins.is_empty() && rng.random_bool(0.25) {
                pins.swap_remove(rng.random_range(0..pins.len()));
            }
            if rng.random_bool(0.2) {
                // A complete prune at the oldest pinned snapshot (the visible one without a
                // pin): D keeps every row changed after the horizon and only rows of the
                // model's D; with no pin it empties.
                let horizon = pins
                    .iter()
                    .map(|p| p.snapshot().read_ts)
                    .min()
                    .unwrap_or_else(|| e.visible_ts());
                prune_pass(&e, horizon, || {});
                let after: BTreeSet<u64> = with_writer(&e, |w| {
                    w.positions[0].dirty_values.keys().copied().collect()
                });
                assert!(
                    after.iter().all(|seq| d.contains_key(seq)),
                    "{storage:?} seed {seed}: D after the prune within the model's"
                );
                assert!(
                    d.iter()
                        .filter(|(_, t)| **t > horizon)
                        .all(|(seq, _)| after.contains(seq)),
                    "{storage:?} seed {seed}: rows changed after the horizon stay in D"
                );
                if pins.is_empty() {
                    assert!(after.is_empty(), "{storage:?} seed {seed}: D empties");
                }
                d.retain(|seq, _| after.contains(seq));
            }
            let dirty: BTreeSet<u64> = with_writer(&e, |w| {
                w.positions[0].dirty_values.keys().copied().collect()
            });
            assert_eq!(
                dirty,
                d.keys().copied().collect::<BTreeSet<_>>(),
                "{storage:?} seed {seed}: D"
            );
            assert_eq!(
                e.index_dirty_inserts(I).unwrap() - inserts0,
                inserts,
                "{storage:?} seed {seed}: dirty_inserts"
            );
            assert_eq!(
                e.index_unchanged_skips(I).unwrap() - skips0,
                skips,
                "{storage:?} seed {seed}: unchanged skips"
            );
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
            // Every pinned snapshot the root covers: superset and exactness outside D, and
            // each value's lookup equals a filtered scan at that snapshot.
            for pin in &pins {
                let at = pin.snapshot().read_ts;
                if !check_superset(&e, at) {
                    continue;
                }
                checked_pins += 1;
                let rows = pin.scan(T).unwrap();
                for v in codes.clone() {
                    let got: Vec<RowId> = pin
                        .index_lookup(I, &Value::Int64(v))
                        .unwrap()
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    let want: Vec<RowId> = rows
                        .iter()
                        .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if code(c) == v))
                        .map(|(id, _)| *id)
                        .collect();
                    assert_eq!(got, want, "{storage:?} seed {seed}: cat {v} at {at}");
                }
            }
        }
        assert!(
            kept >= 10 && changed >= 10 && other >= 10 && multi >= 50 && checked_pins >= 5,
            "{storage:?} seed {seed}: {kept} kept, {changed} changed, {other} other-column \
             patches, {multi} multi-row commits, {checked_pins} pinned checks"
        );
    }

    /// Phase 24b (exit 2, item 4b): a two-position index (`cat` banded at `[1]`, then `w`
    /// unbanded) against a model with one D per position, on every storage: each position
    /// applies only when its own code changes (a put, a patch naming its column, an insert or
    /// a delete); a patch of the other position's column leaves it untouched with nothing
    /// counted (review round 1 H2); the per-position dirty-insert and skip counters equal the
    /// model's; one apply per commit; `check_writer` and the superset rule hold per position,
    /// at the visible snapshot and at pins. Item 4c: each prune pass prunes every position,
    /// keeping in `D_p` exactly the rows the model allows (those changed after the horizon
    /// stay), and with no pin it empties every D.
    #[test]
    fn two_positions_match_a_model_of_one_dirty_set_each() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| two_position_history(storage, seed));
        }
    }

    #[allow(clippy::needless_range_loop)] // `p` indexes the model and the writer alike
    fn two_position_history(storage: crate::RowStorage, seed: u64) {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(seed)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                },
                nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
        attach(&e);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        // The model: key -> (RowId, [cat band, w]); per position D (sequence -> ts) and the
        // counters.
        let band = |cat: i64| i64::from(cat >= 1);
        let mut live: BTreeMap<i64, (RowId, [i64; 2])> = BTreeMap::new();
        let mut d: [BTreeMap<u64, Timestamp>; 2] = Default::default();
        let (mut inserts, mut skips) = ([0_u64; 2], [0_u64; 2]);
        let by_position = |e: &Engine| {
            let v = |x: Vec<u64>| [x[0], x[1]];
            (
                v(e.index_dirty_inserts_by_position(I).unwrap()),
                v(e.index_unchanged_skips_by_position(I).unwrap()),
            )
        };
        let (inserts0, skips0) = by_position(&e);
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        let mut pins: Vec<crate::Txn<'_>> = Vec::new();
        let (mut one_named, mut both, mut checked_pins, mut pruned) = (0, 0, 0, 0);
        for _ in 0..200 {
            let applies0 = e.index_stats.apply_commits.load(StdRelaxed);
            let mut tx = e.begin();
            let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..24_i64))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            // Per position, the rows the commit applies.
            let mut applied: [Vec<u64>; 2] = Default::default();
            for k in keys {
                let (cat, w) = (rng.random_range(0..3_i64), rng.random_range(0..3_i64));
                match (live.get(&k).copied(), rng.random_range(0..10)) {
                    (None, _) => {
                        let id = tx.insert(T, row(k, cat, w)).unwrap();
                        live.insert(k, (id, [band(cat), w]));
                        applied[0].push(id.sequence);
                        applied[1].push(id.sequence);
                    }
                    (Some((id, _)), 0) => {
                        tx.delete(T, id).unwrap();
                        live.remove(&k);
                        applied[0].push(id.sequence);
                        applied[1].push(id.sequence);
                    }
                    (Some((id, old)), n) => {
                        // 1–3: patch `cat` only; 4–6: patch `w` only; 7–9: a full put.
                        let new = match n {
                            1..=3 => {
                                tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                                    .unwrap();
                                one_named += 1;
                                [Some(band(cat)), None]
                            }
                            4..=6 => {
                                tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(w))])
                                    .unwrap();
                                one_named += 1;
                                [None, Some(w)]
                            }
                            _ => {
                                tx.update(T, id, row(k, cat, w)).unwrap();
                                both += 1;
                                [Some(band(cat)), Some(w)]
                            }
                        };
                        let mut codes = old;
                        for p in 0..2 {
                            let Some(code) = new[p] else {
                                continue; // not named: untouched, nothing counted
                            };
                            codes[p] = code;
                            if d[p].contains_key(&id.sequence) || old[p] != code {
                                applied[p].push(id.sequence);
                            } else {
                                skips[p] += 1;
                            }
                        }
                        live.insert(k, (id, codes));
                    }
                }
            }
            let ts = tx.commit().unwrap().unwrap();
            assert_eq!(
                e.index_stats.apply_commits.load(StdRelaxed) - applies0,
                1,
                "{storage:?} seed {seed}: one apply per commit"
            );
            for p in 0..2 {
                for seq in &applied[p] {
                    if d[p].insert(*seq, ts).is_none() {
                        inserts[p] += 1;
                    }
                }
            }
            if pins.len() < 3 && rng.random_bool(0.1) {
                pins.push(e.begin_read_only());
            }
            if !pins.is_empty() && rng.random_bool(0.25) {
                pins.swap_remove(rng.random_range(0..pins.len()));
            }
            if rng.random_bool(0.2) {
                let horizon = pins
                    .iter()
                    .map(|p| p.snapshot().read_ts)
                    .min()
                    .unwrap_or_else(|| e.visible_ts());
                prune_pass(&e, horizon, || {});
                // Item 4c: every position is pruned, each by its own batch and keep-sets.
                for p in 0..2 {
                    let after: BTreeSet<u64> = with_writer(&e, |w| {
                        w.positions[p].dirty_values.keys().copied().collect()
                    });
                    assert!(
                        after.iter().all(|seq| d[p].contains_key(seq)),
                        "{storage:?} seed {seed}: D_{p} after the prune within the model's"
                    );
                    assert!(
                        d[p].iter()
                            .filter(|(_, t)| **t > horizon)
                            .all(|(seq, _)| after.contains(seq)),
                        "{storage:?} seed {seed}: rows changed after the horizon stay in D_{p}"
                    );
                    if pins.is_empty() {
                        assert!(after.is_empty(), "{storage:?} seed {seed}: D_{p} empties");
                    }
                    d[p].retain(|seq, _| after.contains(seq));
                }
                pruned += 1;
            }
            for p in 0..2 {
                let dirty: BTreeSet<u64> = with_writer(&e, |w| {
                    w.positions[p].dirty_values.keys().copied().collect()
                });
                assert_eq!(
                    dirty,
                    d[p].keys().copied().collect::<BTreeSet<_>>(),
                    "{storage:?} seed {seed}: D_{p}"
                );
                // D_p's order: each row at its newest applied change.
                let since: BTreeMap<u64, Timestamp> =
                    with_writer(&e, |w| w.positions[p].dirty_since.clone());
                assert_eq!(since, d[p], "{storage:?} seed {seed}: dirty_since of D_{p}");
            }
            let (ins, sk) = by_position(&e);
            for p in 0..2 {
                assert_eq!(
                    ins[p] - inserts0[p],
                    inserts[p],
                    "{storage:?} seed {seed}: inserts {p}"
                );
                assert_eq!(
                    sk[p] - skips0[p],
                    skips[p],
                    "{storage:?} seed {seed}: skips {p}"
                );
            }
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
            for pin in &pins {
                checked_pins += usize::from(check_superset(&e, pin.snapshot().read_ts));
            }
        }
        assert!(
            one_named >= 30 && both >= 20 && checked_pins >= 5 && pruned >= 10,
            "{storage:?} seed {seed}: {one_named} one-column patches, {both} puts, \
             {checked_pins} pinned checks"
        );
    }

    /// Phase 24b (item 4c, spec "Prune"): the size trigger is per position, so the index task
    /// prunes only a position whose D is large (`D_w` above 4 096 rows, `D_cat` of three rows
    /// is left); a prune of a banded position under a pin keeps both bands of a row that
    /// crossed (its retained version's band), and after the pin only the latest band; an
    /// install raises the index-wide `lower`.
    #[test]
    fn prunes_run_per_position_with_their_own_trigger() {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(8)),
            EngineConfig {
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let rows = 4_200_i64;
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        for start in (0..rows).step_by(1_000) {
            let mut tx = e.begin();
            for k in start..(start + 1_000).min(rows) {
                tx.insert(T, row(k, 0, 0)).unwrap();
            }
            tx.commit().unwrap();
        }
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn::plain(ColumnId::new(1)),
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(bands),
                },
            ],
        )
        .unwrap();
        attach(&e);
        let pin = e.begin_read_only();
        // Every row's `w` crosses (0 → 20: band 0 → 1); three rows' `cat` changes.
        for start in (0..rows).step_by(1_000) {
            let mut tx = e.begin();
            for k in start..(start + 1_000).min(rows) {
                let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
                let cat = i64::from(k < 3);
                tx.update(T, rid, row(k, cat, 20)).unwrap();
            }
            tx.commit().unwrap();
        }
        let lens = |e: &Engine| {
            with_writer(e, |w| {
                w.positions
                    .iter()
                    .map(|p| p.dirty_values.len())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(lens(&e), [3, rows as usize]);
        let bits_of = |e: &Engine, seq: u64| {
            let root = shared(e).rep.covered(&e.locks, e.visible_ts()).unwrap();
            root.position(1)
                .bitmaps
                .iter()
                .filter(|(_, b)| b.contains(seq))
                .map(|(v, _)| v.clone())
                .collect::<Vec<_>>()
        };
        // Under the pin: the crossing rows keep the bits of both bands.
        prune_pass(&e, pin.snapshot().read_ts, || {});
        assert_eq!(bits_of(&e, 100), [Value::Int64(0), Value::Int64(1)]);
        assert_eq!(lens(&e), [3, rows as usize]);
        assert!(check_superset(&e, pin.snapshot().read_ts));
        drop(pin);
        // The index task at the version horizon: only `D_w` is above the trigger.
        let horizon = e.visible_ts();
        for t in e.tables() {
            while t.gc.prune(horizon, 2).more {}
        }
        e.version_horizon.store(horizon.get(), StdRelaxed);
        let size_prunes = e.index_stats.size_prunes.load(StdRelaxed);
        assert!(e.maintain_index(&shared(&e)));
        assert_eq!(e.index_stats.size_prunes.load(StdRelaxed), size_prunes + 1);
        assert_eq!(
            lens(&e),
            [3, 0],
            "position w pruned, cat left (below its trigger)"
        );
        assert_eq!(bits_of(&e, 100), [Value::Int64(1)], "only the latest band");
        let root = shared(&e).rep.covered(&e.locks, horizon).unwrap();
        assert_eq!(
            root.lower, horizon,
            "the install raised the index-wide lower"
        );
        drop(root);
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        // GC's pass prunes every position.
        prune_pass(&e, horizon, || {});
        assert_eq!(lens(&e), [0, 0]);
        check_writer(&e);
    }

    /// Phase 24b (exit 2, item 4b): a seven-position index (two banded) built by one scan
    /// (`build_rows_read` equals the table's visible rows), one apply per commit, and the
    /// per-position patch rule (review round 1 H2): a patch of `stock` on a row in `D_price`
    /// leaves `D_price`, the row's `dirty_since` and `dirty_by_ts` key at `price` and the
    /// `price` counters unchanged, live and through `replay_exact`.
    #[test]
    fn seven_positions_one_scan_one_apply_and_the_patch_rule() {
        let e =
            Engine::create(std::sync::Arc::new(SimVfs::new(7)), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        // id, brand, category, color, size, material, price, stock
        let names = [
            "id", "brand", "category", "color", "size", "material", "price", "stock",
        ];
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: names.iter().map(|n| col(n)).collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = |b: &[i64]| {
            nexdb_core::Bands::new(
                DataType::Int64,
                b.iter().map(|v| Value::Int64(*v)).collect(),
            )
            .unwrap()
        };
        let mut positions: Vec<nexdb_core::BitmapColumn> = (1..=5)
            .map(|c| nexdb_core::BitmapColumn::plain(ColumnId::new(c)))
            .collect();
        positions.push(nexdb_core::BitmapColumn {
            column: ColumnId::new(6),
            bands: Some(bands(&[100, 200])),
        });
        positions.push(nexdb_core::BitmapColumn {
            column: ColumnId::new(7),
            bands: Some(bands(&[1])),
        });
        let (price, stock) = (5, 6);
        let row = |k: i64, price: i64, stock: i64| {
            Row::new(
                [k, k % 3, k % 5, k % 7, k % 2, k % 4, price, stock]
                    .map(Value::Int64)
                    .to_vec(),
            )
        };
        for k in 0..40 {
            let mut tx = e.begin();
            tx.insert(T, row(k, 50 * k, k % 10)).unwrap();
            tx.commit().unwrap();
        }
        let read0 = e.index_stats.build_rows_read.load(StdRelaxed);
        e.create_bitmap_index("facets", T, &positions).unwrap();
        attach(&e);
        assert_eq!(
            e.index_stats.build_rows_read.load(StdRelaxed) - read0,
            40,
            "one build scan for seven positions"
        );
        check_writer(&e);
        // Key 1's price crosses (50 → 250: band 0 → 2) under a pin: D_price holds it.
        let pin = e.begin_read_only();
        let applies0 = e.index_stats.apply_commits.load(StdRelaxed);
        let mut tx = e.begin();
        let (rid, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
        tx.update_columns(T, rid, &[(ColumnId::new(6), Value::Int64(250))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(e.index_stats.apply_commits.load(StdRelaxed) - applies0, 1);
        let seq = rid.sequence;
        let at_price = |e: &Engine| {
            with_writer(e, |w| {
                (
                    w.positions[price].dirty_since.get(&seq).copied(),
                    w.root.positions[price]
                        .dirty_by_ts
                        .iter()
                        .map(|(k, ())| *k)
                        .collect::<Vec<_>>(),
                    w.positions[price].dirty_values.get(&seq).cloned(),
                )
            })
        };
        let dirty_lens = |e: &Engine| {
            with_writer(e, |w| {
                w.positions
                    .iter()
                    .map(|p| p.dirty_values.len())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0], "only D_price");
        let before = at_price(&e);
        let counters = |e: &Engine| {
            (
                e.index_dirty_inserts_by_position(I).unwrap(),
                e.index_unchanged_skips_by_position(I).unwrap(),
            )
        };
        let (ins0, sk0) = counters(&e);
        // A stock patch (1 → 8: the same band) on that row.
        let mut tx = e.begin();
        tx.update_columns(T, rid, &[(ColumnId::new(7), Value::Int64(8))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            at_price(&e),
            before,
            "D_price, dirty_since and dirty_by_ts unchanged"
        );
        let (ins1, sk1) = counters(&e);
        assert_eq!(ins1, ins0, "no row entered any D");
        assert_eq!(sk1[price], sk0[price], "no skip counted at price");
        assert_eq!(
            sk1[stock],
            sk0[stock] + 1,
            "the in-band stock patch skipped at stock"
        );
        assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0]);
        check_writer(&e);
        // The same rule in `replay_exact` (review of items 4a–4b): a stock patch replayed into
        // the attached writer leaves position price exactly as it was, by value (bitmaps, D,
        // dirty codes, latest values) and `dirty_since`, both for the row in `D_price` and for
        // a row outside it (key 2), while stock replays its crossing.
        let patch = |row_id: RowId, stock_value: i64| RowMutation {
            table: T,
            row_id,
            op: MutationOp::Patch {
                base_ts: e.visible_ts(),
                slots: vec![(ColumnId::new(7), Value::Int64(stock_value))],
            },
        };
        let (other, _) = e.begin().get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
        let record = CommitRecord {
            commit_ts: e.visible_ts().next(),
            txn_id: nexdb_core::TxnId::new(999),
            catalog_version: nexdb_core::CatalogVersion::new(1),
            mutations: vec![patch(rid, 0), patch(other, 0)],
        };
        with_writer(&e, |w| {
            let price_state = |w: &IndexWriter| {
                (
                    w.image_at(price, 64),
                    w.positions[price].dirty_since.clone(),
                )
            };
            let before = price_state(w);
            assert!(before.0.dirty.contains(&seq) && !before.0.dirty.contains(&other.sequence));
            w.replay_exact(&record, &[None, None]).unwrap();
            assert_eq!(price_state(w), before, "replay: price untouched");
            // Stock crossed to band 0 for both rows in the replay.
            for s in [seq, other.sequence] {
                assert_eq!(
                    w.image_at(stock, 64).latest.get(&s),
                    Some(&Value::Int64(0)),
                    "row {s}"
                );
            }
        });
        drop(pin);
    }

    /// Phase 24b (review of items 4a–4b): a two-position writer (`cat` banded at `[1]`, `w`)
    /// built at `Tb`, then `replay_exact` of every later commit (puts, deletes, inserts and
    /// patches of either column, without images) and the settle, equals a fresh build at
    /// `visible_ts` at both positions.
    #[test]
    fn two_positions_replay_and_settle_equal_a_fresh_build() {
        let vfs = std::sync::Arc::new(SimVfs::new(12));
        let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        for k in 0..10 {
            let mut tx = e.begin();
            tx.insert(T, row(k, k % 3, k % 4)).unwrap();
            tx.commit().unwrap();
        }
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                },
                nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
        let build = |e: &Engine, at: Timestamp| {
            let mut w = IndexBuild {
                shared: shared(e),
                stats: e.index_stats.clone(),
                limit: u32::MAX - 1,
            }
            .build(e, at)
            .unwrap();
            let w: &mut IndexWriter = w.as_any_mut().downcast_mut().unwrap();
            std::mem::replace(
                w,
                IndexWriter::new(shared(e), e.index_stats.clone(), T, 1, at),
            )
        };
        let tb = e.visible_ts();
        let mut w = build(&e, tb);
        let mut rng = ChaCha8Rng::seed_from_u64(12);
        for _ in 0..60 {
            let mut tx = e.begin();
            let k = rng.random_range(0..14_i64);
            match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                None => {
                    tx.insert(T, row(k, rng.random_range(0..3), rng.random_range(0..4)))
                        .unwrap();
                }
                Some((rid, _)) => match rng.random_range(0..4) {
                    0 => tx.delete(T, rid).unwrap(),
                    1 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(1), Value::Int64(rng.random_range(0..3)))],
                        )
                        .unwrap(),
                    2 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(2), Value::Int64(rng.random_range(0..4)))],
                        )
                        .unwrap(),
                    _ => tx
                        .update(
                            T,
                            rid,
                            row(k, rng.random_range(0..3), rng.random_range(0..4)),
                        )
                        .unwrap(),
                },
            }
            tx.commit().unwrap();
        }
        let records = nexdb_log::wal::read_wal(&*vfs, tb).unwrap().entries;
        for entry in &records {
            if let Record::Commit(c) = &entry.record {
                w.replay_exact(c, &vec![None; c.mutations.len()]).unwrap();
            }
        }
        let ts = e.visible_ts();
        let authority = e.table(T).unwrap().reader.clone();
        w.settle_loaded(&*authority, ts, 4, SettlePath::Auto)
            .unwrap();
        let fresh = build(&e, ts);
        for p in 0..2 {
            w.check_rules_at(p, 64);
            assert_eq!(w.image_at(p, 64), fresh.image_at(p, 64), "position {p}");
        }
    }

    /// Phase 24b item 6 (item 5's test, with the rule lifted; review round 2 L3): a logged
    /// index of two positions (`cat` banded at `[1]`, `w`) and a banded one-position index
    /// are persisted by a regular and a flushing checkpoint (kind 5 entries, `.idx` files),
    /// with rows of D under a pin; a help checkpoint writes no file (keeps or releases them);
    /// a crash reopen loads both from their files without a rebuild and replays the tail; the
    /// loaded and settled writers equal the row store at every position.
    #[test]
    fn multi_column_and_banded_index_files_load_at_open() {
        use nexdb_log::manifest::{DerivedState, RepKey};
        let vfs = SimVfs::new(14);
        let cfg = || EngineConfig {
            stream_capacity: 8,
            ..EngineConfig::default()
        };
        let e = Engine::create(std::sync::Arc::new(vfs.clone()), cfg()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        for k in 0..20 {
            put3(&e, k, k % 3, k % 4);
        }
        let bands = || nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        let (two, _) = e
            .create_bitmap_index(
                "two",
                T,
                &[
                    nexdb_core::BitmapColumn {
                        column: ColumnId::new(1),
                        bands: Some(bands()),
                    },
                    nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
                ],
            )
            .unwrap();
        assert_eq!(two, I);
        let (banded, _) = e
            .create_bitmap_index(
                "banded",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(bands()),
                }],
            )
            .unwrap();
        attach(&e);
        assert!(e.wait_for_index(banded, e.visible_ts(), std::time::Duration::from_secs(60)));
        let persisted = |e: &Engine, what: &str| {
            let m = e.current_manifest();
            for i in [two, banded] {
                assert!(
                    m.derived[&RepKey::Index(i)].persisted().is_some(),
                    "{what}: {i:?} {:?}",
                    m.derived[&RepKey::Index(i)]
                );
            }
            m
        };
        e.checkpoint().unwrap();
        persisted(&e, "regular");
        let pin = e.begin_read_only();
        for k in 0..10 {
            put3(&e, k, (k + 1) % 3, (k + 2) % 4);
        }
        e.checkpoint_flushing().unwrap();
        let m = persisted(&e, "flushing");
        assert!(
            with_writer(&e, |w| w
                .positions
                .iter()
                .all(|p| !p.dirty_values.is_empty())),
            "rows of D at both positions in the file"
        );
        drop(pin);
        // The help step documents the rule rather than tests it (code review of item 5): a
        // help checkpoint never writes a derived file, and the entry check below accepts
        // either outcome a checkpoint can leave (kept or released), so neither assertion of
        // this step can fail.
        let files = e.checkpoint_stats().index_bytes;
        for k in 10..15 {
            put3(&e, k, 0, 0);
        }
        assert!(
            e.try_checkpoint(|| true).unwrap().is_ok(),
            "a help checkpoint ran"
        );
        assert_eq!(
            e.checkpoint_stats().index_bytes,
            files,
            "help: no index file"
        );
        for i in [two, banded] {
            let now = &e.current_manifest().derived[&RepKey::Index(i)];
            assert!(
                *now == m.derived[&RepKey::Index(i)] || *now == DerivedState::RebuildRequired,
                "help: kept or released, {now:?}"
            );
        }
        e.checkpoint().unwrap();
        persisted(&e, "regular after help");
        for k in 15..30 {
            put3(&e, k, k % 3, 1);
        }
        drop(e);
        let e = Engine::open(std::sync::Arc::new(vfs.crash(2)), cfg()).unwrap();
        let r = e.recovery_report().clone();
        assert!(r.derived_rebuilt.is_empty(), "{:?}", r.derived_rebuilt);
        for i in [two, banded] {
            assert!(
                r.derived_loaded.contains(&RepKey::Index(i)),
                "{i:?}: {:?}",
                r.derived_loaded
            );
        }
        assert!(r.replayed > 0, "the tail replayed into the loaded writers");
        attach(&e);
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
    }

    fn put3(e: &EngineInner, k: i64, cat: i64, w: i64) {
        let mut tx = e.begin();
        let row = Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)]);
        match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
            Some((rid, _)) => tx.update(T, rid, row).unwrap(),
            None => {
                tx.insert(T, row).unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Phase 24b item 4a: a root's heap bytes are the sum of its positions', a position's
    /// count its maps as one index's did, and a published root shares its positions with
    /// the writer until the writer's next write copies them (the published one unchanged).
    #[test]
    fn root_heap_bytes_are_counted_per_position() {
        let e = engine(4);
        for k in 0..50 {
            put(&e, k, k % 5);
        }
        attach(&e);
        let pin = e.begin_read_only();
        put(&e, 1, 4);
        let root = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
        let one = root.position(0).heap_bytes();
        assert!(one > 0);
        let slot = std::mem::size_of::<PositionRoot>();
        assert_eq!(root.heap_bytes(), slot + one);
        let two = IndexRoot {
            positions: vec![root.position(0).clone(), PositionRoot::default()].into(),
            lower: root.lower,
            rows: root.rows,
        };
        assert_eq!(
            two.heap_bytes(),
            2 * slot + one + PositionRoot::default().heap_bytes()
        );
        assert_eq!(IndexRoot::empty(3, Timestamp::ZERO).positions.len(), 3);
        // The published root keeps its bits after the writer's next commit.
        let before: Vec<u64> = root
            .position(0)
            .bitmaps
            .get(&Value::Int64(4))
            .unwrap()
            .iter()
            .collect();
        put(&e, 2, 4);
        let after: Vec<u64> = root
            .position(0)
            .bitmaps
            .get(&Value::Int64(4))
            .unwrap()
            .iter()
            .collect();
        assert_eq!(before, after, "a published root is never written");
        let now = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(
            now.position(0)
                .bitmaps
                .get(&Value::Int64(4))
                .unwrap()
                .contains(2)
        );
        drop(pin);
    }

    /// A banded index `i` on `cat` at `bounds` through `create_bitmap_index` (logged), attached.
    fn banded_engine(storage: crate::RowStorage, bounds: &[i64]) -> Engine {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(5)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = nexdb_core::Bands::new(
            DataType::Int64,
            bounds.iter().map(|b| Value::Int64(*b)).collect(),
        )
        .unwrap();
        let (i, _) = e
            .create_bitmap_index(
                "i",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                }],
            )
            .unwrap();
        assert_eq!(i, I);
        e
    }

    /// Phase 24b (exit 1, M5): every read site of a banded index takes the band. The build
    /// equals a band oracle (the test's own bound search); a dirty row is rechecked by band
    /// (`dirty_matches`), an own image is matched by band (`own_matches`), the facet counts
    /// and the scan paths (`lookup_by_scan`, `facets_by_scan`) count bands; a value that is
    /// not a band number of the index is `TypeMismatch`; a prune keeps exactly the bits of
    /// the bands its keep-sets hold (`row_keeps_bounded`), on every storage.
    #[test]
    fn banded_reads_and_prunes_take_the_band() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            let e = banded_engine(storage, &[3, 7]);
            // The oracle: the number of bounds ≤ cat.
            let band = |cat: i64| [3, 7].iter().filter(|b| **b <= cat).count() as i64;
            for k in 0..12 {
                put(&e, k, k);
            }
            attach(&e);
            let oracle = |rows: &[(RowId, Row)]| {
                let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
                for (_, r) in rows {
                    let Value::Int64(c) = r.values()[1] else {
                        unreachable!()
                    };
                    *counts.entry(Value::Int64(band(c))).or_default() += 1;
                }
                counts.into_iter().collect::<Vec<_>>()
            };
            let image = with_writer(&e, |w| w.image(64));
            for (v, seqs) in &image.bitmaps {
                let Value::Int64(b) = v else { unreachable!() };
                assert_eq!(
                    seqs.iter().map(|s| band(*s as i64)).collect::<Vec<_>>(),
                    vec![*b; seqs.len()],
                    "{storage:?}: the build by band"
                );
            }
            assert_eq!(image.bitmaps.len(), 3, "{storage:?}");
            check_writer(&e);
            // A crossing (key 1: band 0 → 2) and an in-band change (key 4: 4 → 6, band 1).
            let pin = e.begin_read_only();
            put(&e, 1, 9);
            put(&e, 4, 6);
            assert_eq!(
                e.index_dirty_len(I),
                Some(1),
                "{storage:?}: only the crossing"
            );
            assert_eq!(e.index_unchanged_skips(I), Some(1), "{storage:?}");
            let tx = e.begin();
            let ids =
                |rows: Vec<(RowId, Row)>| rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
            let scan = tx.scan(T).unwrap();
            for b in 0..3 {
                let want: Vec<RowId> = scan
                    .iter()
                    .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if band(c) == b))
                    .map(|(id, _)| *id)
                    .collect();
                // Key 1 is dirty with bits for bands 0 and 2: the recheck keeps it in band 2.
                assert_eq!(
                    ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                    want,
                    "{storage:?} band {b}"
                );
                assert_eq!(
                    ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                    want,
                    "{storage:?}"
                );
            }
            assert_eq!(tx.facet_counts(I).unwrap(), oracle(&scan), "{storage:?}");
            drop(tx);
            // Own images: key 2 moves to band 2, key 11 to band 0, key 20 is new in band 1.
            let mut tx = e.begin();
            for (k, cat) in [(2, 8), (11, 0), (20, 5)] {
                match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                    Some((rid, _)) => tx
                        .update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                        .unwrap(),
                    None => {
                        tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                            .unwrap();
                    }
                }
            }
            let scan = tx.scan(T).unwrap();
            assert_eq!(
                tx.facet_counts(I).unwrap(),
                oracle(&scan),
                "{storage:?}: own"
            );
            assert_eq!(
                tx.facets_by_scan(I).unwrap(),
                oracle(&scan),
                "{storage:?}: own scan"
            );
            for b in 0..3 {
                assert_eq!(
                    ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                    ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                    "{storage:?}: own band {b}"
                );
            }
            // Not a band number of the index.
            for bad in [Value::Int64(3), Value::Int64(-1), Value::text("x")] {
                assert!(
                    matches!(tx.index_lookup(I, &bad), Err(Error::TypeMismatch { .. })),
                    "{storage:?}: {bad:?}"
                );
            }
            drop(tx);
            // The prune: under the pin, key 1's band-0 bit is kept (its retained version is
            // in band 0); after the pin, it goes and key 1 leaves D.
            prune_pass(&e, pin.snapshot().read_ts, || {});
            let bits_of_1 = |e: &Engine| {
                with_writer(e, |w| {
                    w.image(64)
                        .bitmaps
                        .iter()
                        .filter(|(_, s)| s.contains(&1))
                        .map(|(v, _)| v.clone())
                        .collect::<Vec<_>>()
                })
            };
            assert_eq!(
                bits_of_1(&e),
                [Value::Int64(0), Value::Int64(2)],
                "{storage:?}"
            );
            drop(pin);
            prune_pass(&e, e.visible_ts(), || {});
            assert_eq!(bits_of_1(&e), [Value::Int64(2)], "{storage:?}");
            assert_eq!(e.index_dirty_len(I), Some(0), "{storage:?}");
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
        }
    }

    /// Phase 24b (exit 1, M5: `IndexShared::default`): a column added with a default and then
    /// banded gives the rows stored before the `ADD` (short rows) the default's band.
    #[test]
    fn short_rows_take_the_default_s_band() {
        let e =
            Engine::create(std::sync::Arc::new(SimVfs::new(6)), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        for k in 0..4 {
            let mut tx = e.begin();
            tx.insert(T, Row::new(vec![Value::Int64(k)])).unwrap();
            tx.commit().unwrap();
        }
        let (n, _) = e.add_column(T, col("n"), Value::Int64(7)).unwrap();
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(5)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[nexdb_core::BitmapColumn {
                column: n,
                bands: Some(bands),
            }],
        )
        .unwrap();
        assert_eq!(
            shared(&e).default_codes[0],
            Value::Int64(1),
            "7 is in band 1"
        );
        attach(&e);
        let mut tx = e.begin();
        tx.insert(T, Row::new(vec![Value::Int64(9), Value::Int64(2)]))
            .unwrap();
        tx.commit().unwrap();
        let tx = e.begin_read_only();
        let count = |b: i64| tx.index_lookup(I, &Value::Int64(b)).unwrap().len();
        assert_eq!((count(0), count(1)), (1, 4));
        assert_eq!(
            tx.facet_counts(I).unwrap(),
            [(Value::Int64(0), 1), (Value::Int64(1), 4)]
        );
    }

    /// Phase 24 exit 1, the listed cases one by one (reference storage): a put keeping the
    /// value leaves D, the codes and `dirty_inserts` alone and counts a skip; a value change
    /// enters D; a put keeping the value of a row already in D is applied as before (no
    /// skip, the row moves in D's order); a delete and a re-insert enter D.
    #[test]
    fn unchanged_puts_leave_the_dirty_set_alone() {
        let e = engine_with(EngineConfig {
            row_storage: crate::RowStorage::Reference,
            ..EngineConfig::default()
        });
        put(&e, 1, 5);
        put(&e, 2, 6);
        attach(&e);
        let counts = |e: &Engine| {
            (
                e.index_dirty_len(I).unwrap(),
                e.index_dirty_inserts(I).unwrap(),
                e.index_unchanged_skips(I).unwrap(),
            )
        };
        let (d0, i0, s0) = counts(&e);
        assert_eq!(d0, 0, "built clean");
        put(&e, 1, 5); // same value, outside D
        assert_eq!(counts(&e), (0, i0, s0 + 1));
        check_writer(&e);
        put(&e, 1, 7); // changes
        assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
        let since = |e: &Engine| {
            with_writer(e, |w| {
                w.positions[0]
                    .dirty_since
                    .values()
                    .copied()
                    .collect::<Vec<_>>()
            })
        };
        let before = since(&e);
        let ts = put(&e, 1, 7); // same value, already in D: applied as before
        assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
        assert_eq!(since(&e), vec![ts], "moved to its newest change");
        assert_ne!(before, vec![ts]);
        delete(&e, 2);
        assert_eq!(counts(&e), (2, i0 + 2, s0 + 1));
        put(&e, 2, 6); // a re-insert (a new row) always changes
        assert_eq!(counts(&e), (3, i0 + 3, s0 + 1));
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        assert_eq!(e.index_unchanged_skips(IndexId::new(9)), None);
    }

    /// A panic in a prune install (after it removed a bit from its private root) disconnects
    /// the index like a failed apply: the engine is not poisoned, the index has an empty root
    /// and its task rebuilds it exactly.
    /// Phase 13b item 1: an authority read error in the keep-set capture ends the prune pass
    /// (`prune_read_errors`): nothing is installed, the index stays attached and exact, the
    /// engine is not poisoned, GC runs; the next pass after the fault prunes as usual.
    #[test]
    fn a_read_error_ends_an_index_prune_pass() {
        let faults = crate::testing::ReadFaults::new("t");
        let e = engine_with(EngineConfig {
            stream_capacity: 8,
            test: crate::TestHooks {
                read_faults: Some(faults.clone()),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        put(&e, 2, 2);
        let dirty = e.index_dirty_len(I).unwrap();
        assert!(dirty >= 1);
        faults.fail_reads(true);
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_stats.prune_read_errors.load(StdRelaxed), 1);
        assert_eq!(e.index_dirty_len(I), Some(dirty), "nothing installed");
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
        e.gc();
        assert!(!e.poisoned());
        faults.fail_reads(false);
        check_superset(&e, e.visible_ts());
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_dirty_len(I), Some(0), "settled rows left D");
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    #[test]
    fn a_panic_in_a_prune_install_disconnects_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let e = engine(1_024);
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        with_writer(&e, |w| w.install_panic = true);
        e.gc();
        assert!(!e.poisoned());
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
        assert!(matches!(&*shared(&e).rep.root.load(&e.locks), Root::Empty));
        assert_eq!(e.sync_stats.disconnects.load(StdRelaxed), 1);
        put(&e, 2, 2); // commits keep working
        assert_eq!(e.maintain(), crate::Step::Progress); // schedules the rebuild
        while shared(&e).rep.lifecycle() != Lifecycle::Attached {
            std::thread::yield_now(); // the 10 ms backoff on the system clock
            e.maintain();
        }
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    /// Phase 11 exit criterion 5 (index): a panic injected after the first path copy of an
    /// index apply leaves the commit durable and visible, the engine not poisoned, the authority
    /// exact; the index is `Disconnected` with an empty root (its old root freed once the last
    /// reader drops it), forced queries wait `reattach_wait` (`SimClock`) and then return
    /// `NotCovered`, the scan path answers; it is rebuilt after the backoff and answers exactly.
    #[test]
    #[allow(clippy::disallowed_methods)] // ADR 0011: a real thread blocks in the forced wait
    fn panic_injection_disconnects_and_rebuilds_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let clock = crate::SimClock::new();
        let e = engine_with(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                inject_rep_panic: Some((RepId::Index(I), Timestamp::new(6))),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        put(&e, 1, 0);
        put(&e, 2, 1);
        attach(&e);
        let before = put(&e, 3, 1);
        let reader = shared(&e).rep.covered(&e.locks, before).unwrap();
        let old = std::sync::Arc::downgrade(reader.arc());
        let ts = {
            let mut tx = e.begin();
            for k in [4, 5] {
                tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(2)]))
                    .unwrap();
            }
            tx.commit().unwrap().unwrap()
        };
        assert_eq!(ts, Timestamp::new(6), "the hooked commit");
        assert!(!e.poisoned());
        assert_eq!(e.visible_ts(), ts);
        assert_eq!(
            e.begin().scan(T).unwrap().len(),
            5,
            "the authority is exact"
        );
        let s = shared(&e);
        assert_eq!(s.rep.lifecycle(), Lifecycle::Disconnected);
        assert_eq!(
            s.rep.applied(),
            before,
            "coverage never includes the failed commit"
        );
        assert!(matches!(&*s.rep.root.load(&e.locks), Root::Empty));
        assert!(
            reader
                .position(0)
                .bitmaps
                .get(&Value::Int64(1))
                .unwrap()
                .contains(2)
        );
        assert!(old.upgrade().is_some(), "a reader finishes on its root");
        drop(reader);
        assert!(
            old.upgrade().is_none(),
            "the old root is freed with its last reader"
        );
        // A forced query waits for the re-attach until `reattach_wait` passes on the clock.
        let forced = std::thread::scope(|scope| {
            let query = scope.spawn(|| e.begin_read_only().index_lookup(I, &Value::Int64(2)));
            while !query.is_finished() {
                clock.advance(std::time::Duration::from_millis(50));
                s.rep.notify();
                std::thread::yield_now();
            }
            query.join().unwrap()
        });
        assert!(matches!(
            forced,
            Err(Error::NotCovered { coverage: None, .. })
        ));
        // The automatic planner's variants do not wait (the clock is not advanced here: a
        // wait would never end; code review of items 6 and 7, finding 5).
        let tx = e.begin_read_only();
        assert!(matches!(
            tx.try_index_lookup(I, &Value::Int64(2)),
            Err(Error::NotCovered { coverage: None, .. })
        ));
        // The scan's no-wait path (the deleted `Txn::try_index_scan` had no production caller;
        // review of items 4-6).
        assert!(matches!(
            tx.index_scan_unguarded(I, &Value::Int64(2), &[ColumnId::ZERO], false),
            Err(Error::NotCovered { coverage: None, .. })
        ));
        assert_eq!(tx.lookup_by_scan(I, &Value::Int64(2)).unwrap().len(), 2);
        drop(tx);
        // The task schedules the rebuild after the backoff (10 ms), then rebuilds.
        assert_eq!(e.maintain(), crate::Step::Progress);
        assert_eq!(s.rep.lifecycle(), Lifecycle::Registered);
        // `maintain()` also steps LSM storage (Phase 13b), which may have work of its own:
        // settle it first.
        e.maintain_storage();
        assert_eq!(e.maintain(), crate::Step::Idle, "backing off");
        clock.advance(std::time::Duration::from_millis(10));
        attach(&e);
        let tx = e.begin_read_only();
        for v in 0..3 {
            let v = Value::Int64(v);
            assert_eq!(
                tx.index_lookup(I, &v).unwrap(),
                tx.lookup_by_scan(I, &v).unwrap()
            );
        }
        assert_eq!(tx.facet_counts(I).unwrap(), tx.facets_by_scan(I).unwrap());
        drop(tx);
        check_writer(&e);
        assert_eq!(e.index_stats.builds.load(StdRelaxed), 2);
    }

    /// Phase 11 exit criterion 2 (index): a reader holding an index root does not delay 10 000
    /// commits and GC prunes (no lock is held while it reads); its root still answers its
    /// snapshot, and the `Index` lock class records root-cell holds only (no work).
    #[test]
    fn a_parked_reader_does_not_delay_commits_or_prunes() {
        let e = engine_with(EngineConfig {
            lock_stats: true,
            ..EngineConfig::default()
        });
        for k in 0..10 {
            put(&e, k, k % 3);
        }
        attach(&e);
        let pin = e.begin_read_only();
        let at = pin.snapshot().read_ts;
        let parked = shared(&e).rep.covered(&e.locks, at).unwrap();
        let expected: Vec<(Value, u64)> = parked
            .position(0)
            .bitmaps
            .iter()
            .map(|(v, b)| (v.clone(), b.len()))
            .collect();
        drop(pin);
        for i in 0..10_000 {
            put(&e, i % 10, i % 7);
            if i % 1_000 == 0 {
                e.gc();
            }
        }
        e.gc();
        assert!(
            e.sync_stats.prune_installs.load(StdRelaxed) > 0,
            "prunes installed"
        );
        let now: Vec<(Value, u64)> = parked
            .position(0)
            .bitmaps
            .iter()
            .map(|(v, b)| (v.clone(), b.len()))
            .collect();
        assert_eq!(now, expected, "the parked root is immutable");
        drop(parked);
        let index = e
            .lock_stats()
            .into_iter()
            .find(|(c, _)| *c == LockClass::Index)
            .unwrap()
            .1;
        assert!(index.count > 10_000, "root-cell holds: {}", index.count);
        assert_eq!(index.max_work, 0, "root-cell holds report no work");
    }

    /// The global bit count (code review of item 4, L4): in an index with more values than
    /// the per-row check walks ([`ROW_CHECK_VALUES`]), an extra bit of one row is caught when
    /// any later row is touched.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "total bits")]
    fn the_global_bit_count_catches_an_extra_bit_in_a_large_index() {
        let e = engine(64);
        attach(&e);
        let values = i64::try_from(ROW_CHECK_VALUES).unwrap() + 44;
        for key in 0..values {
            put(&e, key, key);
        }
        let ts = put(&e, 1, 1_000);
        with_writer(&e, |w| {
            assert!(w.root.positions[0].bitmaps.len() > ROW_CHECK_VALUES);
            assert_eq!(w.positions[0].bits, w.positions[0].expected_bits);
            // Row 0 (clean, value 0) gains a bit for value 5 behind the writer's back.
            insert_bit(
                &mut position_mut(&mut w.root.positions, 0).bitmaps,
                &Value::Int64(5),
                0,
            );
            w.positions[0].bits += 1;
            // Touching row 1 (its row check alone cannot see row 0) trips the global count.
            let m = RowMutation {
                table: T,
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::Int64(7)])),
            };
            w.apply_mutation(ts.next(), &Applied::insert(&m));
        });
    }

    /// Phase 25b exit 12 (decision-log rows 26 and 35(d)): the index half of the deleted
    /// projection test `swaps_install_under_saturation`. W = 16 unpaced writers commit 100-row
    /// updates of `t` and one writer 300-row updates (more than `work_batch` = 64 entries per
    /// commit), on the reference authority (with tiny LSM memtables the writers would mostly
    /// wait in the write stall). Under that load an index on `t.k` and one on `u.g` attach
    /// through the handover. Two churn writers then change `g` of the same 100 rows of `u` on
    /// every commit, so GC's prune installs run against commits that change the very rows they
    /// install (`prune_rows_skipped`), with committers yielding to the waiting install
    /// (maintenance priority).
    ///
    /// The progress bound counts rounds per phase, not time (spec note 19): at most 10 000
    /// `maintain()` rounds to each attach, and at most 10 000 `gc()` rounds to the first prune
    /// install, one round per newly visible commit. The deleted test's 10-s wall clock,
    /// started with the whole test, failed under machine load (row 26); a 60-s wall clock
    /// stays only as a hang guard.
    #[test]
    #[allow(clippy::disallowed_methods)] // ADR 0011: real threads and a hang guard in a test
    fn prune_installs_under_saturation() {
        const KEYS: i64 = 16 * 100 + 300;
        const ROUNDS: u32 = 10_000;
        const HANG: std::time::Duration = std::time::Duration::from_secs(60);
        let started = std::time::Instant::now();
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(1)),
            EngineConfig {
                row_storage: crate::RowStorage::Reference,
                test: crate::TestHooks {
                    work_batch: 64,
                    ..crate::TestHooks::default()
                },
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let int = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let table = |name: &str, value: &str| {
            e.create_table(TableDefInput {
                name: name.to_owned(),
                columns: vec![int("k"), int(value)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap()
            .0
        };
        let (t, u) = (table("t", "v"), table("u", "g"));
        let pair = |a: i64, b: i64| Row::new(vec![Value::Int64(a), Value::Int64(b)]);
        let mut tx = e.begin();
        for k in 0..KEYS {
            tx.insert(t, pair(k, 0)).unwrap();
        }
        let u_ids: Vec<RowId> = (0..100)
            .map(|k| tx.insert(u, pair(k, 0)).unwrap())
            .collect();
        tx.commit().unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut writers: Vec<_> = (0..17i64)
            .map(|w| {
                let (inner, done) = (e.inner.clone(), done.clone());
                std::thread::spawn(move || {
                    let keys = if w < 16 {
                        w * 100..(w + 1) * 100
                    } else {
                        1_600..KEYS
                    };
                    let mut v = 0;
                    while !done.load(StdRelaxed) {
                        let mut tx = inner.begin();
                        for k in keys.clone() {
                            if let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                                tx.update(t, id, pair(k, v)).unwrap();
                            }
                        }
                        let _ = tx.commit();
                        v += 1;
                    }
                })
            })
            .collect();
        while e.visible_ts().get() < 200 {
            assert!(
                started.elapsed() < HANG,
                "hang guard: the writers did not start"
            );
            std::thread::yield_now();
        }
        // Each phase gets `ROUNDS` rounds of its own; the wall clock is a hang guard only.
        let mut rounds = Vec::new();
        let mut phase = |what: &'static str, mut round: Box<dyn FnMut() -> bool + '_>| {
            let mut n = 0u32;
            while !round() {
                n += 1;
                assert!(
                    n <= ROUNDS,
                    "{what}: no progress in {ROUNDS} rounds under saturation"
                );
                assert!(
                    started.elapsed() < HANG,
                    "hang guard: {what} after {n} rounds"
                );
                std::thread::yield_now();
            }
            rounds.push((what, n));
        };
        let (i, _) = e.create_index("i", t, ColumnId::ZERO).unwrap();
        phase(
            "attach of i",
            Box::new(|| {
                e.maintain();
                e.index_lifecycle(i) == Some(Lifecycle::Attached)
            }),
        );
        let (iu, _) = e.create_index("iu", u, ColumnId::new(1)).unwrap();
        phase(
            "attach of iu",
            Box::new(|| {
                e.maintain();
                e.index_lifecycle(iu) == Some(Lifecycle::Attached)
            }),
        );
        for w in 0..2_usize {
            let (inner, done) = (e.inner.clone(), done.clone());
            let ids = u_ids[w * 50..(w + 1) * 50].to_vec();
            writers.push(std::thread::spawn(move || {
                let mut g = 0;
                while !done.load(StdRelaxed) {
                    g += 1;
                    let mut tx = inner.begin();
                    for id in &ids {
                        tx.update_columns(u, *id, &[(ColumnId::new(1), Value::Int64(g % 7))])
                            .unwrap();
                    }
                    let _ = tx.commit();
                }
            }));
        }
        let skipped = e.index_stats.prune_rows_skipped.load(StdRelaxed);
        let installs = e.sync_stats.prune_installs.load(StdRelaxed);
        phase(
            "first prune install",
            Box::new(|| {
                // One round per newly visible commit: the count measures progress in the
                // writers' commits, not in how fast this thread can call `gc()`.
                let seen = e.visible_ts();
                e.gc();
                while e.visible_ts() == seen && started.elapsed() < HANG {
                    std::thread::yield_now();
                }
                e.sync_stats.prune_installs.load(StdRelaxed) > installs
            }),
        );
        done.store(true, StdRelaxed);
        for w in writers {
            w.join().unwrap();
        }
        let st = &e.sync_stats;
        let stat = |c: &std::sync::atomic::AtomicU64| c.load(StdRelaxed);
        eprintln!(
            "rounds {rounds:?}; attaches {}, attach retries {}, forced attaches {} (max {} \
             mutations), priority waits {}, prune installs {}, prune rows skipped under the \
             churn {}; {:?}",
            stat(&st.attaches),
            stat(&st.attach_retries),
            stat(&st.forced_attaches),
            stat(&st.max_forced_attach_mutations),
            stat(&st.priority_waits),
            stat(&st.prune_installs),
            e.index_stats.prune_rows_skipped.load(StdRelaxed) - skipped,
            started.elapsed(),
        );
        assert!(stat(&st.attaches) >= 2, "both indexes attached");
        assert_eq!(stat(&st.disconnects), 0);
        // A forced attach applies at most 4 N mutations under the commit section.
        assert!(stat(&st.max_forced_attach_mutations) <= 4 * 64);
        let tx = e.begin_read_only();
        for (index, value) in [(i, 7), (i, KEYS - 1), (iu, 3), (iu, 0)] {
            assert_eq!(
                tx.index_lookup(index, &Value::Int64(value)).unwrap(),
                tx.lookup_by_scan(index, &Value::Int64(value)).unwrap(),
                "index {index:?} at {value}"
            );
        }
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
pub(crate) mod loom_tests {
    use super::*;
    use crate::catalog::{CatalogEntry, CatalogSnapshot};
    use crate::reference::RefAuthority;
    use crate::sync::{AtomicU64, Mutex, lock};
    use nexdb_core::{CatalogVersion, ColumnDef, ColumnId, DataType, TableDef, TxnId};
    use nexdb_log::CommitRecord;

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
    /// the commit section holding the index writer (a loom mutex), `visible_ts`, and the
    /// index's shared state.
    pub(crate) struct Model {
        pub store: CatalogSnapshot,
        pub section: Mutex<IndexWriter>,
        pub visible: AtomicU64,
        pub shared: Arc<IndexShared>,
        pub locks: LockStats,
    }

    impl Model {
        /// `Txn::publish`'s order under the section: authority apply, synchronous apply (root,
        /// then `applied`), then `visible_ts`.
        pub fn commit(&self, ts: u64, cat: &str) {
            let mut writer = lock(&self.section);
            let record = commit(ts, cat);
            self.store.apply_test_commit(&record);
            let record = Record::Commit(record);
            let mut retired = Retired::default();
            let images = vec![None; 1];
            writer.apply(&record, &images, &self.locks, &mut retired);
            writer.advance(Timestamp::new(ts));
            self.visible.store(ts, Ordering::Release);
            drop(writer);
            drop(retired);
        }

        /// Phase 24b: a commit of row 0 = `row` at `ts`, in [`Self::commit`]'s order.
        pub fn commit_row(&self, ts: u64, row: Row) {
            let mut writer = lock(&self.section);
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
            let mut retired = Retired::default();
            writer.apply(&record, &[None], &self.locks, &mut retired);
            writer.advance(Timestamp::new(ts));
            self.visible.store(ts, Ordering::Release);
            drop(writer);
            drop(retired);
        }

        /// One prune install step at `horizon`: the batch from a root, the keep-sets from the
        /// authority (no lock held), the install under the section.
        pub fn prune(&self, horizon: Timestamp) {
            let _selected = self.prune_position(0, horizon);
        }

        /// [`Self::prune`] of position `p` (Phase 24b). Returns the rows its batch selected.
        pub fn prune_position(&self, p: usize, horizon: Timestamp) -> usize {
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
            let keeps =
                row_keeps_bounded(&*self.store.table(T).gc, &self.shared, p, horizon, &seqs, 8)
                    .unwrap();
            let mut writer = lock(&self.section);
            let mut retired = Retired::default();
            let (_, done) = writer.install_prune(
                p,
                horizon,
                &batch[..keeps.examined],
                &keeps,
                PruneCursor::default(),
                8,
                PRUNE_INSTALL_CONTAINERS,
            );
            if done.changed {
                writer.publish(&self.locks, &mut retired);
            }
            drop(writer);
            drop(retired);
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
                .map(|row| self.shared.row_code(p, &row).into_owned())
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
            vec![nexdb_core::BitmapColumn::plain(ColumnId::new(1))],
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
        positions: Vec<nexdb_core::BitmapColumn>,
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
            kind: nexdb_core::IndexKind::Bitmap { columns: positions },
        };
        let shared = Arc::new(IndexShared::new(def, defaults));
        let locks = LockStats::default();
        let mut writer = IndexWriter::new(
            shared.clone(),
            std::sync::Arc::default(),
            T,
            u32::MAX - 1,
            Timestamp::new(2),
        );
        writer.load(0, &first);
        writer.attach(&locks, &mut Retired::default(), Timestamp::new(2));
        Arc::new(Model {
            store,
            section: Mutex::new(writer),
            visible: AtomicU64::new(2),
            shared,
            locks,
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
            let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
            let row = |cat: &str, n: i64| {
                Row::new(vec![Value::Int64(0), Value::text(cat), Value::Int64(n)])
            };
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
                    nexdb_core::BitmapColumn::plain(ColumnId::new(1)),
                    nexdb_core::BitmapColumn {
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
            let skipped = lock(&model.section)
                .stats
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
}
