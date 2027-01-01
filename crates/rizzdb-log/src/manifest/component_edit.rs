//! What a checkpoint install changes: [`ComponentEdit`], [`LsmTreeKind`] and level edits.

use rizzdb_core::{IndexId, TableId, Timestamp};

#[cfg(doc)]
use super::LsmEntry;
use super::{
    IndexTreeState, LsmTree, MAX_LSM_LEVELS, RunRef, TableComponent, check_component,
    check_lsm_shape,
};
use crate::files::FileId;

/// How a checkpoint (or an LSM flush or compaction) changes one table's entry. Edits, not whole
/// entries: LSM flushes and compactions install the same table's entry while a checkpoint
/// writes files, and applying an edit to the entry current at install time never undoes their
/// installs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentEdit {
    /// Full-state: the new entry (only checkpoints write full-state files).
    Replace(TableComponent),
    /// `replay_from = max(replay_from, ts)` and `next_sequence = max(next_sequence, n)`; files
    /// kept. Clean tables (carried forward) and 13b's LSM tables after their memtables up to
    /// `ts` were flushed.
    RaiseReplayFrom {
        /// The checkpoint timestamp.
        ts: Timestamp,
        /// The table's next row sequence at `ts`.
        next_sequence: u64,
    },
    /// An existing LSM entry only (13b; review 13a-2.5; 13b's resolution of the 13a open
    /// item: a table without an entry gets its first entry only from a checkpoint's
    /// `Replace(TableComponent::Lsm)`). Runs the entry already names (by `FileId`) are skipped
    /// (a flush install may have named them between the checkpoint's write and its install);
    /// the others are put at the **front** of their trees' level 0, and must lie in
    /// `(replay_from, ts]` (`min_ts > replay_from`, `max_ts ≤ ts`). Within one edit, each tree's
    /// runs are listed **oldest first** (freeze order), so the newest ends up first in level
    /// 0. If `ts ≥ replay_from`: `replay_from = ts`, `next_sequence = max(.., next_sequence)`,
    /// `live_bytes` = the given value; below it (a newer flush install already moved them)
    /// the three are kept, which requires every run to be skipped.
    AddL0Runs {
        /// New runs with their trees, oldest first per tree (one list over the table's trees).
        runs: Vec<(LsmTreeKind, RunRef)>,
        /// The table's index trees and their states when the edit was made. If `ts`
        /// is at or above the entry's `replay_from` they become the entry's
        /// ([`LsmEntry::merge_indexes`]) before the runs are added; an older edit (a newer
        /// install already raised `replay_from`) leaves them.
        indexes: Vec<(IndexId, IndexTreeState)>,
        /// The freeze point the runs cover.
        ts: Timestamp,
        /// The table's next row sequence at `ts`.
        next_sequence: u64,
        /// The authority's live bytes at `ts`.
        live_bytes: u64,
    },
    /// An existing LSM entry only (docs/internals/indexes-and-segments.md): index `index`'s backfill
    /// runs become its tree's last level, and its state `Backfilled`. The tree must exist in
    /// the entry with an empty last level, the runs must be sorted and disjoint, and their
    /// timestamps at or below `replay_from` (the component rules).
    InstallBackfill {
        /// The index.
        index: IndexId,
        /// The runs, sorted by key.
        runs: Vec<RunRef>,
    },
    /// An existing LSM entry only (13b compactions and trivial moves, item 5): in tree `tree`,
    /// the `removed` runs (with their levels) are taken out and `added` is put into `level` (by
    /// key for levels ≥ 1; for level 0 at the place of the first removed level-0 run, the front
    /// if none). `replay_from`, `next_sequence` and `live_bytes` are kept. Stale (a removed run
    /// is not at its level) is an error; the caller also checks `rizzdb_lsm`'s deeper staleness
    /// rule (`LevelEdit::is_current`) under the same manifest mutex.
    ApplyLevelEdit {
        /// The tree.
        tree: LsmTreeKind,
        /// Runs removed, with their levels.
        removed: Vec<(usize, FileId)>,
        /// The level the runs are added to.
        level: usize,
        /// Runs added.
        added: Vec<RunRef>,
    },
}

/// One of an LSM entry's trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LsmTreeKind {
    /// The row tree (`RowId → row`).
    Rows,
    /// An ordered index's tree (`tuple ‖ RowId → RowId`, including the primary-key index;
    /// `ADR-0090`).
    Index(IndexId),
}

impl std::fmt::Display for LsmTreeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LsmTreeKind::Rows => f.write_str("rows"),
            LsmTreeKind::Index(i) => write!(f, "index {i}"),
        }
    }
}

/// `tree` with a level edit applied (see [`ComponentEdit::ApplyLevelEdit`]).
fn apply_level_edit(
    table: TableId,
    kind: LsmTreeKind,
    tree: &LsmTree,
    removed: &[(usize, FileId)],
    level: usize,
    added: &[RunRef],
) -> std::result::Result<LsmTree, super::ManifestError> {
    use super::ManifestError as E;
    if level >= MAX_LSM_LEVELS {
        return Err(E::LevelEditRule {
            table,
            tree: kind,
            level: u16::try_from(level).unwrap_or(u16::MAX),
            run_id: None,
            reason: "output level beyond max",
        });
    }
    let mut levels = tree.levels.clone();
    levels.resize_with(MAX_LSM_LEVELS, Vec::new);
    let mut l0_at: Option<usize> = None;
    for (l, id) in removed {
        let level_u16 = u16::try_from(*l).unwrap_or(u16::MAX);
        let runs = levels.get_mut(*l).ok_or(E::LevelEditRule {
            table,
            tree: kind,
            level: level_u16,
            run_id: Some(*id),
            reason: "stale edit: removed level beyond the tree",
        })?;
        let i = runs
            .iter()
            .position(|r| r.file.id == *id)
            .ok_or(E::LevelEditRule {
                table,
                tree: kind,
                level: level_u16,
                run_id: Some(*id),
                reason: "stale edit: run is not in level",
            })?;
        runs.remove(i);
        if *l == 0 {
            l0_at = Some(l0_at.map_or(i, |a| a.min(i)));
        }
    }
    let target = &mut levels[level];
    if level == 0 {
        let at = l0_at.unwrap_or(0);
        target.splice(at..at, added.iter().cloned());
    } else {
        target.extend(added.iter().cloned());
        target.sort_by(|a, b| a.min_key.cmp(&b.min_key));
    }
    let depth = levels
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(1, |d| d + 1);
    levels.truncate(depth);
    Ok(LsmTree { levels })
}

/// Pure component-kind transition rule for `ComponentEdit::Replace`: returns `true` iff
/// replacing `current_is_lsm` (`None` = no existing entry) with `new_is_lsm` for `(table,
/// entry_table)` is allowed (`ADR-0036`: an existing LSM entry is never replaced, and an LSM
/// entry can only be created when no entry exists yet).
#[inline]
pub(crate) fn is_valid_replace_transition(
    table: TableId,
    entry_table: TableId,
    current_is_lsm: Option<bool>,
    new_is_lsm: bool,
) -> bool {
    if entry_table != table {
        return false;
    }
    match current_is_lsm {
        Some(true) => false,
        Some(false) => !new_is_lsm,
        None => true,
    }
}

/// Pure monotonic high-water update for `ComponentEdit::RaiseReplayFrom`.
#[inline]
pub(crate) fn raise_replay_from_monotone(
    cur_ts: Timestamp,
    cur_seq: u64,
    edit_ts: Timestamp,
    edit_seq: u64,
) -> (Timestamp, u64) {
    (cur_ts.max(edit_ts), cur_seq.max(edit_seq))
}

impl ComponentEdit {
    /// The entry of `table` after applying the edit to `current` (the entry in the manifest
    /// current at install time; `None` for a table without one).
    ///
    /// # Errors
    ///
    /// The reason, if the edit does not fit `current` (a `Replace` with another table or a
    /// non-full-state entry, or over an LSM entry; a raise of a missing entry; L0 runs for a
    /// full-state entry) or the result breaks a component rule (for example a run's `max_ts`
    /// above the new `replay_from`).
    pub fn apply(
        &self,
        table: TableId,
        current: Option<&TableComponent>,
    ) -> std::result::Result<TableComponent, super::ManifestError> {
        use super::ManifestError as E;
        let next = match self {
            ComponentEdit::Replace(c) => {
                let current_is_lsm = current.map(|cur| matches!(cur, TableComponent::Lsm(_)));
                let new_is_lsm = matches!(c, TableComponent::Lsm(_));
                if !is_valid_replace_transition(table, c.table(), current_is_lsm, new_is_lsm) {
                    if c.table() != table {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: Some(u64::from(c.table().get())),
                            reason: "Replace names another table",
                        });
                    }
                    if current_is_lsm == Some(true) {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: None,
                            reason: "Replace of LSM table",
                        });
                    }
                    return Err(E::ComponentEditRule {
                        table,
                        subject: None,
                        reason: "Replace with an LSM entry over an existing entry",
                    });
                }
                c.clone()
            }
            ComponentEdit::RaiseReplayFrom { ts, next_sequence } => {
                let mut c = current
                    .ok_or(E::ComponentEditRule {
                        table,
                        subject: None,
                        reason: "RaiseReplayFrom without an entry",
                    })?
                    .clone();
                let (replay_from, seq) = match &mut c {
                    TableComponent::FullState(e) => (&mut e.replay_from, &mut e.next_sequence),
                    TableComponent::Lsm(e) => (&mut e.replay_from, &mut e.next_sequence),
                };
                (*replay_from, *seq) =
                    raise_replay_from_monotone(*replay_from, *seq, *ts, *next_sequence);
                c
            }
            ComponentEdit::AddL0Runs {
                runs,
                indexes,
                ts,
                next_sequence,
                live_bytes,
            } => {
                let mut e = match current {
                    None => {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: None,
                            reason: "AddL0Runs without an entry",
                        });
                    }
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    Some(TableComponent::FullState(_)) => {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: None,
                            reason: "AddL0Runs to full-state table",
                        });
                    }
                };
                let named: rizzdb_core::FxSet<FileId> = e.runs().map(|r| r.file.id).collect();
                let old = e.replay_from;
                // Below `replay_from` (a flush install moved the entry past `ts` between the
                // checkpoint's write and its install), every run of the edit is already
                // covered by the entry: named there, or compacted into other runs since
                // (review of 13b item 5: a compaction after that flush removed it).
                let covered =
                    |r: &&RunRef| named.contains(&r.file.id) || (*ts < old && r.max_ts <= old);
                let runs: Vec<&(LsmTreeKind, RunRef)> =
                    runs.iter().filter(|(_, r)| !covered(&r)).collect();
                // The runs hold exactly the records in `(old replay_from, ts]` (review of item
                // 1): anything else would be replayed twice or lost.
                if *ts < old && !runs.is_empty() {
                    return Err(E::AddL0RunsTsRule {
                        table,
                        run_id: None,
                        found: *ts,
                        bound: old,
                        kind: 0,
                    });
                }
                for (_, run) in &runs {
                    if run.max_ts > *ts {
                        return Err(E::AddL0RunsTsRule {
                            table,
                            run_id: Some(run.file.id),
                            found: run.max_ts,
                            bound: *ts,
                            kind: 1,
                        });
                    }
                    if run.min_ts <= old {
                        return Err(E::AddL0RunsTsRule {
                            table,
                            run_id: Some(run.file.id),
                            found: run.min_ts,
                            bound: old,
                            kind: 2,
                        });
                    }
                }
                if *ts >= old {
                    e.merge_indexes(indexes);
                }
                // Oldest first: each run goes in front of the newer ones before it.
                for (kind, run) in &runs {
                    let tree = e.tree_mut(*kind).ok_or(E::ComponentEditRule {
                        table,
                        subject: match *kind {
                            LsmTreeKind::Rows => None,
                            LsmTreeKind::Index(id) => Some(u64::from(id.get())),
                        },
                        reason: "AddL0Runs missing target tree",
                    })?;
                    if tree.levels.is_empty() {
                        tree.levels.push(Vec::new());
                    }
                    tree.levels[0].insert(0, run.clone());
                }
                if *ts >= old {
                    e.replay_from = *ts;
                    e.next_sequence = e.next_sequence.max(*next_sequence);
                    e.live_bytes = *live_bytes;
                }
                TableComponent::Lsm(e)
            }
            ComponentEdit::InstallBackfill { index, runs } => {
                let mut e = match current {
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    _ => {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: Some(u64::from(index.get())),
                            reason: "backfill install without an LSM entry",
                        });
                    }
                };
                let entry = e.indexes.iter_mut().find(|i| i.index == *index).ok_or(
                    E::ComponentEditRule {
                        table,
                        subject: Some(u64::from(index.get())),
                        reason: "backfill install missing index tree",
                    },
                )?;
                entry.tree.levels.resize_with(MAX_LSM_LEVELS, Vec::new);
                if !entry.tree.levels[MAX_LSM_LEVELS - 1].is_empty() {
                    return Err(E::ComponentEditRule {
                        table,
                        subject: Some(u64::from(index.get())),
                        reason: "backfill install: the last level is not empty",
                    });
                }
                entry.tree.levels[MAX_LSM_LEVELS - 1] = runs.clone();
                let depth = entry
                    .tree
                    .levels
                    .iter()
                    .rposition(|l| !l.is_empty())
                    .map_or(1, |d| d + 1);
                entry.tree.levels.truncate(depth);
                entry.state = IndexTreeState::Backfilled;
                TableComponent::Lsm(e)
            }
            ComponentEdit::ApplyLevelEdit {
                tree,
                removed,
                level,
                added,
            } => {
                let mut e = match current {
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    Some(TableComponent::FullState(_)) => {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: None,
                            reason: "level edit of full-state table",
                        });
                    }
                    None => {
                        return Err(E::ComponentEditRule {
                            table,
                            subject: None,
                            reason: "level edit without an entry",
                        });
                    }
                };
                let t = e
                    .tree_mut(*tree)
                    .ok_or(E::LevelEditMissingTree { table, tree: *tree })?;
                *t = apply_level_edit(table, *tree, t, removed, *level, added)?;
                TableComponent::Lsm(e)
            }
        };
        check_component(&next)?;
        if let TableComponent::Lsm(e) = &next {
            check_lsm_shape(e)?;
        }
        Ok(next)
    }
}
