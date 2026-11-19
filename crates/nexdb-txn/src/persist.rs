//! Checkpoint decisions for persisted representations (Phase 14 spec, "Checkpoint decisions",
//! work item 5a; ADR 0022 amendments 1, 3 and 4).
//!
//! The checkpoint capture (commit section) decides, per projection and index of the catalog at
//! `C`, in O(1) and without I/O: write a file at `C` from the attached writer's root, raise the
//! entry's `replay_from` to `C` (table unchanged since the entry), keep the entry (changed, but
//! holding less WAL than the rewrite threshold), or `rebuild-required` (not attached). The
//! install turns the decisions into the manifest's derived entries and then updates each
//! representation's [`RepPersist`] under the manifest mutex.

use std::sync::atomic::{AtomicU64, Ordering};

use nexdb_column::file::{SegmentFileExpect, write_segment_file};
use nexdb_core::Timestamp;
use nexdb_log::files::{FileId, FileRef};
use nexdb_log::manifest::RepKey;
use nexdb_log::{DurableMeta, Vfs};

use crate::index::IndexRoot;
use crate::projection::ProjectionRoot;
use crate::repr::RepId;

/// Describes a representation's entry in the **current manifest** (Phase 14 spec, "Types and
/// interfaces"); written only under the manifest mutex (installs, and the engine start after
/// recovery), read by the checkpoint capture. Shared per representation beside its root
/// ([`crate::root::RepControl::persist`]), all atomics, no lock.
#[derive(Debug, Default)]
pub(crate) struct RepPersist {
    /// The persisted entry's `replay_from` (0: none, i.e. kind 4 or never written).
    replay_from: AtomicU64,
    /// Its file's length (`F` of decision 4).
    file_bytes: AtomicU64,
    /// The WAL appended-bytes position at which `replay_from` was set (this open's counter, as
    /// 13b's `replay_wal`; 0 after recovery).
    replay_wal: AtomicU64,
    /// The representation's `epoch` **at the capture** whose install wrote or raised the
    /// entry: the incarnation the entry vouches for (review finding 14-1).
    epoch: AtomicU64,
}

/// A read of [`RepPersist`]. Its writers (installs, under the manifest mutex) and its reader
/// (the capture) are serialized by the checkpoint-run mutex, so a read is never torn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PersistState {
    pub replay_from: Timestamp,
    pub file_bytes: u64,
    pub replay_wal: u64,
    pub epoch: u64,
}

impl RepPersist {
    /// The current values (Relaxed: writer and reader are ordered by the checkpoint-run
    /// mutex).
    pub fn load(&self) -> PersistState {
        PersistState {
            replay_from: Timestamp::new(self.replay_from.load(Ordering::Relaxed)),
            file_bytes: self.file_bytes.load(Ordering::Relaxed),
            replay_wal: self.replay_wal.load(Ordering::Relaxed),
            epoch: self.epoch.load(Ordering::Relaxed),
        }
    }

    /// Describes the kind 5 entry just installed.
    pub fn set(&self, s: PersistState) {
        self.replay_from
            .store(s.replay_from.get(), Ordering::Relaxed);
        self.file_bytes.store(s.file_bytes, Ordering::Relaxed);
        self.replay_wal.store(s.replay_wal, Ordering::Relaxed);
        self.epoch.store(s.epoch, Ordering::Relaxed);
    }

    /// Describes a kind 4 entry (or none): the next attached capture writes.
    pub fn clear(&self) {
        self.set(PersistState::default());
    }
}

/// An attached representation's root at the capture (the writer's state as it last
/// published it, at `applied = visible_ts = C`); keeps that generation alive until the
/// checkpoint's write ends.
pub(crate) enum RepRoot {
    /// A projection's root (segment ⊕ delta).
    Projection(std::sync::Arc<ProjectionRoot>),
    /// An index's root.
    Index(std::sync::Arc<IndexRoot>),
}

/// What the checkpoint capture decided for one representation (Phase 14 spec, decision table).
pub(crate) enum RepCapture {
    /// Write a file at `C` from this root.
    Write(RepRoot),
    /// Unchanged since the entry's `replay_from`: raise it to `C`, keep the file.
    Raise,
    /// Changed but holding less than the rewrite threshold: entry unchanged.
    Keep,
    /// Not attached: `rebuild-required`.
    RebuildRequired,
}

impl std::fmt::Debug for RepCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RepCapture::Write(_) => "Write",
            RepCapture::Raise => "Raise",
            RepCapture::Keep => "Keep",
            RepCapture::RebuildRequired => "RebuildRequired",
        })
    }
}

/// One representation of the capture: its decision with what the capture read.
pub(crate) struct CapturedRep {
    pub key: RepKey,
    pub decision: RepCapture,
    /// `RepControl::epoch` at the capture (stored by the install for `Write` and `Raise`).
    pub epoch: u64,
    /// [`RepPersist`] at the capture: the entry the decision is relative to.
    pub persisted: PersistState,
    /// The representation's [`RepPersist`], updated after the install; `None` in recovery's
    /// re-persist (the engine that owns it does not exist yet; its start initializes it).
    pub persist: Option<std::sync::Arc<RepPersist>>,
}

/// The manifest key of a representation.
pub(crate) fn rep_key(rep: RepId) -> RepKey {
    match rep {
        RepId::Projection(p) => RepKey::Projection(p),
        RepId::Index(i) => RepKey::Index(i),
    }
}

/// What the capture read for one attached representation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Inputs {
    /// `RepControl::epoch` now.
    pub epoch: u64,
    /// Its [`RepPersist`].
    pub persisted: PersistState,
    /// Its table's last-mutation timestamp (exact in the commit section).
    pub last_mut: Timestamp,
    /// `Engine::checkpoint_flushing()`.
    pub flushing: bool,
    /// The WAL appended-bytes counter, read once per capture.
    pub wal_now: u64,
    /// `LsmConfig::checkpoint_wal_bytes`.
    pub checkpoint_wal_bytes: u64,
    /// A stalled committer's help checkpoint (ADR 0014 amendment 12): it never writes a
    /// representation file (code review of item 5b, M1).
    pub help: bool,
    /// Phase 24b (carried rule M3, review round 2 M2): whether the representation has a
    /// persisted form; false for a bitmap index of several positions or with a banded position
    /// until item 6. While false, every checkpoint records it `RebuildRequired`.
    pub persistable: bool,
}

/// The decision for an attached representation (the rows of the decision table after "not
/// attached").
pub(crate) enum Decided {
    Write,
    Raise,
    Keep,
    /// A help checkpoint's `Write` without a persisted entry of this incarnation.
    RebuildRequired,
}

/// The decision for an attached representation (Phase 14 decision 4; review finding 14-1: the
/// raise reads the **table's** last mutation and the epoch, never a writer-side mark).
pub(crate) fn decide(i: &Inputs) -> Decided {
    let p = &i.persisted;
    // In the table's order: no persisted entry; rebuilt since the entry (its file is not this
    // incarnation's).
    if p.replay_from == Timestamp::ZERO || i.epoch != p.epoch {
        return Decided::Write;
    }
    if i.last_mut <= p.replay_from {
        return Decided::Raise; // table unchanged since the entry
    }
    // `checkpoint_flushing()`; holding back at least `max(cwb / 2, F)` of WAL.
    let threshold = (i.checkpoint_wal_bytes / 2).max(p.file_bytes);
    if i.flushing || i.wal_now.saturating_sub(p.replay_wal) >= threshold {
        Decided::Write
    } else {
        Decided::Keep
    }
}

/// [`decide`] for a capture: a help checkpoint (a stalled committer's, inside `commit()`;
/// ADR 0014 amendment 12) never writes a representation file, whose write takes hundreds of
/// milliseconds per million rows (code review of item 5b, M1; decided by agent judgment,
/// delegated 2026-11-02): its `Write` becomes `Keep` when the entry is a persisted one (it
/// still holds the WAL after it), else `RebuildRequired`; the next regular checkpoint writes.
///
/// - **Any incarnation's entry is kept** (code review of item 6, L5): a kept entry names a
///   file valid at its own `replay_from` whose WAL is retained ("Why `Keep` is sound across
///   incarnations"), and a non-zero `RepPersist::replay_from` always describes a file this
///   engine wrote or loaded (representations not loaded at open start at 0). The stored epoch
///   stays the old one, so the next regular capture writes.
/// - **The keep is capped** (code review of item 6, M1): help checkpoints are triggered by
///   uninstalled runs, not WAL volume, so in an LSM database without an executor whose user
///   never checkpoints every checkpoint may be a help one; an uncapped `Keep` would hold the
///   WAL without limit and the reopen would replay all of it into the loaded projection's
///   delta. Once the entry holds back at least `2 × max(cwb / 2, F)` of WAL since its
///   `replay_wal`, the help checkpoint installs `RebuildRequired` instead: the writer stays
///   attached, the install releases the WAL, and the next regular checkpoint writes a file.
pub(crate) fn decide_capture(i: &Inputs) -> Decided {
    // Phase 24b (M3): no persisted form before its recovery rule, regular and help alike.
    if !i.persistable {
        return Decided::RebuildRequired;
    }
    match decide(i) {
        Decided::Write if i.help => {
            let p = &i.persisted;
            let cap = help_keep_cap(i.checkpoint_wal_bytes, p.file_bytes);
            if p.replay_from != Timestamp::ZERO && i.wal_now.saturating_sub(p.replay_wal) < cap {
                Decided::Keep
            } else {
                Decided::RebuildRequired
            }
        }
        d => d,
    }
}

/// The WAL a help checkpoint's `Keep` may hold back since the entry's `replay_wal`: twice the
/// rewrite threshold, `2 × max(cwb / 2, F)` (code review of item 6, M1).
fn help_keep_cap(checkpoint_wal_bytes: u64, file_bytes: u64) -> u64 {
    (checkpoint_wal_bytes / 2).max(file_bytes).saturating_mul(2)
}

/// Writes the representation's file at the capture's `C` (Phase 14 spec, "Checkpoint
/// decisions", Write: checkpoint step 4, outside every engine lock; ADR 0022 amendment 1) and
/// syncs it; returns it with the writer's largest buffer (code review of item 5b, L6); the checkpoint's one `sync_dir` covers it before the manifest names it. `header`
/// is the capture's (catalog and counters at `C`), `block_rows` the engine's.
///
/// - Projection: the segment file of `root.delta.merge_cursor(C)` (`write_segment_file`, its
///   header from [`SegmentFileExpect::for_projection`] at `C` with the table's
///   `next_sequence` there; review of item 2, M2).
/// - Index: the index file of the `IndexRoot` (`write_index_file`: values in `PMap` order, each
///   bitmap's chunks and D serialized; no authority read, no root cell or writer access).
///
/// Phase 14 invariant P1: the root holds exactly the commits `≤ C` (taken in the commit
/// section), so the file is the representation's state at `C`.
///
/// # Errors
///
/// I/O errors and the writers' `CheckpointCorrupted`/`Unsupported` (the caller retires the
/// file on every error, 13a).
///
/// # Panics
///
/// If `header` lacks the representation or its table, or the root is of the other kind
/// (capture bugs).
pub(crate) fn write_rep_file(
    vfs: &dyn Vfs,
    id: FileId,
    key: RepKey,
    header: &DurableMeta,
    block_rows: usize,
    root: &RepRoot,
) -> nexdb_core::Result<(FileRef, usize)> {
    let c = header.visible_ts;
    match (key, root) {
        (RepKey::Projection(p), RepRoot::Projection(root)) => {
            let (def, _) = &header.projections[&p];
            let table = &header.tables[&def.table];
            let file_header = SegmentFileExpect::for_projection(def, &table.def, block_rows)
                .header(c, table.next_sequence);
            let (file, stats) = write_segment_file(vfs, id, &file_header, &root.delta)?;
            Ok((file, stats.max_buffered))
        }
        (RepKey::Index(i), RepRoot::Index(root)) => {
            let (def, _) = &header.indexes[&i];
            let table = &header.tables[&def.table];
            let file_header = crate::index_file::IndexFileHeader {
                written_at: c,
                index: i,
                table: def.table,
                next_sequence: table.next_sequence,
                column: def.bitmap_column(),
                data_type: table.def.columns[def.bitmap_column().index()].data_type,
                bands: def.bitmap_positions()[0].bands.clone(),
                schema_columns: u32::try_from(table.def.columns.len())
                    .expect("column slots fit a u32"),
            };
            crate::index_file::write_index_file_buffered(vfs, id, &file_header, root)
        }
        _ => panic!("{key:?}: the captured root is of the other kind"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Inputs {
        Inputs {
            epoch: 3,
            persisted: PersistState {
                replay_from: Timestamp::new(10),
                file_bytes: 100,
                replay_wal: 1_000,
                epoch: 3,
            },
            last_mut: Timestamp::new(12),
            flushing: false,
            wal_now: 1_049,
            checkpoint_wal_bytes: 100,
            help: false,
            persistable: true,
        }
    }

    /// Phase 24b (M3, review round 2 M2): a representation without a persisted form is
    /// `rebuild-required` at every checkpoint, regular and help, whatever the table's row of
    /// the decision table would be.
    #[test]
    fn an_unpersistable_representation_is_always_rebuild_required() {
        for help in [false, true] {
            for flushing in [false, true] {
                for (last_mut, replay_from) in [(12, 10), (10, 10), (12, 0)] {
                    let mut i = Inputs {
                        help,
                        flushing,
                        persistable: false,
                        ..inputs()
                    };
                    i.last_mut = Timestamp::new(last_mut);
                    i.persisted.replay_from = Timestamp::new(replay_from);
                    assert_eq!(
                        name(&decide_capture(&i)),
                        "rebuild-required",
                        "{help} {flushing} {last_mut} {replay_from}"
                    );
                }
            }
        }
    }

    fn name(d: &Decided) -> &'static str {
        match d {
            Decided::Write => "write",
            Decided::Raise => "raise",
            Decided::Keep => "keep",
            Decided::RebuildRequired => "rebuild-required",
        }
    }

    /// The decision table's rows after "not attached", each one and its order.
    #[test]
    fn the_decision_table_in_order() {
        let base = inputs();
        assert_eq!(name(&decide(&base)), "keep", "49 bytes < max(50, 100)");
        let mut i = base;
        i.wal_now = 1_100;
        assert_eq!(name(&decide(&i)), "write", "F = 100 reached");
        let mut i = base;
        i.persisted.file_bytes = 10;
        i.wal_now = 1_050;
        assert_eq!(name(&decide(&i)), "write", "cwb / 2 = 50 reached");
        let mut i = base;
        i.flushing = true;
        assert_eq!(name(&decide(&i)), "write", "checkpoint_flushing");
        let mut i = base;
        i.last_mut = Timestamp::new(10);
        i.flushing = true;
        i.wal_now = 1 << 30;
        assert_eq!(
            name(&decide(&i)),
            "raise",
            "unchanged: raised before any write rule"
        );
        let mut i = base;
        i.last_mut = Timestamp::new(10);
        i.epoch = 4;
        assert_eq!(name(&decide(&i)), "write", "epoch changed: never raised");
        let mut i = base;
        i.persisted.replay_from = Timestamp::ZERO;
        i.last_mut = Timestamp::ZERO;
        assert_eq!(name(&decide(&i)), "write", "no entry");
    }

    /// Code review of item 5b, M1: a help checkpoint never writes; it keeps a persisted
    /// entry (of any incarnation: code review of item 6, L5) and turns the others
    /// `rebuild-required`; its other decisions are the table's.
    #[test]
    fn a_help_checkpoint_never_writes() {
        let help = Inputs {
            help: true,
            ..inputs()
        };
        assert_eq!(name(&decide_capture(&help)), "keep", "below the threshold");
        let mut i = help;
        i.flushing = true;
        assert_eq!(
            name(&decide_capture(&i)),
            "keep",
            "a write of this incarnation"
        );
        let mut i = help;
        i.last_mut = Timestamp::new(10);
        assert_eq!(name(&decide_capture(&i)), "raise", "unchanged");
        let mut i = help;
        i.epoch = 4;
        assert_eq!(
            name(&decide_capture(&i)),
            "keep",
            "rebuilt since: the entry's file is still valid at its point (L5)"
        );
        let mut i = help;
        i.persisted.replay_from = Timestamp::ZERO;
        assert_eq!(name(&decide_capture(&i)), "rebuild-required", "no entry");
        let mut i = inputs();
        i.flushing = true;
        assert_eq!(name(&decide_capture(&i)), "write", "not a help checkpoint");
    }

    /// Code review of item 6, M1: a help checkpoint keeps an entry while it holds back less
    /// than `2 × max(cwb / 2, F)` of WAL and turns it `rebuild-required` from there (both
    /// terms, also for an entry of an earlier incarnation); a regular checkpoint writes.
    #[test]
    fn a_help_checkpoint_keeps_at_most_twice_the_threshold() {
        let help = Inputs {
            help: true,
            ..inputs()
        };
        // F = 100 > cwb / 2 = 50: the cap is 200 bytes since `replay_wal` = 1 000.
        for (wal_now, epoch, expected) in [
            (1_100, 3, "keep"),
            (1_199, 3, "keep"),
            (1_200, 3, "rebuild-required"),
            (1_199, 4, "keep"),
            (1_200, 4, "rebuild-required"),
            (5_000, 3, "rebuild-required"),
        ] {
            let i = Inputs {
                wal_now,
                epoch,
                ..help
            };
            assert_eq!(name(&decide_capture(&i)), expected, "{wal_now}, {epoch}");
            let plain = Inputs { help: false, ..i };
            assert_eq!(name(&decide_capture(&plain)), "write", "{wal_now}");
        }
        // F = 10 < cwb / 2 = 50: the cap is 100 bytes.
        let mut i = help;
        i.persisted.file_bytes = 10;
        i.wal_now = 1_099;
        assert_eq!(name(&decide_capture(&i)), "keep");
        i.wal_now = 1_100;
        assert_eq!(name(&decide_capture(&i)), "rebuild-required");
        assert_eq!(help_keep_cap(100, 10), 100);
        assert_eq!(help_keep_cap(100, 100), 200);
    }
}
