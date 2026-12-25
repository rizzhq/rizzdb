//! The `writer` mutex and the published roots: the active memtable's writers, the
//! published and frozen memtables, freezes and the memtable run merge.

use rizzdb_core::Timestamp;
use rizzdb_lsm::colscan::ColumnScanInput;
use rizzdb_lsm::memtable::{DeltaRoot, DeltaWriter};
use rizzdb_lsm::{KeyLogRoot, KeyLogWriter, Mem, Tree, Version};

use rizzdb_sync::locks::LockClass;
use rizzdb_sync::sync::Ordering;

#[cfg(doc)]
use super::LsmEnv;
use super::{LsmAuthority, SchemaSnapshot, Sources, Tokened};

/// The active memtable's writers (commit section only): the row tree's delta log and one key
/// log per key-form ordered-index tree (including the primary-key index when keyed).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(super) struct MemWriter {
    pub(super) rows: DeltaWriter,
    pub(super) logs: Vec<(Tree, KeyLogWriter)>,
    pub(super) first_ts: Option<Timestamp>,
    /// The WAL append counter when the oldest entry was applied (the WAL-retention rule; ADR
    /// 0037 decision 1).
    pub(super) first_wal: Option<u64>,
}

impl MemWriter {
    /// Whether no tree holds an entry.
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.logs.iter().all(|(_, l)| l.is_empty())
    }

    /// The trees of the memtable, in list order.
    pub(super) fn trees(&self) -> Vec<Tree> {
        std::iter::once(Tree::Rows)
            .chain(self.logs.iter().map(|(t, _)| *t))
            .collect()
    }
}

/// A published memtable of every tree.
#[derive(Clone)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct MemRoot {
    pub(super) rows: DeltaRoot,
    /// One key log per key-form ordered-index tree, in the writer's order.
    pub(super) logs: Vec<(Tree, KeyLogRoot)>,
    /// Heap bytes (`heap_bytes` of every tree).
    pub(super) bytes: usize,
    /// Heap bytes of the key-form logs alone (`KeyLogRoot::heap_bytes`, included in `bytes`).
    pub(super) key_bytes: usize,
    /// The oldest entry's timestamp.
    pub(super) first_ts: Option<Timestamp>,
    /// The WAL append counter when the oldest entry was applied (the WAL-retention rule).
    pub(super) first_wal: Option<u64>,
}

impl MemRoot {
    #[cfg(all(test, not(loom)))]
    fn is_empty(&self) -> bool {
        self.rows.version_count() == 0 && self.logs.iter().all(|(_, l)| l.is_empty())
    }

    /// The key log of `tree`, if this memtable has one.
    pub(super) fn log(&self, tree: Tree) -> Option<&KeyLogRoot> {
        self.logs.iter().find(|(t, _)| *t == tree).map(|(_, l)| l)
    }

    /// Whether `tree`'s part of the memtable holds an entry.
    pub(super) fn has_entries(&self, tree: Tree) -> bool {
        match tree {
            Tree::Rows => self.rows.version_count() > 0,
            _ => self.log(tree).is_some_and(|l| !l.is_empty()),
        }
    }
}

/// A frozen memtable: immutable, flushed oldest first.
pub(crate) struct Frozen {
    pub(super) mem: MemRoot,
    /// The schema current at the freeze (every row of the memtable is at or below
    /// its definition); the flush writes with it.
    pub(super) schema: std::sync::Arc<SchemaSnapshot>,
    /// Every commit of the table at or below it is in this or an older memtable.
    pub(super) freeze_ts: Timestamp,
    /// The table's next row sequence at `freeze_ts` (committed rows).
    pub(super) next_sequence: u64,
    /// Live bytes at `freeze_ts`.
    pub(super) live_bytes: u64,
    /// [`LsmEnv::wal_position`] at the freeze: the table's WAL position once this memtable's
    /// flush is installed (work item 9).
    pub(super) freeze_wal: u64,
    /// The flush's identity check at install.
    pub(super) token: u64,
    /// When true, flushing this frozen memtable writes its L0 runs to disk and attaches them
    /// in memory (`d.uninstalled`) without advancing the durable manifest `replay_from` until
    /// the final chunk of a chunked transaction flushes (`ADR-0081`).
    pub(super) spill_only: bool,
}

impl Tokened for Frozen {
    fn token(&self) -> u64 {
        self.token
    }
}

/// What a reader loads: the active memtable, the frozen ones (newest first), the `Version`
/// and the number of uninstalled flushes (their runs are in the version; `begin_checkpoint`'s
/// dirty rule).
pub(crate) type LsmRoot = Sources<MemRoot, Frozen, Version>;

impl Sources<MemRoot, Frozen, Version> {
    /// The column scan's input from a loaded root (an associated function: the loom switch's
    /// `Arc` is not a receiver type): the root itself as the hold, the memtables' row roots in
    /// the order the scan reads them (active, then frozen newest first) and the version.
    pub(super) fn column_scan_input(root: rizzdb_sync::sync::Arc<Self>) -> ColumnScanInput {
        ColumnScanInput::new(root, |root| {
            let mems = std::iter::once(root.mem.rows.clone())
                .chain(root.frozen.iter().map(|f| f.mem.rows.clone()))
                .collect();
            let version = root.version.clone();
            (mems, version)
        })
    }

    pub(super) fn row_mems(&self) -> Vec<Mem<'_>> {
        std::iter::once(Mem::Rows(&self.mem.rows))
            .chain(self.frozen.iter().map(|f| Mem::Rows(&f.mem.rows)))
            .collect()
    }

    /// The memtables of key-form tree `tree`, newest first (a memtable without the tree is
    /// skipped).
    pub(super) fn log_mems(&self, tree: Tree) -> Vec<Mem<'_>> {
        std::iter::once(&self.mem)
            .chain(self.frozen.iter().map(|f| &f.mem))
            .filter_map(|m| m.log(tree).map(Mem::Keys))
            .collect()
    }
}

/// A computed memtable run merge (outside every lock), installed in the commit section.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct MemMerge {
    rows: Option<rizzdb_lsm::memtable::MergedRun>,
    logs: Vec<(Tree, rizzdb_lsm::keylog::MergedKeyRun)>,
}

impl LsmAuthority {
    pub(crate) fn load(&self) -> rizzdb_sync::sync::Arc<LsmRoot> {
        self.publisher.load(&self.locks)
    }

    /// Whether this LSM table has any frozen memtables awaiting flush.
    pub fn has_frozen(&self) -> bool {
        !self.load().frozen.is_empty()
    }

    /// Empty writers of `trees` (the row tree and the key-form trees, in list order).
    pub(super) fn fresh_writer(&self, trees: &[Tree]) -> MemWriter {
        MemWriter {
            rows: DeltaWriter::new(
                self.schema().mem_schema.clone(),
                0,
                self.chunk_entries,
                self.chunk_entries,
            ),
            logs: trees
                .iter()
                .filter(|t| t.is_key_form())
                .map(|t| {
                    (
                        *t,
                        KeyLogWriter::new(self.chunk_entries, self.chunk_entries),
                    )
                })
                .collect(),
            first_ts: None,
            first_wal: None,
        }
    }

    pub(super) fn mem_root(w: &MemWriter) -> MemRoot {
        let rows = w.rows.root();
        let logs: Vec<(Tree, KeyLogRoot)> = w.logs.iter().map(|(t, l)| (*t, l.root())).collect();
        let key_bytes: usize = logs.iter().map(|(_, l)| l.heap_bytes()).sum();
        let bytes = rows.heap_bytes() + key_bytes;
        MemRoot {
            rows,
            logs,
            bytes,
            key_bytes,
            first_ts: w.first_ts,
            first_wal: w.first_wal,
        }
    }

    /// Publishes a root with `mem` as the active memtable and `frozen` pushed in front of the
    /// current frozen list (`install` held for O(frozen) work; the old root dropped after).
    pub(super) fn publish_mem(&self, mem: MemRoot, frozen: Option<std::sync::Arc<Frozen>>) {
        let froze = frozen.is_some();
        let added = mem.bytes + frozen.as_ref().map_or(0, |f| f.mem.bytes);
        let added_keys = mem.key_bytes + frozen.as_ref().map_or(0, |f| f.mem.key_bytes);
        let old = self.publisher.publish_mem(&self.locks, mem, frozen);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        self.env
            .counters
            .key_log_delta(added_keys, old.mem.key_bytes);
        drop(old);
        if froze {
            self.note_storage_news();
            self.env.progress.bump();
        }
    }

    /// Freezes the writer's memtable at `freeze_ts` (writer held; commit section): empty
    /// writers replace it, and a root with the frozen memtable in front is published.
    pub(super) fn freeze_locked(&self, w: &mut MemWriter, freeze_ts: Timestamp) {
        self.freeze_locked_with(w, freeze_ts, false);
    }

    /// Like [`Self::freeze_locked`], marking the frozen memtable as `spill_only` when an
    /// intermediate chunk of a chunked transaction freezes mid-commit (`ADR-0081`).
    pub(super) fn freeze_locked_with(
        &self,
        w: &mut MemWriter,
        freeze_ts: Timestamp,
        spill_only: bool,
    ) {
        let mem = Self::mem_root(w);
        *w = self.fresh_writer(&w.trees());
        let frozen = std::sync::Arc::new(Frozen {
            mem,
            schema: self.schema(),
            freeze_ts,
            next_sequence: self.committed_next.load(Ordering::Relaxed),
            live_bytes: self.live_bytes.load(Ordering::Relaxed),
            freeze_wal: self.env.wal_position(),
            token: self.next_token.fetch_add(1, Ordering::Relaxed),
            spill_only,
        });
        self.publish_mem(Self::mem_root(w), Some(frozen));
    }

    /// A drained commit-section step (the caller holds the commit mutex): freezes the active
    /// memtable at `at` (the section's `visible_ts`, at or above `applied`) if it
    /// is non-empty. Returns whether it froze. The callers take `at` from
    /// `EngineInner::drained_visible_ts`, which asserts the drain: replay would skip a
    /// sequenced, unpublished commit at or below a later freeze point.
    pub fn freeze_at(&self, at: Timestamp) -> bool {
        rizzdb_sync::locks::assert_held(rizzdb_sync::locks::rank::COMMIT, "freeze_at");
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        if w.is_empty() {
            return false;
        }
        debug_assert!(
            self.applied.load(Ordering::Relaxed) <= at.get(),
            "a freeze point at or above the last applied commit"
        );
        self.freeze_locked(&mut w, at);
        true
    }

    /// **Tests:** [`LsmAuthority::freeze_at`] the last applied commit.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn freeze(&self) -> bool {
        let _commit = rizzdb_sync::locks::ranked(rizzdb_sync::locks::rank::COMMIT);
        self.freeze_at(Timestamp::new(self.applied.load(Ordering::Relaxed)))
    }

    /// Storage step 2: the next tiered run merge of the active memtable's row and key logs,
    /// computed from the published root outside every lock (`None`: nothing to merge).
    pub fn memtable_merge(&self) -> Option<MemMerge> {
        let root = self.load();
        let policy = self.env.run_merge_policy;
        let rows = root.mem.rows.merge_runs(policy);
        let logs: Vec<(Tree, rizzdb_lsm::keylog::MergedKeyRun)> = root
            .mem
            .logs
            .iter()
            .filter_map(|(t, l)| Some((*t, l.merge_runs(policy)?)))
            .collect();
        (rows.is_some() || !logs.is_empty()).then_some(MemMerge { rows, logs })
    }

    /// Installs `merged` into the active memtable's writers and publishes the root (the
    /// caller holds the commit section, maintenance priority; O(runs)). A merge of a memtable
    /// frozen meanwhile does not install. Returns whether one did.
    pub fn install_memtable_merge(&self, merged: MemMerge) -> bool {
        rizzdb_sync::locks::assert_held(rizzdb_sync::locks::rank::COMMIT, "install_memtable_merge");
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        let mut installed = false;
        if let Some(m) = merged.rows {
            installed |= w.rows.install_merged_run(m);
        }
        for (tree, m) in merged.logs {
            if let Some((_, log)) = w.logs.iter_mut().find(|(t, _)| *t == tree) {
                installed |= log.install_merged_run(m);
            }
        }
        if installed {
            let mem = Self::mem_root(&w);
            self.publish_mem(mem, None);
            self.env.counters.run_merges.fetch_add(1, Ordering::Relaxed);
        }
        installed
    }
}

#[cfg(all(test, not(loom)))]
impl LsmAuthority {
    /// Whether the active memtable is empty (tests).
    pub(crate) fn active_is_empty(&self) -> bool {
        self.load().mem.is_empty()
    }
}
