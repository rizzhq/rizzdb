//! Tree-level tests and GC termination: random puts and tombstones in both trees, freezes,
//! stepped flushes and compactions (merge, trivial move, GC rewrite, push-down) at random points
//! with random horizons. After every install the source order invariant holds, every point read
//! and merge scan at every `T ≥ H` equals a model of versions, the physical entries are exactly
//! what the drop rules allow, and every finished flush and compaction wrote exactly the rule's
//! output of its inputs. Every step reads at most 1 024 entries and writes at most one block.
//! Without new writes, repeated picking ends.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::cmp::Reverse;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{DataType, Error, Row, RowId, TableId, Timestamp, Value};
use rizzdb_log::SimVfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{LsmTree, RunRef};
use rizzdb_lsm::compact::{at_base, droppable};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::memtable::{DeltaRoot, DeltaWriter, MemSchema};
use rizzdb_lsm::{
    BlockCache, Compaction, CompactionConfig, CompactionKind, FlushJob, KeyLogRoot, KeyLogWriter,
    LEVELS, LevelEdit, Levels, Mem, MergeCursor, Origin, Picker, RunCursor, RunHandle, RunOptions,
    RunValue, RunWriter, Seek, StepWork, Tree, TreeActivity, Version, deep_fingerprint,
    multi_point_read, multi_point_read_projected, point_read,
};

const TABLE: TableId = TableId::new(3);
/// Keys of random writes.
const KEYS: u64 = 16;
/// Keys of appends (`KEYS..SPACE`, increasing: runs with disjoint ranges, trivial moves) and of
/// the checks.
const SPACE: u64 = 64;
const TYPES: [DataType; 2] = [DataType::Int64, DataType::Text];

/// Per `(key, Reverse(ts))`, the value (`None`: tombstone).
type Model = BTreeMap<(Vec<u8>, Reverse<u64>), Option<RunValue>>;

/// An entry: key, ts, value (`None`: tombstone).
type Entry = (Vec<u8>, u64, Option<RunValue>);

const IDX_TREE: Tree = Tree::Index(rizzdb_core::IndexId::ZERO);

fn tree_index(tree: Tree) -> usize {
    match tree {
        Tree::Rows => 0,
        Tree::Index(_) => 1,
    }
}

const TREES: [Tree; 2] = [Tree::Rows, IDX_TREE];

fn key_of(tree: Tree, k: u64) -> Vec<u8> {
    match tree {
        Tree::Rows => row_key(k).to_vec(),
        Tree::Index(_) => {
            let mut out = format!("key-{k:04}").into_bytes();
            out.extend_from_slice(&k.to_be_bytes());
            out
        }
    }
}

fn row(v: u64) -> Vec<Value> {
    vec![
        Value::Int64(i64::try_from(v).unwrap()),
        Value::text(&"x".repeat((v % 7) as usize)),
    ]
}

fn mem_writers() -> (DeltaWriter, KeyLogWriter) {
    let schema = Arc::new(MemSchema::new(&TYPES));
    (DeltaWriter::new(schema, 0, 4, 4), KeyLogWriter::new(4, 4))
}

struct Frozen {
    rows: DeltaRoot,
    keys: KeyLogRoot,
    freeze_ts: Timestamp,
}

fn tiny_config() -> CompactionConfig {
    CompactionConfig {
        l0_trigger: 2,
        l0_stop: 12,
        l0_overlap_ratio: rizzdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO,
        idle_wal_bytes: 1 << 20,
        level_base_bytes: 2_048,
        level_ratio: 2,
        run_target_bytes: 700,
        block_bytes: 160,
        bloom_bits_per_key: 10,
    }
}

/// Keys of random writes in deep trees.
const DEEP_KEYS: u64 = 48;
/// Key space of deep trees (appends above `DEEP_KEYS`).
const DEEP_SPACE: u64 = 160;

/// Levels small enough that random histories reliably reach L3 and below even with LZ4 and
/// key-prefix run compression.
fn deep_config() -> CompactionConfig {
    CompactionConfig {
        level_base_bytes: 128,
        run_target_bytes: 200,
        ..tiny_config()
    }
}

/// The deepest non-empty level of either tree.
fn depth(h: &Harness) -> usize {
    TREES
        .iter()
        .filter_map(|t| {
            let levels = h.version.tree(*t);
            (0..LEVELS).rev().find(|l| !levels.level(*l).is_empty())
        })
        .max()
        .unwrap_or(0)
}

/// No GC or push-down candidate is left at `h`'s horizon.
fn assert_no_candidates(h: &Harness) {
    assert_no_candidates_but(h, false);
}

/// No GC or push-down candidate is left at `h`'s horizon, except level-0 push-downs if
/// `traffic` (work item 9: GC picking under write traffic leaves those).
fn assert_no_candidates_but(h: &Harness, traffic: bool) {
    let horizon = Timestamp::new(h.horizon);
    for tree in TREES {
        let levels = h.version.tree(tree);
        for l in 0..LEVELS {
            for (i, r) in levels.level(l).iter().enumerate() {
                let p = r.props();
                let d = droppable(levels, l, i, horizon);
                assert!(d == 0 || d * 4 < p.entries, "GC candidate left: {p:?}");
                let heavy = p.tombstones > 0
                    && p.tombstones * 4 >= p.entries
                    && p.max_ts <= horizon
                    && !(traffic && l == 0 && !at_base(levels, l, i));
                // A tombstone-heavy old run would be GC'd at its base level or pushed down.
                assert!(!heavy, "tombstone-heavy run left at L{l}: {p:?}");
                if l + 1 == LEVELS {
                    assert!(at_base(levels, l, i));
                }
            }
        }
    }
}

/// The picks' view of a tree: write traffic, or idle without a cost limit.
fn activity(traffic: bool) -> TreeActivity {
    if traffic {
        TreeActivity::TRAFFIC
    } else {
        TreeActivity::IDLE
    }
}

fn run_options(origin: Origin) -> RunOptions {
    RunOptions {
        block_bytes: 160,
        bloom_bits_per_key: 10,
        origin,
        ..RunOptions::default()
    }
}

fn entries_of(run: &Arc<RunHandle>) -> Vec<Entry> {
    let mut c = RunCursor::seek(run.clone(), Seek::First).unwrap();
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        out.push((e.key.to_vec(), e.ts.get(), e.value().cloned()));
        c.advance().unwrap();
    }
    out
}

/// The drop rule over entries in entry order: per key, keep every entry `> h` and the newest
/// `≤ h`, unless `drop_tombstone(key)` and it is a tombstone; drop older ones.
fn drop_rule(entries: Vec<Entry>, h: u64, drop_tombstone: impl Fn(&[u8]) -> bool) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    let mut kept = false;
    for (k, t, v) in entries {
        if last.as_deref() != Some(&k[..]) {
            last = Some(k.clone());
            kept = false;
        }
        if t > h {
            out.push((k, t, v));
        } else if !kept {
            kept = true;
            if !(v.is_none() && drop_tombstone(&k)) {
                out.push((k, t, v));
            }
        }
    }
    out
}

fn check_step(w: StepWork) {
    assert!(
        w.entries_read <= 1_024,
        "step read {} entries",
        w.entries_read
    );
    assert!(
        w.blocks_written <= 1,
        "step wrote {} blocks",
        w.blocks_written
    );
}

/// A running compaction with the pick-time snapshot of its tree (the test's own base rule).
struct Running {
    job: Compaction,
    at_pick: Levels,
}

struct Harness {
    vfs: SimVfs,
    cache: Arc<BlockCache>,
    next_id: u64,
    rows: DeltaWriter,
    keys: KeyLogWriter,
    /// Newest first.
    frozen: VecDeque<Frozen>,
    manifest: [LsmTree; 2],
    version: Version,
    pickers: [Picker; 2],
    flush: Option<FlushJob>,
    compactions: [Option<Running>; 2],
    config: CompactionConfig,
    /// Keys of random writes (`0..keys`).
    keys_n: u64,
    /// Appends use `keys_n..space`; checks read `0..space`.
    space: u64,
    horizon: u64,
    now: u64,
    fresh: u64,
    models: [Model; 2],
    kinds: BTreeMap<String, u64>,
    /// Picks see write traffic (work item 9: no level-0 push-down); without it the tree is idle
    /// without a cost limit ([`TreeActivity::IDLE`]).
    traffic: bool,
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(mut f) = self.flush.take() {
            f.disarm();
        }
        for slot in &mut self.compactions {
            if let Some(mut r) = slot.take() {
                r.job.disarm();
            }
        }
    }
}

impl Harness {
    fn new(config: CompactionConfig) -> Self {
        Self::with_space(config, KEYS, SPACE)
    }

    fn with_space(config: CompactionConfig, keys_n: u64, space: u64) -> Self {
        let (rows, keys) = mem_writers();
        Self {
            vfs: SimVfs::new(1),
            cache: Arc::new(BlockCache::new(
                1 << 20,
                rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
            )),
            next_id: 1,
            rows,
            keys,
            frozen: VecDeque::new(),
            manifest: [LsmTree::default(), LsmTree::default()],
            version: Version::from_trees(vec![
                Levels::empty(Tree::Rows, TABLE),
                Levels::empty(IDX_TREE, TABLE),
            ]),
            pickers: [Picker::new(), Picker::new()],
            flush: None,
            compactions: [None, None],
            config,
            keys_n,
            space,
            horizon: 0,
            now: 0,
            fresh: keys_n,
            models: [Model::new(), Model::new()],
            kinds: BTreeMap::new(),
            traffic: false,
        }
    }

    fn keys_levels(&self) -> &Levels {
        self.version.tree(IDX_TREE)
    }

    /// What the picks see.
    fn activity(&self) -> TreeActivity {
        activity(self.traffic)
    }

    fn count(&mut self, what: &str) {
        *self.kinds.entry(what.to_owned()).or_default() += 1;
    }

    fn commit(&mut self, writes: &[(u64, Option<u64>)]) {
        self.now += 1;
        let ts = Timestamp::new(self.now);
        let mut seen = std::collections::BTreeSet::new();
        for (k, v) in writes {
            if !seen.insert(*k) {
                continue;
            }
            let values = v.map(row);
            self.rows.append(RowId::new(*k), ts, values.as_deref());
            self.models[0].insert(
                (key_of(Tree::Rows, *k), Reverse(self.now)),
                values.map(|vs| RunValue::Row(Row::new(vs))),
            );
            let key: Arc<[u8]> = key_of(IDX_TREE, *k).into();
            let owner = v.map(|_| *k);
            self.keys.append(key.clone(), ts, owner);
            self.models[1].insert(
                (key.to_vec(), Reverse(self.now)),
                owner.map(RunValue::Owner),
            );
        }
    }

    fn freeze(&mut self) {
        let rows = self.rows.root();
        let keys = self.keys.root();
        if rows.version_count() == 0 && keys.is_empty() {
            return;
        }
        self.frozen.push_front(Frozen {
            rows,
            keys,
            freeze_ts: Timestamp::new(self.now),
        });
        (self.rows, self.keys) = mem_writers();
    }

    fn allocator(&mut self) -> impl FnMut() -> rizzdb_core::Result<FileId> + '_ {
        move || {
            let id = FileId(self.next_id);
            self.next_id += 1;
            Ok(id)
        }
    }

    fn open(&self, r: &RunRef, tree: Tree) -> rizzdb_core::Result<Arc<RunHandle>> {
        Ok(Arc::new(
            RunHandle::open(&self.vfs, r, tree, TABLE)?.with_cache(self.cache.clone()),
        ))
    }

    /// Rebuilds the version from the manifest trees (as `installed` does), reusing handles.
    fn rebuild(&mut self) {
        let mut trees = Vec::new();
        for tree in TREES {
            let current = self.version.tree(tree).clone();
            let levels =
                Levels::from_tree(
                    tree,
                    TABLE,
                    &self.manifest[tree_index(tree)],
                    |r| match current.find(r.file.id) {
                        Some(h) => Ok(h.clone()),
                        None => self.open(r, tree),
                    },
                )
                .unwrap();
            trees.push(levels);
        }
        self.version = Version::from_trees(trees);
        assert_eq!(
            self.version.rows().verify_source_order().unwrap(),
            Ok(()),
            "row tree source order"
        );
        assert_eq!(
            self.keys_levels().verify_source_order().unwrap(),
            Ok(()),
            "index tree source order"
        );
    }

    fn flush_steps(&mut self, n: usize) {
        if self.flush.is_none() {
            let Some(f) = self.frozen.back() else {
                return;
            };
            self.flush = Some(FlushJob::of_trees(
                TABLE,
                2,
                &f.rows,
                &[(IDX_TREE, &f.keys)],
                f.freeze_ts,
                Timestamp::new(self.horizon),
                run_options(Origin::Flush),
            ));
        }
        for _ in 0..n {
            let mut job = self.flush.take().unwrap();
            let vfs = self.vfs.clone();
            let w = job.step(&vfs, &mut self.allocator()).unwrap();
            check_step(w);
            if !job.is_done() {
                self.flush = Some(job);
                continue;
            }
            let h = job.horizon().get();
            let out = job.finish();
            let f = self.frozen.pop_back().unwrap();
            for (tree, run) in [
                (Tree::Rows, out.run(Tree::Rows)),
                (IDX_TREE, out.run(IDX_TREE)),
            ] {
                let mem = match tree {
                    Tree::Rows => Mem::Rows(&f.rows),
                    Tree::Index(_) => Mem::Keys(&f.keys),
                };
                let mut all = Vec::new();
                let mut c = mem.cursor(Bound::Unbounded);
                while let Some(e) = c.entry() {
                    all.push((e.key.to_vec(), e.ts.get(), e.value().cloned()));
                    c.advance();
                }
                let expected = drop_rule(all, h, |_| false);
                match run {
                    None => assert!(expected.is_empty(), "a tree with entries wrote no run"),
                    Some(r) => {
                        assert!(r.max_ts <= f.freeze_ts);
                        let handle = self.open(r, tree).unwrap();
                        assert_eq!(entries_of(&handle), expected, "flush output of {tree:?}");
                        let l0 = &mut self.manifest[tree_index(tree)].levels[0];
                        l0.insert(0, r.clone());
                    }
                }
            }
            self.count("flush");
            self.rebuild();
            return;
        }
    }

    fn compact_steps(&mut self, tree: Tree, n: usize) {
        let t = tree_index(tree);
        if self.compactions[t].is_none() {
            let levels = self.version.tree(tree).clone();
            let Some(plan) = self.pickers[t].pick_with(
                &levels,
                Timestamp::new(self.horizon),
                &self.config,
                self.activity(),
            ) else {
                return;
            };
            if self.traffic && plan.level == 0 {
                // docs/internals/storage-and-wal.md: under traffic level 0 leaves only by its own rules (a merge
                // into L1, an intra-L0 merge, a trivial move), never by a push-down.
                assert_ne!(
                    plan.kind,
                    CompactionKind::PushDown,
                    "a level-0 push-down under traffic: {plan:?}"
                );
            }
            self.compactions[t] = Some(Running {
                job: Compaction::new(plan, &self.config),
                at_pick: levels,
            });
        }
        for _ in 0..n {
            let mut running = self.compactions[t].take().unwrap();
            let vfs = self.vfs.clone();
            let w = running.job.step(&vfs, &mut self.allocator()).unwrap();
            check_step(w);
            if !running.job.is_done() {
                self.compactions[t] = Some(running);
                continue;
            }
            self.install_compaction(tree, running);
            return;
        }
    }

    fn install_compaction(&mut self, tree: Tree, running: Running) {
        let t = tree_index(tree);
        let plan = running.job.plan().clone();
        let out = running.job.finish();
        let edit: LevelEdit = out.edit.clone();
        self.count(&format!("{:?}", plan.kind));
        // The rule's output of the inputs, with the test's own base check over the pick-time
        // levels.
        self.count(&format!("{:?}@L{}", plan.kind, plan.level));
        if plan.kind == CompactionKind::TrivialMove {
            let mut moved: Vec<RunRef> = plan.inputs.iter().map(|r| r.run().clone()).collect();
            moved.sort_by(|a, b| a.min_key.cmp(&b.min_key));
            assert_eq!(edit.added, moved, "the same runs, moved");
            for pair in moved.windows(2) {
                assert!(pair[0].max_key < pair[1].min_key, "moved runs key-disjoint");
            }
            assert!(plan.overlaps.is_empty(), "a trivial move overlaps nothing");
        } else {
            let mut inputs: Vec<_> = plan
                .inputs
                .iter()
                .chain(&plan.overlaps)
                .flat_map(entries_of)
                .collect();
            inputs.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            let levels = &running.at_pick;
            let out_level = plan.output_level;
            let input_ids: Vec<FileId> = plan.inputs.iter().map(|r| r.id()).collect();
            // A level-0 output's older runs are the level-0 runs after its last (oldest) input.
            let last_input = levels
                .level(plan.level)
                .iter()
                .position(|r| r.id() == *input_ids.last().unwrap())
                .unwrap();
            let base = |k: &[u8]| {
                levels.runs().all(|(l, r)| {
                    let older = l > out_level
                        || (out_level == 0
                            && l == 0
                            && levels
                                .level(0)
                                .iter()
                                .position(|x| x.id() == r.id())
                                .unwrap()
                                > last_input);
                    let contains = *r.props().min_key <= *k && *k <= *r.props().max_key;
                    !(older && contains)
                })
            };
            let expected = drop_rule(inputs, plan.horizon.get(), base);
            let mut got = Vec::new();
            for r in &edit.added {
                got.extend(entries_of(&self.open(r, tree).unwrap()));
            }
            assert_eq!(got, expected, "{:?} output", plan.kind);
            if plan.kind == CompactionKind::Gc && plan.inputs.len() == 1 {
                assert!(edit.added.len() <= 1, "a GC rewrite has one output");
            }
            if plan.kind == CompactionKind::IntraL0 {
                // docs/internals/storage-and-wal.md: one output, never split, at the inputs' place in level 0.
                assert!(edit.added.len() <= 1, "an intra-L0 merge has one output");
                assert_eq!(edit.level, 0);
                // (Flushes since the pick put newer runs in front.)
                let at = self.manifest[t].levels[0]
                    .iter()
                    .position(|r| r.file.id == input_ids[0])
                    .unwrap();
                let next = edit.apply(&self.manifest[t]).unwrap();
                if let Some(out) = edit.added.first() {
                    assert_eq!(
                        next.levels[0][at].file.id, out.file.id,
                        "at the group's place"
                    );
                }
            }
            for pair in edit.added.windows(2) {
                assert!(
                    pair[0].max_key < pair[1].min_key,
                    "outputs split between keys"
                );
            }
        }
        assert!(
            edit.is_current(&self.manifest[t]),
            "one compaction per tree"
        );
        self.manifest[t] = edit.apply(&self.manifest[t]).unwrap();
        self.rebuild();
    }

    fn raise_horizon(&mut self, by: u64) {
        self.horizon = (self.horizon + by).min(self.now);
    }

    fn mem_roots(&self) -> (Vec<DeltaRoot>, Vec<KeyLogRoot>) {
        let mut rows = vec![self.rows.root()];
        let mut keys = vec![self.keys.root()];
        for f in &self.frozen {
            rows.push(f.rows.clone());
            keys.push(f.keys.clone());
        }
        (rows, keys)
    }

    /// Point reads and scans at `T ∈ [H, now]` against the model; the physical entries against
    /// the drop rules; the source order across memtables and runs.
    fn check(&self) {
        let (rows, keys) = self.mem_roots();
        let mems_of = |tree: Tree| -> Vec<Mem<'_>> {
            match tree {
                Tree::Rows => rows.iter().map(Mem::Rows).collect(),
                Tree::Index(_) => keys.iter().map(Mem::Keys).collect(),
            }
        };
        let span = self.now - self.horizon;
        let stride = (span / 6).max(1);
        let mut ts: Vec<u64> = (self.horizon..=self.now).step_by(stride as usize).collect();
        ts.push(self.now);
        for tree in TREES {
            let mems = mems_of(tree);
            let levels = self.version.tree(tree);
            let model = &self.models[tree_index(tree)];
            let newest = |k: &[u8], at: u64| {
                model
                    .range((k.to_vec(), Reverse(at))..)
                    .next()
                    .filter(|((mk, _), _)| mk == k)
                    .map(|((_, t), v)| (Timestamp::new(t.0), v.clone()))
            };
            for &at in &ts {
                let at_ts = Timestamp::new(at);
                for k in 0..self.space {
                    let key = key_of(tree, k);
                    // A tombstone and no entry both read as absent (a tombstone at its base
                    // level may be dropped).
                    let got = point_read(&mems, levels, &key, at_ts)
                        .unwrap()
                        .filter(|(_, v)| v.is_some());
                    let expected = newest(&key, at).filter(|(_, v)| v.is_some());
                    assert_eq!(got, expected, "{tree:?} key {k} at {at}");
                }
                // The batched point read equals a point read per key, for every key, every
                // second and every third from an offset (absent keys included), whole and, on
                // the row tree, projected.
                for (step, offset) in [(1, 0), (2, 1), (3, 2)] {
                    let keys: Vec<Vec<u8>> = (offset..self.space)
                        .step_by(step)
                        .map(|k| key_of(tree, k))
                        .collect();
                    let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
                    let mut out = Vec::new();
                    multi_point_read(&mems, levels, &refs, at_ts, &mut out).unwrap();
                    let each: Vec<_> = refs
                        .iter()
                        .map(|k| point_read(&mems, levels, k, at_ts).unwrap())
                        .collect();
                    assert_eq!(out, each, "{tree:?} multi_point_read at {at} step {step}");
                    if tree == Tree::Rows {
                        let slots = [1, 0, 7];
                        let mut projected = Vec::new();
                        multi_point_read_projected(
                            &mems,
                            levels,
                            &refs,
                            at_ts,
                            Some(&slots),
                            &mut projected,
                        )
                        .unwrap();
                        let pick = |v: &Option<(Timestamp, Option<RunValue>)>| {
                            v.as_ref().map(|(t, v)| {
                                (
                                    *t,
                                    v.as_ref().map(|v| match v {
                                        RunValue::Row(r) => slots
                                            .iter()
                                            .map(|s| r.values().get(*s).cloned())
                                            .collect::<Vec<_>>(),
                                        RunValue::Owner(_) => unreachable!("a row tree"),
                                    }),
                                )
                            })
                        };
                        let got: Vec<_> = projected.iter().map(pick).collect();
                        let want: Vec<_> = each.iter().map(pick).collect();
                        assert_eq!(got, want, "projected multi_point_read at {at}");
                    }
                }
                // A scan from the start and one from a middle key.
                for from in [
                    Bound::Unbounded,
                    Bound::Excluded(key_of(tree, self.keys_n / 2)),
                    Bound::Included(key_of(tree, self.keys_n + 3)),
                ] {
                    let bound = match &from {
                        Bound::Unbounded => Bound::Unbounded,
                        Bound::Excluded(k) => Bound::Excluded(&k[..]),
                        Bound::Included(k) => Bound::Included(&k[..]),
                    };
                    let mut m = MergeCursor::new(&mems, levels, bound).unwrap();
                    let mut got = Vec::new();
                    while let Some(kv) = m.next_key(at_ts).unwrap() {
                        if let Some(v) = kv.visible() {
                            got.push((kv.key.to_vec(), v.clone()));
                        }
                    }
                    let mut expected = Vec::new();
                    for k in 0..self.space {
                        let key = key_of(tree, k);
                        let before = match &from {
                            Bound::Excluded(b) => key <= *b,
                            Bound::Included(b) => key < *b,
                            Bound::Unbounded => false,
                        };
                        if before {
                            continue;
                        }
                        if let Some((_, Some(v))) = newest(&key, at) {
                            expected.push((key, v));
                        }
                    }
                    assert_eq!(got, expected, "{tree:?} scan at {at} from {from:?}");
                }
            }
            self.check_physical(tree, &mems, levels, model);
        }
    }

    fn check_physical(&self, tree: Tree, mems: &[Mem<'_>], levels: &Levels, model: &Model) {
        // Sources newest first, each a list of entries.
        let mut sources: Vec<Vec<Entry>> = Vec::new();
        for m in mems {
            let mut c = m.cursor(Bound::Unbounded);
            let mut v = Vec::new();
            while let Some(e) = c.entry() {
                v.push((e.key.to_vec(), e.ts.get(), e.value().cloned()));
                c.advance();
            }
            sources.push(v);
        }
        for r in levels.level(0) {
            sources.push(entries_of(r));
        }
        for l in 1..LEVELS {
            sources.push(levels.level(l).iter().flat_map(entries_of).collect());
        }
        let mut oldest_newer: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let mut physical = Model::new();
        for s in &sources {
            let mut here: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
            for (k, t, v) in s {
                if let Some(n) = oldest_newer.get(k) {
                    assert!(t < n, "{tree:?}: source order broken at {k:?} {t}");
                }
                let e = here.entry(k.clone()).or_insert(*t);
                *e = (*e).min(*t);
                let dup = physical.insert((k.clone(), Reverse(*t)), v.clone());
                assert!(dup.is_none(), "{tree:?}: ({k:?}, {t}) twice");
            }
            for (k, t) in here {
                let e = oldest_newer.entry(k).or_insert(t);
                *e = (*e).min(t);
            }
        }
        let h = self.horizon;
        let space = self.space;
        for (key, value) in &physical {
            assert_eq!(
                model.get(key),
                Some(value),
                "{tree:?}: entry {key:?} invented"
            );
        }
        for k in 0..space {
            let key = key_of(tree, k);
            let mut newest_le_h_seen = false;
            for ((_, t), v) in
                model.range((key.clone(), Reverse(u64::MAX))..(key.clone(), Reverse(0)))
            {
                let present = physical.contains_key(&(key.clone(), Reverse(t.0)));
                if t.0 > h {
                    assert!(present, "{tree:?}: {k} at {} > H dropped", t.0);
                } else if !newest_le_h_seen {
                    newest_le_h_seen = true;
                    let older_present = physical
                        .range((key.clone(), Reverse(t.0))..=(key.clone(), Reverse(0)))
                        .next()
                        .is_some();
                    assert!(
                        present || (v.is_none() && !older_present),
                        "{tree:?}: {k} newest at {} ≤ H wrongly dropped",
                        t.0
                    );
                }
            }
        }
    }

    /// Drives every pending flush and compaction to the end and then picks until nothing is
    /// left (no new writes); returns the number of compactions run.
    fn settle(&mut self) -> usize {
        while self.flush.is_some() || !self.frozen.is_empty() {
            self.flush_steps(1_000_000);
        }
        let mut picks = 0;
        for tree in TREES {
            let t = tree_index(tree);
            loop {
                if self.compactions[t].is_none() {
                    let levels = self.version.tree(tree).clone();
                    if self.pickers[t]
                        .pick_with(
                            &levels,
                            Timestamp::new(self.horizon),
                            &self.config,
                            self.activity(),
                        )
                        .is_none()
                    {
                        break;
                    }
                    picks += 1;
                    assert!(picks < 2_000, "GC picking does not terminate");
                }
                self.compact_steps(tree, 1_000_000);
            }
        }
        picks
    }
}

#[derive(Clone, Debug)]
enum Op {
    Commit(Vec<(u64, Option<u64>)>),
    /// Inserts of `n` fresh, increasing keys in one commit.
    Append(u64),
    Freeze,
    Flush(usize),
    Compact(bool, usize),
    Horizon(u64),
    /// Picks from now on see write traffic or not (work item 9).
    Traffic(bool),
    Check,
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    ops_with(KEYS, 1..140)
}

fn ops_with(keys: u64, len: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Op>> {
    let write = (0..keys, prop::option::weighted(0.7, 0u64..1_000));
    prop::collection::vec(
        prop_oneof![
            6 => prop::collection::vec(write, 1..5).prop_map(Op::Commit),
            2 => (1u64..6).prop_map(Op::Append),
            2 => Just(Op::Freeze),
            3 => (1usize..6).prop_map(Op::Flush),
            3 => (any::<bool>(), 1usize..6).prop_map(|(t, n)| Op::Compact(t, n)),
            2 => (0u64..8).prop_map(Op::Horizon),
            1 => any::<bool>().prop_map(Op::Traffic),
            1 => Just(Op::Check),
        ],
        len,
    )
}

fn run_ops(h: &mut Harness, ops: &[Op]) {
    for op in ops {
        match op {
            Op::Commit(w) => h.commit(w),
            Op::Append(n) => {
                let to = (h.fresh + n).min(h.space);
                let w: Vec<_> = (h.fresh..to).map(|k| (k, Some(k))).collect();
                h.fresh = to;
                if !w.is_empty() {
                    h.commit(&w);
                }
            }
            Op::Freeze => h.freeze(),
            Op::Flush(n) => h.flush_steps(*n),
            Op::Compact(t, n) => h.compact_steps(if *t { Tree::Rows } else { IDX_TREE }, *n),
            Op::Horizon(d) => h.raise_horizon(*d),
            Op::Traffic(t) => h.traffic = *t,
            Op::Check => h.check(),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..rizzdb_seed::proptest_config() })]

    /// Reads equal the model at every `T ≥ H` through random freezes, flushes, compactions
    /// and horizons; the drop rules drop exactly what they allow.
    #[test]
    fn tree_reads_equal_the_model(ops in ops()) {
        let mut h = Harness::new(tiny_config());
        run_ops(&mut h, &ops);
        h.check();
    }

    /// GC termination: after a random history, with no further writes, repeated picking at a
    /// random horizon ends; no GC or push-down candidate is left; reads still equal the model.
    #[test]
    fn gc_picking_terminates(ops in ops(), to_now in any::<bool>(), back in 0u64..6) {
        let mut h = Harness::new(tiny_config());
        run_ops(&mut h, &ops);
        h.freeze();
        h.horizon = if to_now { h.now } else { h.now.saturating_sub(back).max(h.horizon) };
        // Work item 9: picking under traffic ends too (it leaves only level-0 push-downs);
        // once the traffic stops, the settled state is the one without the rule.
        h.traffic = true;
        h.settle();
        h.check();
        assert_no_candidates_but(&h, true);
        h.traffic = false;
        h.settle();
        h.check();
        assert_no_candidates(&h);
    }
}

/// The tree-level and termination properties on deep trees: with a 256-byte L1 target, a
/// larger key space and longer histories, most cases reach L3 or below, where the per-key base
/// check must look past the first older level and push-downs chain over several levels.
#[test]
fn deep_trees_read_equal_the_model_and_settle() {
    use std::cell::Cell;
    let config = ProptestConfig {
        cases: 32,
        ..rizzdb_seed::proptest_config()
    };
    let mut runner = proptest::test_runner::TestRunner::new(config);
    let (cases, deep) = (Cell::new(0u32), Cell::new(0u32));
    runner
        .run(
            &(ops_with(DEEP_KEYS, 250..460), any::<bool>()),
            |(ops, to_now)| {
                let mut h = Harness::with_space(deep_config(), DEEP_KEYS, DEEP_SPACE);
                run_ops(&mut h, &ops);
                h.check();
                if depth(&h) >= 3 {
                    deep.set(deep.get() + 1);
                }
                h.freeze();
                h.horizon = if to_now {
                    h.now
                } else {
                    h.horizon.max(h.now / 2)
                };
                h.settle();
                h.check();
                assert_no_candidates(&h);
                cases.set(cases.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    eprintln!(
        "depth ≥ 3 before settling in {} of {} cases",
        deep.get(),
        cases.get()
    );
    assert!(
        deep.get() * 2 >= cases.get(),
        "depth ≥ 3 in only {} of {} cases",
        deep.get(),
        cases.get()
    );
}

/// A run of `entries` (in entry order) written straight into `tree`'s level `level`.
fn put_run(h: &mut Harness, tree: Tree, level: usize, entries: &[Entry]) {
    let id = FileId(h.next_id);
    h.next_id += 1;
    let mut w =
        RunWriter::new(&h.vfs, id, tree, TABLE, 2, run_options(Origin::Compaction)).unwrap();
    for (k, t, v) in entries {
        let v_norm = match (tree, v) {
            (Tree::Index(_), Some(RunValue::Owner(_))) => {
                let seq = u64::from_be_bytes(k[k.len() - 8..].try_into().unwrap());
                Some(RunValue::Owner(seq))
            }
            (_, other) => other.clone(),
        };
        let enc = v_norm.as_ref().map(|v| match v {
            RunValue::Row(r) => rizzdb_lsm::run::encode_row_value(r),
            RunValue::Owner(o) => o.to_le_bytes().to_vec(),
        });
        w.push(k, Timestamp::new(*t), enc.as_deref()).unwrap();
        h.models[tree_index(tree)].insert((k.clone(), Reverse(*t)), v_norm);
        h.now = h.now.max(*t);
    }
    let r = w.finish().unwrap();
    let levels = &mut h.manifest[tree_index(tree)].levels;
    if levels.len() <= level {
        levels.resize_with(level + 1, Vec::new);
    }
    if level == 0 {
        // Callers put older runs first; level 0 is newest first.
        levels[0].insert(0, r);
    } else {
        levels[level].push(r);
        levels[level].sort_by(|a, b| a.min_key.cmp(&b.min_key));
    }
    h.rebuild();
}

fn k(n: u64) -> Vec<u8> {
    key_of(IDX_TREE, n)
}

fn owner(n: u64) -> Option<RunValue> {
    Some(RunValue::Owner(n))
}

#[test]
fn a_sole_l0_run_without_garbage_moves_trivially() {
    let config = CompactionConfig {
        l0_trigger: 1,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    put_run(
        &mut h,
        IDX_TREE,
        0,
        &[(k(1), 1, owner(1)), (k(2), 2, owner(2))],
    );
    let id = h.keys_levels().level(0)[0].id();
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::TrivialMove);
    h.compact_steps(IDX_TREE, 1);
    assert!(h.keys_levels().level(0).is_empty());
    assert_eq!(h.keys_levels().level(1)[0].id(), id, "the same file, moved");
    assert_eq!(h.next_id, 2, "no file written");
    h.check();
}

#[test]
fn a_run_with_tombstones_or_overlap_is_merged_not_moved() {
    let config = CompactionConfig {
        l0_trigger: 1,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 1, None), (k(2), 2, owner(2))]);
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    assert_eq!(
        plan.kind,
        CompactionKind::Merge,
        "tombstones forbid a trivial move"
    );
    let mut h = Harness::new(config);
    put_run(
        &mut h,
        IDX_TREE,
        1,
        &[(k(2), 1, owner(1)), (k(3), 2, owner(2))],
    );
    put_run(
        &mut h,
        IDX_TREE,
        0,
        &[(k(1), 3, owner(1)), (k(2), 4, owner(2))],
    );
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    assert_eq!(
        plan.kind,
        CompactionKind::Merge,
        "overlap forbids a trivial move"
    );
    assert_eq!(plan.overlaps.len(), 1);
}

#[test]
fn tombstones_drop_at_the_base_level_and_are_pushed_down_above_it() {
    let config = CompactionConfig {
        level_base_bytes: 1 << 30,
        ..tiny_config()
    };
    // L1 tombstones over an L2 run holding the keys: not at the base level → pushed down;
    // the merge into L2 is the base level, so tombstones and the shadowed puts all go.
    let mut h = Harness::new(config);
    put_run(
        &mut h,
        IDX_TREE,
        2,
        &[(k(1), 1, owner(1)), (k(2), 2, owner(2))],
    );
    put_run(&mut h, IDX_TREE, 1, &[(k(1), 3, None), (k(2), 4, None)]);
    h.horizon = 4;
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::new(4), &config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::PushDown);
    assert_eq!(plan.output_level, 2);
    h.compact_steps(IDX_TREE, 100);
    assert_eq!(
        h.keys_levels().run_count(),
        0,
        "everything dropped at the base level"
    );
    h.check();
    // Not old enough (`max_ts > H`): no push-down (it could drop nothing newer than H).
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 2, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 1, &[(k(1), 3, None), (k(2), 4, None)]);
    assert!(
        Picker::new()
            .pick(h.keys_levels(), Timestamp::new(3), &config)
            .is_none()
    );
    // At the base level: a GC rewrite in place drops them.
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 3, &[(k(5), 1, owner(1))]);
    put_run(
        &mut h,
        IDX_TREE,
        1,
        &[(k(1), 3, None), (k(2), 4, None), (k(3), 5, owner(3))],
    );
    h.horizon = 5;
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::new(5), &config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::Gc);
    assert_eq!(plan.output_level, 1);
    h.compact_steps(IDX_TREE, 100);
    let l1 = h.keys_levels().level(1);
    assert_eq!(l1.len(), 1);
    assert_eq!(l1[0].props().tombstones, 0);
    assert_eq!(l1[0].props().entries, 1);
    h.check();
}

#[test]
fn a_level_zero_gc_rewrite_keeps_tombstones_over_older_level_zero_runs() {
    let config = CompactionConfig {
        l0_trigger: 100,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    // docs/internals/storage-and-wal.md: a level 1 under level 0's key hull, so level 0's byte rule (`O = 0`) does not
    // take it down first.
    fence(&mut h, 1);
    // Older L0 run, then a newer one with shadowed garbage and a tombstone over the older run.
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 1, owner(1))]);
    put_run(
        &mut h,
        IDX_TREE,
        0,
        &[(k(1), 4, None), (k(2), 3, owner(3)), (k(2), 2, owner(2))],
    );
    h.horizon = 4;
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::new(4), &config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::Gc);
    assert_eq!(plan.level, 0);
    h.compact_steps(IDX_TREE, 100);
    let l0 = h.keys_levels().level(0);
    assert_eq!(l0.len(), 2);
    assert_eq!(
        l0[0].props().tombstones,
        1,
        "the tombstone hides the older run"
    );
    assert_eq!(l0[0].props().entries, 2);
    h.check();
}

#[test]
fn a_merge_into_l2_keeps_a_tombstone_over_a_value_deeper_than_l3() {
    // The per-key base check must look at every level below the output, not only the first:
    // a tombstone at L1 over a value only at L3, L4 or L5 (the levels between empty) survives
    // the L1 → L2 merge, else the value would reappear.
    let config = CompactionConfig {
        l0_trigger: 100,
        level_base_bytes: 1,
        level_ratio: 1_000_000,
        ..tiny_config()
    };
    for deep in 3..=5 {
        let mut h = Harness::new(config);
        put_run(&mut h, IDX_TREE, deep, &[(k(1), 1, owner(1))]);
        put_run(&mut h, IDX_TREE, 2, &[(k(2), 2, owner(2))]);
        put_run(&mut h, IDX_TREE, 1, &[(k(1), 4, None), (k(2), 5, owner(2))]);
        h.horizon = 5;
        let plan = h.pickers[1]
            .clone()
            .pick(h.keys_levels(), Timestamp::new(5), &config)
            .unwrap();
        assert_eq!(
            (plan.kind, plan.level, plan.output_level),
            (CompactionKind::Merge, 1, 2)
        );
        assert!(!plan.at_base(&k(1)), "L{deep} holds key 1");
        assert!(plan.at_base(&k(2)));
        h.compact_steps(IDX_TREE, 100);
        let l2 = h.keys_levels().level(2);
        assert_eq!(l2.len(), 1);
        assert_eq!(
            entries_of(&l2[0]),
            vec![(k(1), 4, None), (k(2), 5, owner(2))]
        );
        h.check();
    }
}

#[test]
fn a_level_zero_tombstone_over_an_older_level_zero_run_is_pushed_down_not_collected() {
    // At pick time the base-level check of a level-0 run includes the older level-0 runs: the
    // tombstone hides the older run, so it is not droppable in place; the run is pushed down
    // (every level-0 run with the overlapping level 1), whose output is the base level and drops
    // it.
    let config = CompactionConfig {
        l0_trigger: 100,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    fence(&mut h, 1);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 4, None), (k(2), 5, owner(2))]);
    h.horizon = 5;
    assert!(!at_base(h.keys_levels(), 0, 0));
    assert_eq!(droppable(h.keys_levels(), 0, 0, Timestamp::new(5)), 0);
    // docs/internals/storage-and-wal.md: not under write traffic (nor when not idle).
    assert!(
        Picker::new()
            .pick_with(
                h.keys_levels(),
                Timestamp::new(5),
                &config,
                TreeActivity::TRAFFIC
            )
            .is_none()
    );
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::new(5), &config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::PushDown);
    assert_eq!((plan.inputs.len(), plan.overlaps.len()), (2, 1));
    h.settle();
    let keys = h.keys_levels();
    assert_eq!(keys.run_count(), 1);
    assert_eq!(
        entries_of(&keys.level(1)[0]),
        vec![
            (k(0), 1, owner(0)),
            (k(2), 5, owner(2)),
            (k(9), 1, owner(9))
        ]
    );
    h.check();
}

/// A level-1 run spanning keys 0 to 9 (two entries at `ts`), under level 0's key hull of the
/// tests below: level 0's byte rule then needs `B0 × l0_overlap_ratio ≥ O` (docs/internals/storage-and-wal.md).
fn fence(h: &mut Harness, ts: u64) {
    put_run(
        h,
        IDX_TREE,
        1,
        &[(k(0), ts, owner(0)), (k(9), ts, owner(9))],
    );
}

/// docs/internals/storage-and-wal.md (spec exit 3, `tombstone_push_down_waits_for_the_byte_rule`): a
/// tombstone-heavy level-0 run of a tree that is not idle waits for level 0's byte rule (no
/// push-down of its own, under traffic or without an idle interval or within the cost limit),
/// then leaves with the other level-0 runs in the L0 → L1 merge, and its tombstone drops at the
/// base level.
#[test]
fn tombstone_push_down_waits_for_the_byte_rule() {
    let config = CompactionConfig {
        l0_trigger: 3,
        idle_wal_bytes: 1_000,
        level_base_bytes: 1 << 30,
        ..tiny_config()
    };
    let mut h = Harness::with_space(config, KEYS, 400);
    // A wide level 1 (O far above the level-0 bytes).
    let wide: Vec<Entry> = std::iter::once(0)
        .chain(100..400)
        .map(|n| (k(n), 1, owner(n)))
        .collect();
    put_run(&mut h, IDX_TREE, 1, &wide);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 2, owner(1))]);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 4, None), (k(2), 5, owner(2))]);
    h.horizon = 6;
    let keys = h.keys_levels().clone();
    let pick = |activity| Picker::new().pick_with(&keys, Timestamp::new(6), &config, activity);
    let busy = pick(TreeActivity::TRAFFIC);
    assert!(busy.is_none(), "no push-down under traffic: {busy:?}");
    let quiet = |idle_wal| TreeActivity {
        traffic: false,
        idle_wal,
    };
    assert!(
        pick(quiet(None)).is_none(),
        "no push-down without an idle interval"
    );
    let bytes = keys.level_bytes(0) + keys.level_bytes(1);
    let limit = config.idle_wal_bytes.max(4 * bytes);
    assert!(pick(quiet(Some(limit - 1))).is_none(), "the cost limit");
    let plan = pick(quiet(Some(limit))).unwrap();
    assert_eq!(plan.kind, CompactionKind::PushDown, "an idle push-down");
    // Under traffic: the byte rule holds once level 0 has `l0_trigger` runs and
    // `B0 × l0_overlap_ratio ≥ O`.
    h.traffic = true;
    put_run(&mut h, IDX_TREE, 0, &[(k(3), 6, owner(3))]);
    assert!(
        Picker::new()
            .pick_with(
                h.keys_levels(),
                Timestamp::new(6),
                &config,
                TreeActivity::TRAFFIC
            )
            .is_none_or(|p| p.kind == CompactionKind::IntraL0),
        "below the byte rule at the default ratio"
    );
    h.config = CompactionConfig {
        l0_overlap_ratio: 1_000,
        ..config
    };
    let plan = Picker::new()
        .pick_with(
            h.keys_levels(),
            Timestamp::new(6),
            &h.config,
            TreeActivity::TRAFFIC,
        )
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::Merge, "the byte rule");
    assert_eq!((plan.inputs.len(), plan.overlaps.len()), (3, 1));
    h.settle();
    let keys = h.keys_levels();
    assert!(keys.level(0).is_empty());
    let got: Vec<Entry> = keys.level(1).iter().flat_map(entries_of).collect();
    let mut want = wide.clone();
    want.insert(1, (k(2), 5, owner(2)));
    want.insert(2, (k(3), 6, owner(3)));
    assert_eq!(
        got, want,
        "the tombstone and the value it hides dropped at the base level"
    );
    h.check();
}

/// docs/internals/storage-and-wal.md: a level 0 without level-1 overlap (`O = 0`) goes into level 1 whatever its
/// run count, under traffic too (a merge when it holds garbage, else a trivial move). Work
/// item 9's trivial push-down under traffic is subsumed: a level-0 push-down without overlap is
/// rule 1's step.
#[test]
fn level_zero_without_overlap_goes_down_under_traffic() {
    let config = CompactionConfig {
        l0_trigger: 100,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    h.traffic = true;
    // Below the level-0 run (so it is not at its base level) but not in L1.
    put_run(&mut h, IDX_TREE, 2, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 0, &[(k(1), 4, None), (k(2), 5, owner(2))]);
    h.horizon = 5;
    assert!(!at_base(h.keys_levels(), 0, 0));
    let plan = Picker::new()
        .pick_with(
            h.keys_levels(),
            Timestamp::new(5),
            &config,
            TreeActivity::TRAFFIC,
        )
        .expect("rule 1 under traffic");
    assert_eq!(
        (plan.kind, plan.level, plan.output_level),
        (CompactionKind::Merge, 0, 1),
        "{plan:?}"
    );
    h.compact_steps(IDX_TREE, 100);
    assert!(h.keys_levels().level(0).is_empty());
    assert_eq!(
        entries_of(&h.keys_levels().level(1)[0]),
        vec![(k(1), 4, None), (k(2), 5, owner(2))],
        "the tombstone kept over level 2"
    );
    // Without garbage: a trivial move.
    put_run(&mut h, IDX_TREE, 0, &[(k(20), 6, owner(20))]);
    let plan = Picker::new()
        .pick_with(
            h.keys_levels(),
            Timestamp::new(5),
            &config,
            TreeActivity::TRAFFIC,
        )
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::TrivialMove, "{plan:?}");
    h.check();
}

#[test]
fn tombstones_are_pushed_down_level_by_level() {
    // Merges: L1 → L2 (the L2 run's key 2 is at its base level there: dropped), then L2 → L3
    // (key 1's base level: dropped).
    let config = CompactionConfig {
        level_base_bytes: 1 << 30,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 3, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 2, &[(k(2), 2, owner(2))]);
    put_run(&mut h, IDX_TREE, 1, &[(k(1), 5, None), (k(2), 6, None)]);
    h.horizon = 6;
    h.compact_steps(IDX_TREE, 100);
    assert!(h.keys_levels().level(1).is_empty());
    assert_eq!(
        entries_of(&h.keys_levels().level(2)[0]),
        vec![(k(1), 5, None)],
        "key 2 dropped at its base level, key 1's tombstone kept over L3"
    );
    h.check();
    h.settle();
    assert_eq!(h.keys_levels().run_count(), 0);
    assert_eq!(h.kinds.get("PushDown@L1"), Some(&1));
    assert_eq!(h.kinds.get("PushDown@L2"), Some(&1));
    h.check();
    // Without overlap below, the push-down is a trivial move (drops deferred to the base
    // level): L1 → L2 → L3 by edits, then the merge into L4 drops everything.
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 4, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 1, &[(k(1), 5, None), (k(2), 6, None)]);
    let moved = h.keys_levels().level(1)[0].id();
    h.horizon = 6;
    let files = h.next_id;
    for l in 2..=3 {
        h.compact_steps(IDX_TREE, 100);
        assert_eq!(h.keys_levels().level(l)[0].id(), moved, "moved to L{l}");
        h.check();
    }
    assert_eq!(h.next_id, files, "no file written by the moves");
    h.settle();
    assert_eq!(h.keys_levels().run_count(), 0);
    for kind in ["TrivialMove@L1", "TrivialMove@L2", "PushDown@L3"] {
        assert_eq!(h.kinds.get(kind), Some(&1), "{kind}: {:?}", h.kinds);
    }
    h.check();
}

#[test]
fn key_disjoint_level_zero_runs_move_together() {
    // Insert-only flushes of increasing keys: the level-0 compaction moves every run by an
    // edit (key-disjoint, no garbage, nothing below); an overlapping run makes it a merge.
    let mut h = Harness::new(tiny_config());
    for batch in 0..2u64 {
        let w: Vec<_> = (0..4).map(|i| (KEYS + batch * 4 + i, Some(i))).collect();
        h.commit(&w);
        h.freeze();
        h.flush_steps(1_000);
    }
    let files = h.next_id;
    for tree in TREES {
        let l0: Vec<FileId> = h
            .version
            .tree(tree)
            .level(0)
            .iter()
            .map(|r| r.id())
            .collect();
        assert_eq!(l0.len(), 2);
        let plan = Picker::new()
            .pick(h.version.tree(tree), Timestamp::ZERO, &h.config)
            .unwrap();
        assert_eq!(plan.kind, CompactionKind::TrivialMove, "{tree:?}");
        assert_eq!(plan.inputs.len(), 2);
        h.compact_steps(tree, 1);
        let levels = h.version.tree(tree);
        assert!(levels.level(0).is_empty());
        let l1: Vec<FileId> = levels.level(1).iter().map(|r| r.id()).collect();
        assert_eq!(l1, vec![l0[1], l0[0]], "the same files, by key");
    }
    assert_eq!(h.next_id, files, "no file written");
    h.check();
    // Two more flushes, the second overlapping the first: merged.
    h.commit(&[(KEYS + 8, Some(1)), (KEYS + 10, Some(1))]);
    h.freeze();
    h.flush_steps(1_000);
    h.commit(&[(KEYS + 9, Some(2))]);
    h.freeze();
    h.flush_steps(1_000);
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::ZERO, &h.config)
        .unwrap();
    assert_eq!(plan.kind, CompactionKind::Merge);
    h.compact_steps(IDX_TREE, 1_000);
    h.check();
}

#[test]
fn steps_are_bounded_by_entries_read_over_garbage() {
    // 3 000 versions of one key: a flush at H = now writes one entry, in steps of ≤ 1 024
    // entries read.
    let mut h = Harness::new(tiny_config());
    for v in 0..3_000 {
        h.commit(&[(1, Some(v))]);
    }
    h.freeze();
    h.horizon = h.now;
    let mut steps = 0;
    while !h.frozen.is_empty() {
        h.flush_steps(1);
        steps += 1;
    }
    assert!(
        steps >= 6,
        "two trees of 3 000 entries read in {steps} steps"
    );
    assert_eq!(h.keys_levels().level(0)[0].props().entries, 1);
    // A compaction over garbage: two L0 runs of 1 500 versions each, merged at H = now.
    let mut h = Harness::new(tiny_config());
    for half in 0..2u64 {
        let entries: Vec<_> = (0..1_500u64)
            .rev()
            .map(|i| (k(1), half * 1_500 + i + 1, owner(i)))
            .collect();
        put_run(&mut h, IDX_TREE, 0, &entries);
    }
    h.horizon = h.now;
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::new(h.now), &h.config)
        .unwrap();
    let mut job = Compaction::new(plan, &h.config);
    let vfs = h.vfs.clone();
    let mut steps = 0;
    while !job.is_done() {
        let w = job.step(&vfs, &mut h.allocator()).unwrap();
        check_step(w);
        steps += 1;
    }
    assert!(steps >= 3, "3 000 entries read in {steps} steps");
    let out = job.finish();
    assert_eq!(out.stats.entries_read, 3_000);
    assert_eq!(out.stats.entries_written, 1);
}

#[test]
fn merge_outputs_split_at_the_target_between_keys() {
    let config = CompactionConfig {
        l0_trigger: 1,
        run_target_bytes: 300,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    let mut entries = Vec::new();
    for key in 0..KEYS {
        for t in (1..=5).rev() {
            entries.push((k(key), key * 10 + t, owner(t)));
        }
    }
    put_run(&mut h, IDX_TREE, 0, &entries);
    h.compact_steps(IDX_TREE, 10_000);
    let l1 = h.keys_levels().level(1);
    assert!(l1.len() > 2, "{} outputs", l1.len());
    for w in l1.windows(2) {
        assert!(w[0].props().max_key < w[1].props().min_key);
    }
    h.check();
}

#[test]
fn shapes_and_stale_edits_are_rejected() {
    let mut h = Harness::new(tiny_config());
    put_run(
        &mut h,
        IDX_TREE,
        1,
        &[(k(1), 1, owner(1)), (k(3), 2, owner(3))],
    );
    put_run(&mut h, IDX_TREE, 2, &[(k(2), 3, owner(2))]);
    let a = h.keys_levels().level(1)[0].clone();
    let b = h.keys_levels().level(2)[0].clone();
    // Overlapping runs in one level ≥ 1.
    let err = Levels::new(IDX_TREE, TABLE, vec![vec![], vec![a.clone(), b.clone()]]).unwrap_err();
    assert!(matches!(err, Error::StorageCorrupted(_)), "{err:?}");
    // Level 0 out of timestamp order (the older run first).
    let err = Levels::new(IDX_TREE, TABLE, vec![vec![a.clone(), b.clone()]]).unwrap_err();
    assert!(matches!(err, Error::StorageCorrupted(_)), "{err:?}");
    // A run of another tree.
    let err = Levels::new(Tree::Rows, TABLE, vec![vec![a.clone()]]).unwrap_err();
    assert!(matches!(err, Error::StorageCorrupted(_)), "{err:?}");
    // A stale edit: an input left the tree.
    let edit = LevelEdit {
        removed: vec![(1, FileId(999))],
        level: 2,
        added: vec![],
        deep: deep_fingerprint(&h.manifest[1]),
    };
    assert!(!edit.is_current(&h.manifest[1]));
    assert!(edit.apply(&h.manifest[1]).is_err());
    // A stale edit: its inputs are there, but a level ≥ 1 changed since the pick (a run
    // added below the output level could hold a value its tombstones must hide).
    let config = CompactionConfig {
        level_base_bytes: 1,
        level_ratio: 1_000_000,
        ..tiny_config()
    };
    let plan = Picker::new()
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    let edit = plan.edit(vec![]);
    assert_eq!(edit.deep, h.keys_levels().deep_fingerprint());
    assert!(edit.is_current(&h.manifest[1]));
    put_run(&mut h, IDX_TREE, 0, &[(k(9), 9, owner(9))]);
    assert!(
        edit.is_current(&h.manifest[1]),
        "level-0 additions keep it current"
    );
    put_run(&mut h, IDX_TREE, 4, &[(k(1), 0, owner(0))]);
    assert!(!edit.is_current(&h.manifest[1]), "a level ≥ 1 changed");
    assert!(edit.apply(&h.manifest[1]).is_err());
}

#[test]
fn scores_pick_the_highest_level_and_round_robin() {
    let config = CompactionConfig {
        l0_trigger: 10,
        level_base_bytes: 1,
        level_ratio: 1_000_000,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    put_run(&mut h, IDX_TREE, 1, &[(k(1), 1, owner(1))]);
    put_run(&mut h, IDX_TREE, 1, &[(k(5), 2, owner(5))]);
    let mut picker = Picker::new();
    let first = picker
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    let second = picker
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    let third = picker
        .pick(h.keys_levels(), Timestamp::ZERO, &config)
        .unwrap();
    assert_eq!(first.level, 1);
    assert_ne!(first.inputs[0].id(), second.inputs[0].id(), "round robin");
    assert_eq!(first.inputs[0].id(), third.inputs[0].id(), "wraps");
    assert_eq!(first.kind, CompactionKind::TrivialMove);
}

#[test]
fn every_kind_occurs_in_random_histories() {
    // Deterministic coverage of the proptest's operations: merges, trivial moves, GC
    // rewrites, push-downs and intra-L0 merges (docs/internals/storage-and-wal.md) all happen.
    use rand::{RngExt, SeedableRng};
    let seed = rizzdb_seed::env_seed().unwrap_or(0x13b4);
    eprintln!("seed={seed} reproduce: RIZZDB_SEED={seed} cargo nextest run every_kind_occurs");
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let mut total: BTreeMap<String, u64> = BTreeMap::new();
    for round in 0..30 {
        // Every other history on deep trees (a larger key space, longer), so kinds occur below
        // L1 too.
        let deep = round % 2 == 1;
        // Every fourth history: many keys under a large level 1 (docs/internals/storage-and-wal.md), so level 0 stays
        // below the byte rule and its runs are merged within level 0 (groups and the cap).
        let wide = round % 4 == 0;
        let (keys, len) = if deep || wide {
            (DEEP_KEYS, 300)
        } else {
            (KEYS, 150)
        };
        let mut h = if deep {
            Harness::with_space(deep_config(), DEEP_KEYS, DEEP_SPACE)
        } else if wide {
            Harness::with_space(
                CompactionConfig {
                    level_base_bytes: 1 << 14,
                    l0_overlap_ratio: 1,
                    ..tiny_config()
                },
                DEEP_KEYS,
                DEEP_SPACE,
            )
        } else {
            Harness::new(tiny_config())
        };
        let mut ops = Vec::new();
        for _ in 0..len {
            let op = match rng.random_range(0..11) {
                10 => Op::Append(rng.random_range(1..6)),
                0..=4 => Op::Commit(
                    (0..rng.random_range(1..4))
                        .map(|_| {
                            let v = rng.random_range(0..1_000);
                            (rng.random_range(0..keys), rng.random_bool(0.6).then_some(v))
                        })
                        .collect(),
                ),
                5 => Op::Freeze,
                6 => Op::Flush(rng.random_range(1..6)),
                7 | 8 => Op::Compact(rng.random_bool(0.5), rng.random_range(1..6)),
                _ => Op::Horizon(rng.random_range(0..8)),
            };
            ops.push(op);
        }
        run_ops(&mut h, &ops);
        h.freeze();
        if deep {
            // Settled at a lagging horizon first: the second settle at `now` finds the garbage
            // the merges had to keep, in every level, with no score left (GC rewrites).
            h.horizon = h.horizon.max(h.now.saturating_sub(20));
            h.settle();
            h.check();
        }
        h.horizon = h.now;
        h.settle();
        h.check();
        for (kind, n) in &h.kinds {
            *total.entry(kind.clone()).or_default() += *n;
        }
    }
    eprintln!("{total:?}");
    for kind in ["flush", "Merge", "TrivialMove", "Gc", "PushDown", "IntraL0"] {
        assert!(
            total.get(kind).copied().unwrap_or(0) > 0,
            "{kind} never ran: {total:?}"
        );
    }
    // Per level: push-downs from L ≥ 1, GC rewrites at L ≥ 2, merges and moves below L1.
    let at = |kind: &str, from: usize| -> u64 {
        (from..LEVELS)
            .map(|l| total.get(&format!("{kind}@L{l}")).copied().unwrap_or(0))
            .sum()
    };
    assert!(at("PushDown", 1) > 0, "no push-down from L ≥ 1: {total:?}");
    assert!(at("Gc", 2) > 0, "no GC rewrite at L ≥ 2: {total:?}");
    assert!(at("Merge", 2) > 0, "no merge from L ≥ 2: {total:?}");
    assert!(
        at("TrivialMove", 1) > 0,
        "no trivial move from L ≥ 1: {total:?}"
    );
}

/// With `building` (docs/internals/indexes-and-segments.md), a tree whose level 5 (`LEVELS − 2`) is far over its
/// target never compacts it into the reserved last level, by score or by push-down of its
/// tombstones; no plan drops a tombstone; and a GC rewrite of its shadowed versions still runs.
/// Without `building` the same tree compacts level 5 down.
#[test]
fn a_building_tree_never_compacts_into_the_reserved_last_level() {
    let config = CompactionConfig {
        l0_trigger: 100,
        level_base_bytes: 1,
        level_ratio: 1,
        ..tiny_config()
    };
    let mut h = Harness::new(config);
    let l5 = rizzdb_lsm::LEVELS - 2;
    put_run(
        &mut h,
        IDX_TREE,
        l5,
        &[(k(1), 3, None), (k(2), 2, owner(2))],
    );
    let levels = h.keys_levels();
    let horizon = Timestamp::new(10);
    let normal = Picker::new()
        .pick_with(levels, horizon, &config, TreeActivity::IDLE)
        .unwrap();
    assert_eq!(normal.level, l5, "not building: level 5 is over its target");
    assert_eq!(normal.output_level, l5 + 1);
    let building = Picker::new().pick_rules(levels, horizon, &config, TreeActivity::IDLE, true);
    assert!(
        building.is_none(),
        "a building tree picks nothing into the last level: {building:?}"
    );
    // Shadowed versions in level 5 are still collected in place, and the plan keeps the
    // tombstone.
    put_run(
        &mut h,
        IDX_TREE,
        l5,
        &[(k(3), 5, None), (k(3), 4, owner(3))],
    );
    let levels = h.keys_levels();
    let gc = Picker::new()
        .pick_rules(levels, horizon, &config, TreeActivity::IDLE, true)
        .unwrap();
    assert_eq!(gc.kind, CompactionKind::Gc);
    assert_eq!(gc.output_level, l5);
    assert!(gc.keep_tombstones && !gc.at_base(&k(3)));
}

/// docs/internals/storage-and-wal.md (spec exit 3, `l0_score_zero_without_group`): a level 0 with `l0_trigger`
/// runs of dissimilar sizes, below the byte rule and the cap, scores 0, so GC still runs.
#[test]
fn l0_score_zero_without_group() {
    let config = CompactionConfig {
        l0_trigger: 2,
        level_base_bytes: 1 << 30,
        ..tiny_config()
    };
    let mut h = Harness::with_space(config, KEYS, 300);
    let wide: Vec<Entry> = (30..300).map(|n| (k(n), 1, owner(n))).collect();
    put_run(&mut h, IDX_TREE, 1, &wide);
    // A level-1 run with shadowed garbage (GC work at its base level).
    put_run(
        &mut h,
        IDX_TREE,
        2,
        &[(k(5), 3, owner(3)), (k(5), 2, owner(2))],
    );
    // Level 0: two runs more than 4 × apart, under the wide run's hull.
    let big: Vec<Entry> = (31..120).map(|n| (k(n), 5, owner(n))).collect();
    put_run(&mut h, IDX_TREE, 0, &big);
    put_run(&mut h, IDX_TREE, 0, &[(k(32), 6, owner(1))]);
    h.horizon = 6;
    let keys = h.keys_levels();
    let sizes: Vec<u64> = keys.level(0).iter().map(|r| r.run().file.len).collect();
    assert!(sizes[1] > 4 * sizes[0], "{sizes:?}");
    assert_eq!(
        rizzdb_lsm::compact::score(keys, 0, &config),
        Some((0, 1)),
        "no level-0 work"
    );
    let plan = Picker::new()
        .pick_with(keys, Timestamp::new(6), &config, TreeActivity::TRAFFIC)
        .unwrap();
    assert_eq!((plan.kind, plan.level), (CompactionKind::Gc, 2), "{plan:?}");
    h.check();
}

/// docs/internals/storage-and-wal.md (spec exit 3, `intra_l0_output_is_one_run`): an intra-L0 merge whose inputs
/// exceed `run_target_bytes` writes one run, at the merged runs' place in level 0.
#[test]
fn intra_l0_output_is_one_run() {
    let config = tiny_config(); // run target 700 bytes
    let mut h = Harness::new(config);
    let wide: Vec<Entry> = (0..64).map(|n| (k(n), 1, owner(n))).collect();
    put_run(&mut h, IDX_TREE, 1, &wide);
    for (i, ts) in [2u64, 3, 4].into_iter().enumerate() {
        let entries: Vec<Entry> = (0..40)
            .map(|n| (k(n + i as u64), ts, owner(ts * 100 + n)))
            .collect();
        put_run(&mut h, IDX_TREE, 0, &entries);
    }
    let input_bytes: u64 = h.keys_levels().level(0)[..2]
        .iter()
        .map(|r| r.run().file.len)
        .sum();
    assert!(input_bytes > 2 * config.run_target_bytes, "{input_bytes}");
    let plan = Picker::intra_l0(h.keys_levels(), 0..2, Timestamp::ZERO).unwrap();
    assert_eq!((plan.kind, plan.output_level), (CompactionKind::IntraL0, 0));
    h.compactions[1] = Some(Running {
        job: Compaction::new(plan, &config),
        at_pick: h.keys_levels().clone(),
    });
    h.compact_steps(IDX_TREE, 1_000_000);
    let l0 = h.keys_levels().level(0);
    assert_eq!(l0.len(), 2, "one output for two inputs");
    assert_eq!(
        (l0[0].props().min_ts, l0[0].props().max_ts),
        (Timestamp::new(3), Timestamp::new(4))
    );
    assert_eq!(
        l0[1].props().max_ts,
        Timestamp::new(2),
        "the oldest run stays behind it"
    );
    h.check();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

    /// docs/internals/storage-and-wal.md (spec exit 3, `intra_l0_merge_keeps_versions`): an intra-L0 merge of a
    /// random contiguous group of random level-0 runs (puts and tombstones, over older level-0
    /// runs and level-1 runs holding the same keys) at a random horizon writes exactly the drop
    /// rule's output of a merge of its inputs, with the older level-0 runs outside the group and
    /// level 1 as the older runs; reads at every `T ≥ H` equal the model.
    #[test]
    fn intra_l0_merge_keeps_versions(
        runs in prop::collection::vec(
            prop::collection::vec((0u64..12, prop::option::weighted(0.6, 0u64..100)), 1..8),
            2..7,
        ),
        l1 in prop::collection::vec(0u64..12, 0..8),
        from in 0usize..6,
        len in 1usize..6,
        back in 0u64..20,
    ) {
        let config = CompactionConfig { l0_trigger: 100, ..tiny_config() };
        let mut h = Harness::new(config);
        let mut ts = 1;
        if !l1.is_empty() {
            let mut keys = l1.clone();
            keys.sort_unstable();
            keys.dedup();
            let entries: Vec<Entry> = keys.iter().map(|n| (k(*n), 1, owner(*n))).collect();
            put_run(&mut h, IDX_TREE, 1, &entries);
        }
        // Level 0, oldest first; versions newest first per key within a run.
        for writes in &runs {
            let mut entries: Vec<Entry> = Vec::new();
            let mut by_key: BTreeMap<u64, Vec<(u64, Option<u64>)>> = BTreeMap::new();
            for (n, v) in writes {
                ts += 1;
                by_key.entry(*n).or_default().push((ts, *v));
            }
            for (n, versions) in by_key {
                for (t, v) in versions.into_iter().rev() {
                    entries.push((k(n), t, v.map(RunValue::Owner)));
                }
            }
            put_run(&mut h, IDX_TREE, 0, &entries);
        }
        h.horizon = ts.saturating_sub(back);
        let n0 = h.keys_levels().level(0).len();
        let from = from.min(n0 - 1);
        let to = (from + len).min(n0);
        let plan = Picker::intra_l0(h.keys_levels(), from..to, Timestamp::new(h.horizon)).unwrap();
        h.compactions[1] = Some(Running {
            job: Compaction::new(plan, &config),
            at_pick: h.keys_levels().clone(),
        });
        // `install_compaction` checks the output against the drop rule over the inputs with
        // the test's own base check.
        h.compact_steps(IDX_TREE, 1_000_000);
        prop_assert!(h.compactions[1].is_none());
        prop_assert!(h.keys_levels().level(0).len() <= n0 - (to - from) + 1);
        h.check();
    }
}

/// Review of 26a/4 (regression): with `l0_trigger` 1 a level-0 run below the byte rule over a
/// large level 1 is no one-run "group" (which rewrote the run into an equal copy forever):
/// picking ends, and the run stays in level 0 until the byte rule or an idle push-down.
#[test]
fn l0_trigger_one_terminates() {
    let config = CompactionConfig {
        l0_trigger: 1,
        level_base_bytes: 1 << 30,
        ..tiny_config()
    };
    let mut h = Harness::with_space(config, KEYS, 400);
    let wide: Vec<Entry> = (100..400).map(|n| (k(n), 1, owner(n))).collect();
    put_run(&mut h, IDX_TREE, 1, &wide);
    put_run(
        &mut h,
        IDX_TREE,
        0,
        &[(k(150), 2, owner(2)), (k(160), 3, owner(3))],
    );
    assert!(
        Picker::new()
            .pick_with(
                h.keys_levels(),
                Timestamp::ZERO,
                &config,
                TreeActivity::TRAFFIC
            )
            .is_none(),
        "no one-run intra-L0 merge"
    );
    h.settle();
    assert_eq!(h.kinds.get("IntraL0"), None);
    h.check();
}
