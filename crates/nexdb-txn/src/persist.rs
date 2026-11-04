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

use nexdb_core::Timestamp;
use nexdb_log::files::{FileId, FileRef};
use nexdb_log::manifest::RepKey;
use nexdb_log::{DurableState, Vfs};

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
#[allow(dead_code)] // the roots are read by work item 5b's file writers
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
}

/// The decision for an attached representation (the rows of the decision table after "not
/// attached").
pub(crate) enum Decided {
    Write,
    Raise,
    Keep,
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

/// Writes the representation's file at `c` (checkpoint step 4, outside every engine lock).
///
/// **Item 5a stub** (Phase 14 spec, work item 5a: "decision-table tests with stub writes"):
/// writes a placeholder of the key's file kind (`nexdb-log`'s fixture placeholder: envelope
/// header, `written_at` and the id, a footer of the kind's layout), synced, which nothing
/// decodes before item 6. Work item 5b replaces it with the segment file writer (from
/// `root.delta.merge_cursor(C)`) and the index file writer (from the `IndexRoot`).
///
/// # Errors
///
/// I/O errors.
pub(crate) fn write_rep_file(
    vfs: &dyn Vfs,
    id: FileId,
    key: RepKey,
    c: Timestamp,
    root: &RepRoot,
) -> nexdb_core::Result<FileRef> {
    let _ = root; // item 5b reads it
    let at = DurableState {
        visible_ts: c,
        ..DurableState::default()
    };
    nexdb_log::testing::write_placeholder_derived_file(vfs, id, key, &at)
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
        }
    }

    fn name(d: &Decided) -> &'static str {
        match d {
            Decided::Write => "write",
            Decided::Raise => "raise",
            Decided::Keep => "keep",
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
}
