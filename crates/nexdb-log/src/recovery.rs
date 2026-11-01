//! Recovery (ADR 0002, 0012; Phase 1 spec, "Recovery").

use std::sync::Arc;

use nexdb_core::{Error, Result};

use crate::checkpoint::{
    Checkpointer, load_checkpoint, newest_valid_manifest, parse_checkpoint_name,
    parse_manifest_name,
};
use crate::probe::{Phase, PhaseProbe, mark};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::{WalWriter, has_valid_frame, list_segments, read_wal, segment_name};

/// What recovery found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Number of WAL records replayed after the checkpoint.
    pub replayed: usize,
    /// The last segment ended in a torn frame or header.
    pub torn_tail: bool,
    /// Whether recovery wrote a new checkpoint and manifest.
    pub checkpointed: bool,
    /// Files newer than the chosen manifest, left in place.
    pub newer_files: Vec<String>,
}

/// The recovered parts of a durable database.
pub(crate) struct Recovered {
    pub state: DurableState,
    pub checkpointer: Checkpointer,
    pub wal: WalWriter,
    pub report: RecoveryReport,
}

pub(crate) fn recover(
    vfs: Arc<dyn Vfs>,
    segment_size: u64,
    probe: Option<PhaseProbe>,
) -> Result<Recovered> {
    let p = probe.as_ref();
    mark(p, Phase::RecoveryRead);

    // 1. Choose the manifest.
    let names = vfs.list()?;
    let Some(manifest) = newest_valid_manifest(vfs.as_ref(), &names)? else {
        for (_, segment) in list_segments(vfs.as_ref())? {
            if has_valid_frame(&vfs.open(&segment)?.read_all()?) {
                return Err(Error::ManifestMissing);
            }
        }
        return Err(Error::NotADatabase);
    };
    let newer_files: Vec<String> = names
        .iter()
        .filter(|n| {
            parse_manifest_name(n).is_some_and(|k| k > manifest.n)
                || parse_checkpoint_name(n).is_some_and(|ts| ts > manifest.checkpoint_ts)
        })
        .cloned()
        .collect();

    // 2–3. Load the checkpoint and replay the WAL.
    let mut state = load_checkpoint(vfs.as_ref(), &manifest)?;
    let scan = read_wal(vfs.as_ref(), manifest.checkpoint_ts)?;
    for entry in &scan.entries {
        state
            .validate_and_apply(&entry.record)
            .map_err(|reason| Error::WalCorrupted {
                file: entry.file.clone(),
                offset: entry.offset,
                reason,
            })?;
    }

    // 4. Re-persist: checkpoint (no-op if nothing changed) and a fresh next segment.
    mark(p, Phase::RecoveryRepersist);
    let mut checkpointer = Checkpointer::new(vfs.clone(), Some(manifest), None);
    let checkpointed = checkpointer.write(&state)?;
    mark(p, Phase::RecoveryRepersist);
    let next = segment_name(state.visible_ts.next());
    if vfs.list()?.contains(&next) {
        vfs.remove(&next)?;
    }
    let wal = WalWriter::create(vfs.clone(), state.visible_ts.next(), segment_size, None)?;

    // 5. Cleanup, only after a manifest this process wrote and synced.
    if checkpointed {
        mark(p, Phase::RecoveryCleanup);
        checkpointer.cleanup();
    }
    mark(p, Phase::Idle);
    checkpointer.set_probe(probe.clone());
    let wal = wal.with_probe(probe);
    let report = RecoveryReport {
        replayed: scan.entries.len(),
        torn_tail: scan.torn_tail,
        checkpointed,
        newer_files,
    };
    Ok(Recovered {
        state,
        checkpointer,
        wal,
        report,
    })
}
