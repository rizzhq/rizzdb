//! The per-row prune's install (commit section) and its batch selection.

use std::ops::Bound;

use nexdb_core::Timestamp;

use crate::authority::RetainedValues;

use super::IndexWriter;
use crate::index::{IndexRoot, Keeps, bump, position_mut};

/// Most bitmap containers one prune install copies (about 512 KiB; Phase 11 spec, "Per-row
/// prune at `H`").
pub(crate) const PRUNE_INSTALL_CONTAINERS: u64 = 64;

/// The size trigger of the index task's prune, per position: `|D_p|` above `max(this,
/// rows / 8)`.
pub(crate) const PRUNE_TRIGGER_MIN: u64 = 4_096;

/// Where a prune pass stands: rows up to `after` (in `dirty_by_ts` order) are done; `in_row` is
/// a row whose codes were handled only in part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneCursor {
    after: Option<(Timestamp, u64)>,
    pub(in crate::index) in_row: Option<InRow>,
}

/// An in-row cursor (Phase 11 spec, step 3): the row's `dirty_by_ts` key, its `dirty_since` at
/// its first install in this pass, and the last code handled (`None`: none yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::index) struct InRow {
    key: (Timestamp, u64),
    since: Timestamp,
    last: Option<u32>,
}

/// Up to `max` rows of `root`'s D last touched at or below `horizon`, from `cursor` on (the
/// in-row cursor's row first), in `(timestamp, sequence)` order.
pub(crate) fn select_batch(
    root: &IndexRoot,
    p: usize,
    horizon: Timestamp,
    cursor: &PruneCursor,
    max: usize,
) -> Vec<(Timestamp, u64)> {
    let lower = match (cursor.in_row, cursor.after) {
        (Some(r), _) => Bound::Included(r.key),
        (None, Some(after)) => Bound::Excluded(after),
        (None, None) => Bound::Unbounded,
    };
    root.position(p)
        .dirty_by_ts
        .range((lower, Bound::Unbounded))
        .map(|(k, ())| *k)
        .take_while(|(ts, _)| *ts <= horizon)
        .take(max)
        .collect()
}

/// What one prune install did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Installed {
    /// Codes handled (≤ the code bound).
    pub codes: usize,
    /// Bitmap containers copied (≤ the container bound, after the first item).
    pub containers: u64,
    /// `PMap` nodes copied.
    pub nodes: u64,
    /// Whether anything changed (a new root must be published).
    pub changed: bool,
    /// Whether a bit was removed or a row left D (the index task's progress).
    pub pruned: bool,
    /// Rows that left D.
    pub rows_cleaned: u64,
}

impl IndexWriter {
    /// Step 3 of the per-row prune (commit section): handles the codes of the examined batch
    /// rows (`rows`, from `cursor`) against their keep-sets, at most `max_codes` codes and
    /// `max_containers` containers copied (at least one item), and returns the cursor after
    /// it. `horizon` is the pass's `H`, `keeps` the keep-sets at `H` captured at `C`; rows are
    /// interpreted at `H' = max(H, pruned_at)`. Only codes whose bits were removed leave
    /// `dirty_values`; a row leaves D only when all its codes were handled in this pass with
    /// `dirty_since` unchanged, it is settled or reclaimed, and `dirty_since ≤ H'`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_prune(
        &mut self,
        p: usize,
        horizon: Timestamp,
        rows: &[(Timestamp, u64)],
        keeps: &Keeps,
        cursor: PruneCursor,
        max_codes: usize,
        max_containers: u64,
    ) -> (PruneCursor, Installed) {
        let interpret_at = horizon.max(keeps.pruned_at);
        let stats = std::sync::Arc::clone(&self.stats);
        let mut done = Installed::default();
        let nodes_before = self.node_copies();
        if self.root.lower < interpret_at {
            self.root.lower = interpret_at;
            done.changed = true;
        }
        let mut after = cursor.after;
        let mut resume = cursor
            .in_row
            .filter(|r| rows.first().is_some_and(|k| *k == r.key));
        let (mut kept_for_older, mut items) = (0, 0usize);
        let empty = RetainedValues::default();
        for &key in rows {
            let (_, seq) = key;
            let in_row = resume.take();
            let Some(&since) = self.positions[p].dirty_since.get(&seq) else {
                after = Some(key); // already clean
                continue;
            };
            if since > keeps.captured {
                bump(&stats.prune_rows_skipped, 1); // changed after its keep-set
                after = Some(key);
                continue;
            }
            let keep = match keeps.rows.get(&seq) {
                Some(None) => {
                    after = Some(key); // chain not walked: left as it is
                    continue;
                }
                Some(Some(k)) => k,
                None => &empty, // reclaimed: no value is retained
            };
            let reclaimed = !keeps.rows.contains_key(&seq);
            // The in-row cursor resumes only while the row is unchanged since its first install
            // in this pass ("all codes handled").
            let mut last = match in_row {
                Some(r) if r.since == since => r.last,
                Some(_) => {
                    after = Some(key); // changed since its first install: the next pass
                    continue;
                }
                None => None,
            };
            let before = self.row_expected(p, seq);
            let mut stopped = false;
            loop {
                let next = self.positions[p].dirty_values.get(&seq).and_then(|codes| {
                    let lower = last.map_or(Bound::Unbounded, Bound::Excluded);
                    codes.range((lower, Bound::Unbounded)).next().copied()
                });
                let Some(code) = next else { break };
                if items > 0 && (done.codes >= max_codes || done.containers >= max_containers) {
                    stopped = true;
                    break;
                }
                items += 1;
                done.codes += 1;
                last = Some(code);
                let value = self.positions[p].codes.value(code).clone();
                if keep.values.contains(&value) {
                    if keep.latest.as_ref() != Some(&value) {
                        kept_for_older += 1;
                    }
                    continue;
                }
                done.containers += self.clear_bit(p, &value, seq);
                if let Some(codes) = self.positions[p].dirty_values.get_mut(&seq) {
                    codes.remove(&code);
                }
                bump(&stats.bits_pruned, 1);
                done.changed = true;
                done.pruned = true;
                #[cfg(test)]
                assert!(
                    !self.install_panic,
                    "{}",
                    crate::synchronous::INJECTED_PANIC
                );
            }
            // Codes kept by an earlier install of this pass (the in-row cursor split the row)
            // were judged against an older keep-set: the row is clean only if this keep-set
            // keeps every code still listed (code review of items 6 and 7, finding 1).
            let codes = &self.positions[p].codes;
            let all_kept = self.positions[p]
                .dirty_values
                .get(&seq)
                .is_none_or(|left| left.iter().all(|c| keep.values.contains(codes.value(*c))));
            let clean =
                since <= interpret_at && (reclaimed || keep.settled) && all_kept && !stopped;
            if clean && items > 0 && done.containers >= max_containers {
                stopped = true; // the D removal goes to the next install
            }
            if stopped {
                self.touched(p, seq, before);
                let in_row = InRow { key, since, last };
                return (
                    PruneCursor {
                        after,
                        in_row: Some(in_row),
                    },
                    self.finish(done, nodes_before, kept_for_older),
                );
            }
            if clean {
                items += 1;
                let before = self.root.positions[p].dirty.copies().containers;
                position_mut(&mut self.root.positions, p).dirty.remove(seq);
                done.containers += self.root.positions[p].dirty.copies().containers - before;
                position_mut(&mut self.root.positions, p)
                    .dirty_by_ts
                    .remove(&(since, seq));
                self.positions[p].dirty_since.remove(&seq);
                self.positions[p].dirty_values.remove(&seq);
                bump(&stats.rows_cleaned, 1);
                done.rows_cleaned += 1;
                done.changed = true;
                done.pruned = true;
            }
            self.touched(p, seq, before);
            after = Some(key);
        }
        (
            PruneCursor {
                after,
                in_row: None,
            },
            self.finish(done, nodes_before, kept_for_older),
        )
    }

    fn finish(&self, mut done: Installed, nodes_before: u64, kept_for_older: usize) -> Installed {
        done.nodes = self.node_copies() - nodes_before;
        bump(&self.stats.bits_kept_for_older, kept_for_older);
        if kept_for_older > 0 {
            bump(&self.stats.prune_rounds_kept_for_older, 1);
        }
        done
    }
}
