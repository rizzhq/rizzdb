//! Inspection: `impl TableProbe`, the counters and the test hook setters.

use std::collections::BTreeSet;

use rizzdb_core::{Result, Timestamp};
#[cfg(feature = "testing")]
use rizzdb_core::{Row, RowId};
use rizzdb_log::files::FileId;
use rizzdb_lsm::{LEVELS, Levels, Tree};

#[cfg(feature = "testing")]
use crate::table::ApplySink;
use crate::table::TableProbe;
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, LsmConfig, LsmRoot, std_lock};

/// Counters of an LSM authority (tests and measurements).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LsmStatus {
    /// Frozen memtables.
    pub frozen: usize,
    /// Flushes installed in memory only, not yet named by a manifest.
    pub uninstalled: usize,
    /// Runs per level of the row tree.
    pub row_runs: [usize; LEVELS],
    /// Runs per level of the key tree.
    pub key_runs: [usize; LEVELS],
    /// Whether the table has a manifest entry.
    pub has_entry: bool,
    /// The timestamp of the active memtable's oldest entry.
    pub active_since: Option<Timestamp>,
    /// Flushes completed (in memory or durable).
    pub flushes: u64,
    /// Compactions installed.
    pub compactions: u64,
    /// Replay spills skipped because the pre-replay lease was used up.
    pub spills_skipped: u64,
    /// Heap bytes of the active memtable.
    pub active_bytes: usize,
    /// Heap bytes of the active and frozen memtables.
    pub memtable_bytes: usize,
    /// Trees whose compaction met corrupt data and stopped (`[rows, keys]`).
    pub corrupt: [bool; 2],
    /// Run metadata pinned by the published `Version` (index, filter and properties of every
    /// run; one quarter of the memory budget).
    pub metadata_bytes: usize,
    /// Bytes of the run files the published `Version` names (every tree).
    pub run_bytes: u64,
    /// The table's ordered-index trees.
    pub index_trees: usize,
    /// Runs of every ordered-index tree.
    pub index_runs: usize,
    /// Ordered-index trees whose compaction met corrupt data.
    pub corrupt_index_trees: usize,
    /// Of `run_bytes`, the row tree's (column or row format on disk).
    pub row_run_bytes: u64,
    /// Measurement: data blocks of the row tree's runs, entries or column blocks
    /// (the block cache's unit; `row_run_bytes / row_blocks` is the average block's file
    /// bytes, metadata included).
    pub row_blocks: usize,
    /// Level 0's run file bytes, row tree and key tree.
    pub level0_bytes: [u64; 2],
}

/// Test hook run inside `installed` between the `Version` build and the root swap.
#[cfg(feature = "testing")]
pub(crate) type InstallHook = std::sync::Arc<dyn Fn() + Send + Sync>;

impl std::fmt::Debug for LsmAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LsmAuthority")
            .field("table", &self.def.id)
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl LsmAuthority {
    /// **Test only:** a hook run inside `installed` between the `Version` build and the swap.
    #[cfg(feature = "testing")]
    pub(crate) fn set_install_hook(&self, hook: Option<InstallHook>) {
        *std_lock(&self.install_hook) = hook;
    }

    /// **Test only:** a hook run by a flush between its job's end and its install.
    #[cfg(feature = "testing")]
    pub(crate) fn set_flush_hook(&self, hook: Option<InstallHook>) {
        *std_lock(&self.flush_hook) = hook;
    }

    /// The table's trees in list order (the published `Version`'s).
    pub(crate) fn trees(&self) -> Vec<Tree> {
        self.load()
            .version
            .trees()
            .iter()
            .map(Levels::tree)
            .collect()
    }

    /// The table's trees ordered for compaction stepping (`ADR-0014`): stalled trees
    /// (`>= l0_stop`) first, then slowdown trees (`>= effective_l0_slowdown()`), then trees at or
    /// above `l0_trigger` (each tier ordered by level-0 run count descending, tie-broken by list
    /// order), followed by remaining trees in list order.
    pub(crate) fn compaction_trees(&self) -> Vec<Tree> {
        let root = self.load();
        let stop = self.config.l0_stop.max(1);
        let slowdown = self.config.effective_l0_slowdown();
        let trigger = self.config.l0_trigger.max(1);
        let mut ordered: Vec<(u8, std::cmp::Reverse<usize>, usize, Tree)> = root
            .version
            .trees()
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let l0 = t.level(0).len();
                let (tier, prio) = if l0 >= stop {
                    (0, l0)
                } else if slowdown.is_some_and(|s| l0 >= s) {
                    (1, l0)
                } else if l0 >= trigger {
                    (2, l0)
                } else {
                    (3, 0)
                };
                (tier, std::cmp::Reverse(prio), idx, Levels::tree(t))
            })
            .collect();
        ordered.sort_unstable();
        ordered.into_iter().map(|(_, _, _, tree)| tree).collect()
    }

    /// Level-0 runs of `tree` in the published root (0 for a tree the table lacks).
    pub(crate) fn level0_runs(&self, tree: Tree) -> usize {
        self.load()
            .version
            .get(tree)
            .map_or(0, |l| l.level(0).len())
    }

    /// The row tree's runs in the published root, level 0 first (tests: the directory's
    /// exactness, review of A3–A4 L1).
    pub(crate) fn row_runs(&self) -> Vec<std::sync::Arc<rizzdb_lsm::RunHandle>> {
        let root = self.load();
        (0..LEVELS)
            .flat_map(|l| root.version.rows().level(l).to_vec())
            .collect()
    }

    /// Histogram of the row tree's groups by their
    /// entries, `out[k]` counting those with `2^k ≤ entries < 2^(k + 1)`, over every run of
    /// the published root. Before run format 2 a group is one block: a column block's
    /// entries come from its header (the cache's bytes or the file, never inserting), an
    /// entries block's from a read that bypasses the cache. Measurement only: it reads every
    /// block of the tree.
    pub(crate) fn group_histogram(&self) -> Result<Vec<u64>> {
        let root = self.load();
        let mut out = vec![0u64; 21];
        for l in 0..LEVELS {
            for run in root.version.rows().level(l) {
                for b in 0..run.block_count() {
                    let entries = match run.format() {
                        rizzdb_lsm::colblock::BlockFormat::Columns(_) => run.read_raw(b)?.entries(),
                        rizzdb_lsm::colblock::BlockFormat::Entries => run.read_block(b)?.len(),
                    };
                    let k = (usize::BITS - 1 - entries.max(1).leading_zeros()) as usize;
                    out[k.min(20)] += 1;
                }
            }
        }
        Ok(out)
    }

    /// Counters.
    pub(crate) fn status(&self) -> LsmStatus {
        let root = self.load();
        let mut row_runs = [0; LEVELS];
        let mut key_runs = [0; LEVELS];
        for (l, n) in row_runs.iter_mut().enumerate() {
            *n = root.version.rows().level(l).len();
        }
        let pk_tree = self.def.primary_key_index.map(Tree::Index);
        let pk_levels = pk_tree.and_then(|t| root.version.get(t));
        if let Some(levels) = pk_levels {
            for (l, n) in key_runs.iter_mut().enumerate() {
                *n = levels.level(l).len();
            }
        }
        let (corrupt, corrupt_index_trees) = {
            let c = std_lock(&self.corrupt);
            (
                [
                    c.contains_key(&Tree::Rows),
                    pk_tree.is_some_and(|t| c.contains_key(&t)),
                ],
                c.keys()
                    .filter(|t| matches!(t, Tree::Index(_)) && Some(**t) != pk_tree)
                    .count(),
            )
        };
        let secondary_indexes: Vec<&Levels> = root
            .version
            .index_trees()
            .iter()
            .filter(|l| Some(l.tree()) != pk_tree)
            .collect();
        LsmStatus {
            frozen: root.frozen.len(),
            uninstalled: root.uninstalled,
            row_runs,
            key_runs,
            has_entry: std_lock(&self.durability).component.is_some(),
            active_since: root.mem.first_ts,
            flushes: self.flushes.load(Ordering::Relaxed),
            compactions: self.compactions.load(Ordering::Relaxed),
            spills_skipped: self.spills_skipped.load(Ordering::Relaxed),
            active_bytes: root.mem.bytes,
            memtable_bytes: Self::memtables_of(&root),
            corrupt,
            metadata_bytes: root.version.metadata_bytes(),
            run_bytes: root
                .version
                .trees()
                .iter()
                .flat_map(|levels| (0..LEVELS).map(|l| levels.level_bytes(l)))
                .sum(),
            row_run_bytes: (0..LEVELS)
                .map(|l| root.version.rows().level_bytes(l))
                .sum(),
            row_blocks: root
                .version
                .rows()
                .runs()
                .map(|(_, h)| h.block_count())
                .sum(),
            index_trees: secondary_indexes.len(),
            index_runs: secondary_indexes.iter().map(|l| l.run_count()).sum(),
            corrupt_index_trees,
            level0_bytes: [
                root.version.rows().level_bytes(0),
                pk_levels.map_or(0, |l| l.level_bytes(0)),
            ],
        }
    }

    pub(super) fn memtables_of(root: &LsmRoot) -> usize {
        root.mem.bytes + root.frozen.iter().map(|f| f.mem.bytes).sum::<usize>()
    }

    /// The table's id.
    pub(crate) fn table(&self) -> rizzdb_core::TableId {
        self.def.id
    }

    /// The configuration the authority was built with.
    pub(crate) fn config(&self) -> &LsmConfig {
        &self.config
    }

    /// The `FileId`s of the runs the published root names (tests).
    pub(crate) fn run_ids(&self) -> BTreeSet<FileId> {
        let root = self.load();
        root.version
            .trees()
            .iter()
            .flat_map(Levels::runs)
            .map(|(_, h)| h.id())
            .collect()
    }
}

impl TableProbe for LsmAuthority {
    fn version_count(&self) -> usize {
        let root = self.load();
        let mem: usize = std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .map(|m| m.rows.version_count())
            .sum();
        mem + usize::try_from(root.version.rows().entries()).unwrap_or(usize::MAX)
    }

    fn key_count(&self) -> usize {
        let Some(pk_id) = self.def.primary_key_index else {
            return 0;
        };
        let tree = Tree::Index(pk_id);
        let root = self.load();
        let mem: usize = std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .map(|m| m.log(tree).map_or(0, |l| l.len()))
            .sum();
        let runs = root
            .version
            .get(tree)
            .map_or(0, |l| usize::try_from(l.entries()).unwrap_or(usize::MAX));
        mem + runs
    }

    #[cfg(feature = "testing")]
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        crate::table::latest_rows(self, self.applied_through())
    }

    fn lsm(&self) -> Option<&LsmAuthority> {
        Some(self)
    }
}
