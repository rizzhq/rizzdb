//! The per-row prune's install (commit section), its install step and its batch selection.

use std::ops::Bound;

use rizzdb_core::Timestamp;

use crate::keep::{Keeps, RetainedValues};
use crate::rep::RepId;
use crate::root::{IndexRoot, position_mut};
use crate::shared::IndexShared;
#[cfg(feature = "testing")]
use crate::sync_rep::INJECTED_PANIC;
use crate::sync_rep::{SyncReps, SyncStats, SyncWriter};
use rizzdb_base::locks::LockStats;

use super::{IndexWriter, bump};

/// Most bitmap containers one prune install copies (about 512 KiB).
pub const PRUNE_INSTALL_CONTAINERS: u64 = 64;

/// The size trigger of the index task's prune, per position: `|D_p|` above `max(this,
/// rows / 8)`.
pub const PRUNE_TRIGGER_MIN: u64 = 4_096;

/// Where a prune pass stands: rows up to `after` (in `dirty_by_ts` order) are done; `in_row` is
/// a row whose codes were handled only in part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneCursor {
    after: Option<(Timestamp, u64)>,
    in_row: Option<InRow>,
}

impl PruneCursor {
    /// **Test support**: whether the cursor stops inside a row (an install handled only some
    /// of its codes).
    #[cfg(all(feature = "testing", not(loom)))]
    pub fn in_row(&self) -> bool {
        self.in_row.is_some()
    }
}

/// An in-row cursor: the row's `dirty_by_ts` key, its `dirty_since` at its first install in
/// this pass, and the last code handled (`None`: none yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InRow {
    key: (Timestamp, u64),
    since: Timestamp,
    last: Option<u32>,
}

/// Up to `max` rows of `root`'s D last touched at or below `horizon`, from `cursor` on (the
/// in-row cursor's row first), in `(timestamp, sequence)` order.
pub fn select_batch(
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
pub struct Installed {
    /// Codes handled (≤ the code bound).
    pub codes: usize,
    /// Bitmap containers copied (≤ the container bound, after the first item).
    pub(crate) containers: u64,
    /// `PMap` nodes copied.
    pub(crate) nodes: u64,
    /// Whether anything changed (a new root must be published).
    pub changed: bool,
    /// Whether a bit was removed or a row left D (the index task's progress).
    pub pruned: bool,
    /// Rows that left D.
    pub rows_cleaned: u64,
    /// Rows skipped in this install because a concurrent commit touched them or their version
    /// chain exceeded `WORK_BOUND` (prevents marking the pass complete for `pruned_through`).
    pub skipped: usize,
}

/// What one [`install_step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The install ran (and published if it changed the root): the cursor after it and its
    /// figures.
    Installed {
        /// The pass's cursor after the install.
        next: PruneCursor,
        /// What the install did.
        done: Installed,
    },
    /// No writer of the index, or another epoch (rebuilt or disconnected since the pass
    /// started): nothing was installed; the rebuild starts clean.
    Skipped,
    /// The install panicked (an engine bug): the index was disconnected and its writer retired.
    Disconnected,
}

/// Step 3 of the per-row prune of position `position` (ADR-0041 decision 4):
/// everything a prune pass does between taking the maintenance section and leaving it, on the
/// section's synchronous set `sync`. Takes the retired list out of the set; under
/// `catch_unwind`, the writer of `rep` if the index's epoch is still `epoch`
/// ([`SyncWriter::index_writer`]), its install (`install_prune`) of the examined `rows`
/// against `keeps` from `cursor` (at most `max` codes and [`PRUNE_INSTALL_CONTAINERS`]
/// containers), and a publication if the install changed the root; then puts the retired list
/// back. On success it records the install in `sync_stats`. A panic disconnects the writer,
/// retires it and counts the disconnect, as a failed apply does, instead of unwinding into the
/// commit section (ADR-0016: only an authority failure poisons).
///
/// It never drops a retired root, the keep-sets or the section guard: `keeps` and `rows` are
/// borrowed, and old roots go back into `sync.retired`, which the commit guard frees after the
/// mutex (ADR-0016, amendment 6). The caller keeps its own counters.
#[allow(clippy::too_many_arguments)]
pub fn install_step(
    sync: &mut SyncReps,
    rep: RepId,
    epoch: u64,
    shared: &IndexShared,
    position: usize,
    horizon: Timestamp,
    rows: &[(Timestamp, u64)],
    keeps: &Keeps,
    cursor: PruneCursor,
    max: usize,
    locks: &LockStats,
    sync_stats: &SyncStats,
) -> InstallOutcome {
    let mut retired = sync.take_retired();
    let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let writer = (shared.rep.epoch() == epoch)
            .then(|| sync.get_mut_inner(rep))
            .flatten()
            .and_then(|w| w.index_writer())?;
        let (next, done) = writer.install_prune_inner(
            position,
            horizon,
            rows,
            keeps,
            cursor,
            max,
            PRUNE_INSTALL_CONTAINERS,
        );
        if done.changed {
            writer.publish(locks, &mut retired);
        }
        Some((next, done))
    }));
    match installed {
        Ok(Some((next, done))) => {
            sync.retired = retired;
            sync_stats.record_prune_install(done.codes, done.containers, done.nodes);
            InstallOutcome::Installed { next, done }
        }
        Ok(None) => {
            sync.retired = retired;
            InstallOutcome::Skipped
        }
        Err(_) => {
            if let Some(writer) = sync.get_mut_inner(rep) {
                writer.disconnect(locks, &mut retired);
            }
            sync.retired = retired;
            sync.retire(rep);
            sync_stats
                .disconnects
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            InstallOutcome::Disconnected
        }
    }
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
    fn install_prune_inner(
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
                done.skipped += 1;
                after = Some(key);
                continue;
            }
            let keep = match keeps.rows.get(&seq) {
                Some(None) => {
                    done.skipped += 1;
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
                    done.skipped += 1;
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
                let removed = self.positions[p]
                    .dirty_values
                    .get_mut(&seq)
                    .is_some_and(|codes| codes.remove(&code));
                if removed {
                    self.release_code(p, code);
                }
                bump(&stats.bits_pruned, 1);
                done.changed = true;
                done.pruned = true;
                #[cfg(feature = "testing")]
                assert!(!self.install_panic, "{INJECTED_PANIC}");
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
                if let Some(removed_codes) = self.positions[p].dirty_values.remove(&seq) {
                    for code in removed_codes {
                        self.release_code(p, code);
                    }
                }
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

/// **Test support**: helpers for tests that drive the prune install directly, without the
/// install step.
#[cfg(feature = "testing")]
impl IndexWriter {
    /// [`install_step`]'s install of the examined `rows` against `keeps` from `cursor` (at most
    /// `max_codes` codes and `max_containers` containers), without the step's epoch check,
    /// publication and `catch_unwind`.
    #[allow(clippy::too_many_arguments)]
    pub fn install_prune(
        &mut self,
        p: usize,
        horizon: Timestamp,
        rows: &[(Timestamp, u64)],
        keeps: &Keeps,
        cursor: PruneCursor,
        max_codes: usize,
        max_containers: u64,
    ) -> (PruneCursor, Installed) {
        self.install_prune_inner(p, horizon, rows, keeps, cursor, max_codes, max_containers)
    }
}
