//! Recovery (ADR 0002, 0012; Phase 1 spec, "Recovery").

use std::sync::Arc;

use nexdb_core::{Error, Result};

use crate::checkpoint::{
    Checkpointer, holds_data, load_checkpoint, newest_valid_manifest, parse_checkpoint_name,
    parse_manifest_name,
};
use crate::manifest::AnyManifest;
use crate::probe::{Phase, PhaseProbe, mark};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::{WalWriter, read_wal, segment_name};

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
    let manifest = match newest_valid_manifest(vfs.as_ref(), &names)? {
        Some(AnyManifest::V1(m)) => m,
        // Transitional until recovery v2 (Phase 13a item 4): this binary writes no format 2
        // manifest yet.
        Some(AnyManifest::V2(_)) => {
            return Err(Error::Unsupported {
                message: "manifest format 2 (recovery v2 is not implemented yet)".to_owned(),
            });
        }
        None if holds_data(vfs.as_ref(), &names)? => return Err(Error::ManifestMissing),
        None => return Err(Error::NotADatabase),
    };
    let newer_files: Vec<String> = names
        .iter()
        .filter(|n| {
            parse_manifest_name(n).is_some_and(|k| k > manifest.n)
                || parse_checkpoint_name(n).is_some_and(|ts| ts > manifest.checkpoint_ts)
        })
        .cloned()
        .collect();

    // 2–3. Load the checkpoint and replay the WAL. Every replayed record is validated against
    // the full recovered state, row-level rules included (the durable layer checks only the
    // meta rules before appending, ADR 0017 amendment 8). A violation fails recovery hard,
    // naming the record (commit timestamp, kind) and the offending mutation (table, `RowId`,
    // key) with the rule.
    let mut state = load_checkpoint(vfs.as_ref(), &manifest)?;
    let scan = read_wal(vfs.as_ref(), manifest.checkpoint_ts)?;
    for entry in &scan.entries {
        state
            .validate_and_apply(&entry.record)
            .map_err(|reason| Error::WalCorrupted {
                file: entry.file.clone(),
                offset: entry.offset,
                reason: format!("{}: {reason}", entry.record.describe()),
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
