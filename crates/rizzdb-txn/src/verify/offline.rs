//! Offline read-only consistency verification (`Engine::verify_offline`) and shared
//! VFS-level file/manifest/WAL verification helpers (`docs/internals/storage-and-wal.md`).

use rizzdb_core::{FxMap, FxSet};
use std::sync::Arc;

use rizzdb_core::{Error, IndexDef, IndexId, IndexKind, Result, TableDef, TableId, Timestamp};
use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
use rizzdb_index::segment::fulltext::{FtsSegmentExpect, FtsSegmentReader};
use rizzdb_index::segment::json_bitmap::{JsonBitmapSegmentReader, JsonSegmentExpect};
use rizzdb_index::segment::verify_segment_envelope;
use rizzdb_log::blob::verify_blob_file_full_cancellable;
use rizzdb_log::checkpoint::manifest_name;
use rizzdb_log::files::{FileId, FileKind, FileRef, file_name, open_small_file, parse_file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, MAX_MANIFEST_LEN, ManifestV2, TableComponent};
use rizzdb_log::wal::{
    list_segments, verify_wal_segment_file_cancellable, verify_wal_segments_cancellable,
};
use rizzdb_log::{ReadOnlyOverlayVfs, Vfs};
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{RunHandle, Tree};

use super::{
    VerifiedBlob, VerifyCtx, VerifyErrorClass, VerifyFinding, VerifyFindingKind, VerifyOptions,
    VerifyReport, classify_verify_err, enter_verify_statement,
};
use crate::{Engine, EngineConfig, Maintenance};

impl Engine {
    /// Strictly read-only offline consistency verification over `ro_vfs` (`docs/internals/storage-and-wal.md`).
    ///
    /// Performs zero writes, locks, renames, deletions, or directory syncs on `ro_vfs`:
    /// 1. Validates the raw on-disk `MANIFEST-*`, every manifest-referenced `.sys`, `.tbl`,
    ///    `.run`, `.idx`, `.seg`, and `.blb` file, and every on-disk WAL segment with strict
    ///    clean-tail enforcement directly on `ro_vfs` (so torn WAL tails and corrupt derived
    ///    segments are caught before any replay can mask or rebuild them).
    /// 2. Opens a temporary `Engine` on an in-memory [`ReadOnlyOverlayVfs`] wrapping `ro_vfs`
    ///    (`Maintenance::Manual`, zero background workers) to simulate WAL replay in memory,
    ///    attaches its [`rizzdb_log::RecoveryReport`] to [`VerifyReport::recovery`], checks any uncheckpointed
    ///    `.blb` files and deferred runs/segments directly on `ro_vfs`, checks on-disk orphans,
    ///    and runs cross-structure verification without touching disk.
    ///
    /// # Errors
    ///
    /// `Io` if `ro_vfs` itself cannot be listed, or `MemoryBudgetExceeded` / `QueryCancelled` if
    /// verification runs out of configured memory or is cancelled. All database corruption and
    /// missing-file issues are returned inside [`VerifyReport::findings`].
    pub fn verify_offline(
        ro_vfs: Arc<dyn Vfs>,
        config: EngineConfig,
        options: VerifyOptions,
    ) -> Result<VerifyReport> {
        Self::verify_offline_cancellable(ro_vfs, config, options, None)
    }

    /// Cooperative-cancel variant of [`Self::verify_offline`]: setting `cancel` to `true` aborts
    /// verification at phase, file, block, WAL, and cross-structure boundaries with
    /// [`Error::QueryCancelled`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::verify_offline`], plus [`Error::QueryCancelled`] when `cancel` is tripped.
    pub fn verify_offline_cancellable(
        ro_vfs: Arc<dyn Vfs>,
        mut config: EngineConfig,
        options: VerifyOptions,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<VerifyReport> {
        let ctx = VerifyCtx::offline_cancellable(cancel.as_deref());
        let check_cancel = || ctx.check();
        check_cancel()?;

        // Probe directory readability up front so a missing/unreadable path returns `Err(Io)`.
        let _ = ro_vfs.list()?;
        check_cancel()?;

        let mut report = VerifyReport::default();

        // Step A: Raw on-disk plan + manifest/file/WAL checks directly on `ro_vfs`.
        let plan = match rizzdb_log::recovery::plan_cancellable(&ro_vfs, &check_cancel) {
            Ok(p) => p,
            Err(e) => match classify_verify_err(e) {
                VerifyErrorClass::Abort(abort) => return Err(abort),
                VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                    check_cancel()?;
                    report.findings.push(finding_from_recovery_error(&err));
                    return Ok(report);
                }
            },
        };

        let held = &plan.manifest;
        report.manifest_n = held.n;
        check_cancel()?;
        verify_manifest_on_vfs(ro_vfs.as_ref(), held, &mut report)?;

        let plan_meta = plan.history.meta_at(plan.history.last_ts());
        let overlay_memory = rizzdb_core::MemoryManager::new(config.lsm.memory_budget);
        let mut scan_state = verify_manifest_files_on_vfs(
            ro_vfs.as_ref(),
            held,
            &plan_meta,
            &overlay_memory,
            &check_cancel,
            &mut report,
        )?;

        // Offline WAL check enforces strict clean-tail on every on-disk segment so torn/damaged
        // tails are always detected before overlay replay (`docs/internals/storage-and-wal.md`).
        verify_wal_on_vfs(
            ro_vfs.as_ref(),
            held.min_replay_from(),
            held.min_replay_from(),
            true,
            true,
            ctx,
            &mut report,
        )?;
        check_cancel()?;

        // Step B: Open temporary `Engine` on an in-memory `ReadOnlyOverlayVfs` wrapping `ro_vfs`.
        config.maintenance = Maintenance::Manual;
        config.scrub.enabled = false;
        let overlay_vfs: Arc<dyn Vfs> = Arc::new(
            ReadOnlyOverlayVfs::new(
                Arc::clone(&ro_vfs),
                Arc::clone(&overlay_memory),
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            )
            .with_cancel(cancel.clone()),
        );
        match Engine::open_cancellable(overlay_vfs, config, &check_cancel) {
            Ok(overlay) => {
                verify_overlay_after_open(
                    &overlay,
                    ro_vfs.as_ref(),
                    &plan_meta,
                    &overlay_memory,
                    options,
                    cancel.clone(),
                    ctx,
                    &mut scan_state,
                    &mut report,
                )?;
                // Drop `overlay` without `close()` (all writes stay strictly in memory anyway).
            }
            Err(e) => {
                verify_deferred_on_open_err(
                    e,
                    ro_vfs.as_ref(),
                    &plan_meta,
                    &overlay_memory,
                    &check_cancel,
                    &mut scan_state,
                    &mut report,
                )?;
            }
        }

        Ok(report)
    }
}

type DeferredLsmRuns = Vec<(TableId, Vec<rizzdb_log::manifest::RunRef>)>;
type DeferredIndexSegs = Vec<(
    IndexId,
    IndexSegmentFamily,
    rizzdb_log::manifest::IndexSegmentRef,
)>;
type OfflineManifestScan = (
    FxSet<FileId>,
    FxMap<FileId, VerifiedBlob>,
    DeferredLsmRuns,
    DeferredIndexSegs,
);

fn verify_manifest_files_on_vfs(
    vfs: &dyn Vfs,
    held: &ManifestV2,
    plan_meta: &rizzdb_log::meta::DurableMeta,
    overlay_memory: &Arc<rizzdb_core::MemoryManager>,
    check_cancel: &dyn Fn() -> Result<()>,
    report: &mut VerifyReport,
) -> Result<OfflineManifestScan> {
    let mut known_ids = FxSet::new();
    let mut verified_blobs = FxMap::new();
    let mut deferred_lsm_runs = Vec::new();
    let mut deferred_index_segs = Vec::new();

    if let Some(fref) = held.system.file {
        check_cancel()?;
        known_ids.insert(fref.id);
        verify_small_file_on_vfs(vfs, FileKind::System, fref, report)?;
    }

    for (&tid, comp) in &held.tables {
        check_cancel()?;
        match comp {
            TableComponent::FullState(fs) => {
                if let Some(fref) = fs.file {
                    known_ids.insert(fref.id);
                    verify_small_file_on_vfs(vfs, FileKind::Table, fref, report)?;
                }
            }
            TableComponent::Lsm(lsm) => {
                let runs: Vec<_> = lsm.rows.levels.iter().flatten().cloned().collect();
                for run in &runs {
                    known_ids.insert(run.file.id);
                }
                if !runs.is_empty() {
                    deferred_lsm_runs.push((tid, runs));
                }
                for ix_entry in &lsm.indexes {
                    for run in ix_entry.tree.levels.iter().flatten() {
                        known_ids.insert(run.file.id);
                        verify_run_file_on_vfs(
                            vfs,
                            tid,
                            Tree::Index(ix_entry.index),
                            run,
                            &BlockFormat::Entries,
                            check_cancel,
                            report,
                        )?;
                    }
                }
            }
        }
    }

    for (_, d) in held.persisted_derived() {
        check_cancel()?;
        known_ids.insert(d.file.id);
        verify_small_file_on_vfs(vfs, FileKind::Index, d.file, report)?;
    }

    for (&idx_id, entry) in &held.index_segments {
        let idx_def = plan_meta.indexes.get(&idx_id).map(|(d, _)| d);
        let tdef = idx_def.and_then(|d| plan_meta.tables.get(&d.table).map(|m| &m.def));
        for seg in entry.segments() {
            known_ids.insert(seg.file.id);
            if idx_def.is_some() {
                verify_index_segment_on_vfs(
                    vfs,
                    entry.family,
                    seg,
                    idx_def,
                    tdef,
                    overlay_memory,
                    None,
                    check_cancel,
                    report,
                )?;
            } else {
                deferred_index_segs.push((idx_id, entry.family, *seg));
            }
        }
    }

    for (&fid, entry) in &held.blobs {
        known_ids.insert(fid);
        verify_blob_file_on_vfs(
            vfs,
            fid,
            entry.file,
            check_cancel,
            &mut verified_blobs,
            report,
        )?;
    }

    Ok((
        known_ids,
        verified_blobs,
        deferred_lsm_runs,
        deferred_index_segs,
    ))
}

#[allow(clippy::too_many_arguments)]
fn verify_overlay_after_open(
    overlay: &Engine,
    ro_vfs: &dyn Vfs,
    plan_meta: &rizzdb_log::meta::DurableMeta,
    overlay_memory: &Arc<rizzdb_core::MemoryManager>,
    options: VerifyOptions,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ctx: VerifyCtx<'_>,
    scan: &mut OfflineManifestScan,
    report: &mut VerifyReport,
) -> Result<()> {
    let check_cancel = || ctx.check();
    check_cancel()?;
    let rec = overlay.recovery_report().clone();
    let cat_snap = overlay.inner.catalog_snapshot();

    let (known_ids, verified_blobs, deferred_lsm_runs, deferred_index_segs) = scan;

    // Complete verification of LSM row runs (including post-`.sys` `ADD COLUMN` and
    // `DROP TABLE` history) and any index segments created after `.sys`.
    for (tid, runs) in std::mem::take(deferred_lsm_runs) {
        let row_format = latest_table_def(&cat_snap.catalog, tid)
            .or_else(|| plan_meta.tables.get(&tid).map(|m| &m.def))
            .map(crate::lsm::block_format)
            .unwrap_or(BlockFormat::Entries);
        for run in &runs {
            verify_run_file_on_vfs(
                ro_vfs,
                tid,
                Tree::Rows,
                run,
                &row_format,
                &check_cancel,
                report,
            )?;
        }
    }
    for (idx_id, family, seg) in std::mem::take(deferred_index_segs) {
        let idx_def = latest_index_def(&cat_snap.catalog, idx_id).cloned();
        let tdef = idx_def
            .as_ref()
            .and_then(|d| latest_table_def(&cat_snap.catalog, d.table))
            .cloned();
        verify_index_segment_on_vfs(
            ro_vfs,
            family,
            &seg,
            idx_def.as_ref(),
            tdef.as_ref(),
            overlay_memory,
            Some(overlay.inner.lsm_env.files.pool()),
            &check_cancel,
            report,
        )?;
    }

    // Verify committed uncheckpointed `.blb` files discovered by WAL replay on disk.
    for e in overlay.inner.blobs.all_entries() {
        let fid = e.file.id;
        if known_ids.insert(fid) {
            verify_blob_file_on_vfs(ro_vfs, fid, e.file, &check_cancel, verified_blobs, report)?;
        }
    }

    record_derived_rebuild_findings(&rec, report);

    if options.check_orphans {
        check_cancel()?;
        verify_no_orphans_on_vfs(ro_vfs, known_ids, &check_cancel, report)?;
    }

    if options.check_cross_structures {
        check_cancel()?;
        let ro = overlay.inner.begin_read_only();
        let _ro_stmt_guard = enter_verify_statement(&ro, overlay_memory, cancel, None);
        overlay
            .inner
            .verify_cross_structures_with_vfs(&ro, ro_vfs, verified_blobs, ctx, report)?;
    }

    report.recovery = Some(rec);
    Ok(())
}

/// Surfaces any error-triggered derived rebuild not already reported above using typed
/// `DerivedRebuildKind` rather than parsing diagnostic strings (`docs/internals/storage-and-wal.md`).
fn record_derived_rebuild_findings(rec: &rizzdb_log::RecoveryReport, report: &mut VerifyReport) {
    for (rep_key, kind) in &rec.derived_rebuild_kinds {
        let target = format!("{rep_key:?}");
        let reason = rec
            .derived_rebuilt
            .iter()
            .find(|(k, _)| k == rep_key)
            .map_or("derived rebuild", |(_, r)| r.as_str());
        match kind {
            rizzdb_log::recovery::DerivedRebuildKind::Normal => {}
            rizzdb_log::recovery::DerivedRebuildKind::IoError => {
                if !report.findings.iter().any(|f| {
                    f.kind == VerifyFindingKind::IoError
                        && (f.target == target || f.target.ends_with(".seg"))
                }) {
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IoError,
                        target,
                        detail: format!(
                            "derived index segment read failed with I/O error during replay: {reason}"
                        ),
                    });
                }
            }
            rizzdb_log::recovery::DerivedRebuildKind::Corrupted => {
                if !report.findings.iter().any(|f| {
                    matches!(
                        f.kind,
                        VerifyFindingKind::FileCorrupted | VerifyFindingKind::FileMissing
                    ) && (f.target == target || f.target.ends_with(".seg"))
                }) {
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::FileCorrupted,
                        target,
                        detail: format!("derived index required rebuild during replay: {reason}"),
                    });
                }
            }
        }
    }
}

fn verify_deferred_on_open_err(
    err: Error,
    ro_vfs: &dyn Vfs,
    plan_meta: &rizzdb_log::meta::DurableMeta,
    overlay_memory: &Arc<rizzdb_core::MemoryManager>,
    check_cancel: &dyn Fn() -> Result<()>,
    scan: &mut OfflineManifestScan,
    report: &mut VerifyReport,
) -> Result<()> {
    match classify_verify_err(err) {
        VerifyErrorClass::Abort(abort) => return Err(abort),
        VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
            check_cancel()?;
            let (_, _, deferred_lsm_runs, deferred_index_segs) = scan;
            // Verify deferred runs/segments with fallback envelope check so findings are complete.
            for (tid, runs) in std::mem::take(deferred_lsm_runs) {
                let row_format = plan_meta
                    .tables
                    .get(&tid)
                    .map(|m| crate::lsm::block_format(&m.def))
                    .unwrap_or(BlockFormat::Entries);
                for run in &runs {
                    verify_run_file_on_vfs(
                        ro_vfs,
                        tid,
                        Tree::Rows,
                        run,
                        &row_format,
                        check_cancel,
                        report,
                    )?;
                }
            }
            for (_, family, seg) in std::mem::take(deferred_index_segs) {
                verify_index_segment_on_vfs(
                    ro_vfs,
                    family,
                    &seg,
                    None,
                    None,
                    overlay_memory,
                    None,
                    check_cancel,
                    report,
                )?;
            }
            let f = finding_from_recovery_error(&err);
            if !report
                .findings
                .iter()
                .any(|existing| existing.kind == f.kind && existing.target == f.target)
            {
                report.findings.push(f);
            }
        }
    }
    Ok(())
}

fn finding_from_recovery_error(err: &Error) -> VerifyFinding {
    match err {
        Error::ManifestMissing => VerifyFinding {
            kind: VerifyFindingKind::ManifestCorrupted,
            target: "manifest".to_owned(),
            detail: err.to_string(),
        },
        Error::WalCorrupted(c) => VerifyFinding {
            kind: VerifyFindingKind::WalCorrupted,
            target: if c.file.is_empty() {
                "wal".to_owned()
            } else {
                c.file.clone()
            },
            detail: err.to_string(),
        },
        Error::CheckpointCorrupted(c) => {
            let kind = if c.file.starts_with("MANIFEST-") {
                VerifyFindingKind::ManifestCorrupted
            } else if c.file.ends_with(".blb") {
                VerifyFindingKind::BlobCorrupted
            } else {
                VerifyFindingKind::FileCorrupted
            };
            VerifyFinding {
                kind,
                target: c.file.clone(),
                detail: err.to_string(),
            }
        }
        Error::StorageCorrupted(c) => {
            let kind = if c.file.starts_with("MANIFEST-") {
                VerifyFindingKind::ManifestCorrupted
            } else if c.file.ends_with(".blb") {
                VerifyFindingKind::BlobCorrupted
            } else {
                VerifyFindingKind::FileCorrupted
            };
            VerifyFinding {
                kind,
                target: c.file.clone(),
                detail: err.to_string(),
            }
        }
        Error::UnsupportedFormat(u) => VerifyFinding {
            kind: VerifyFindingKind::FileCorrupted,
            target: u.file.clone(),
            detail: err.to_string(),
        },
        Error::Io(io) => VerifyFinding {
            kind: VerifyFindingKind::IoError,
            target: io.file.clone(),
            detail: err.to_string(),
        },
        other => VerifyFinding {
            kind: VerifyFindingKind::FileCorrupted,
            target: "recovery".to_owned(),
            detail: other.to_string(),
        },
    }
}

fn push_file_verify_err(
    vfs: &dyn Vfs,
    name: String,
    err: Error,
    missing_kind: VerifyFindingKind,
    corrupt_kind: VerifyFindingKind,
    report: &mut VerifyReport,
) -> Result<()> {
    match classify_verify_err(err) {
        VerifyErrorClass::Abort(abort) => Err(abort),
        VerifyErrorClass::Io(e) => {
            let kind = if !vfs.exists(&name).unwrap_or(true) {
                missing_kind
            } else {
                VerifyFindingKind::IoError
            };
            report.findings.push(VerifyFinding {
                kind,
                target: name,
                detail: e.to_string(),
            });
            Ok(())
        }
        VerifyErrorClass::Corruption(e) => {
            let kind = if !vfs.exists(&name).unwrap_or(true) {
                missing_kind
            } else {
                corrupt_kind
            };
            report.findings.push(VerifyFinding {
                kind,
                target: name,
                detail: e.to_string(),
            });
            Ok(())
        }
    }
}

pub(super) fn verify_manifest_on_vfs(
    vfs: &dyn Vfs,
    held: &ManifestV2,
    report: &mut VerifyReport,
) -> Result<()> {
    let name = manifest_name(held.n);
    let rf = match vfs.open_read(&name) {
        Ok(f) => f,
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => return Err(abort),
            VerifyErrorClass::Io(err) => {
                let kind = if !vfs.exists(&name).unwrap_or(true) {
                    VerifyFindingKind::ManifestCorrupted
                } else {
                    VerifyFindingKind::IoError
                };
                report.findings.push(VerifyFinding {
                    kind,
                    target: name,
                    detail: format!("cannot open active manifest: {err}"),
                });
                return Ok(());
            }
            VerifyErrorClass::Corruption(err) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::ManifestCorrupted,
                    target: name,
                    detail: format!("cannot open active manifest: {err}"),
                });
                return Ok(());
            }
        },
    };
    let len = match rf.len() {
        Ok(l) => l,
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => return Err(abort),
            VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: name,
                    detail: err.to_string(),
                });
                return Ok(());
            }
        },
    };
    if len > MAX_MANIFEST_LEN as u64 {
        report.findings.push(VerifyFinding {
            kind: VerifyFindingKind::ManifestCorrupted,
            target: name,
            detail: format!("manifest length {len} exceeds MAX_MANIFEST_LEN"),
        });
        return Ok(());
    }
    let bytes = match rf.read_at(0, len as usize) {
        Ok(b) => b,
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => return Err(abort),
            VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: name,
                    detail: err.to_string(),
                });
                return Ok(());
            }
        },
    };
    report.bytes_checked = report.bytes_checked.saturating_add(len);
    match ManifestV2::decode_checked(&name, &bytes) {
        Ok(decoded) => {
            if decoded.n != held.n {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::ManifestCorrupted,
                    target: name,
                    detail: format!("decoded manifest number {} != {}", decoded.n, held.n),
                });
            }
        }
        Err(reason) => {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::ManifestCorrupted,
                target: name,
                detail: reason.to_string(),
            });
        }
    }
    Ok(())
}

pub(super) fn verify_small_file_on_vfs(
    vfs: &dyn Vfs,
    kind: FileKind,
    fref: FileRef,
    report: &mut VerifyReport,
) -> Result<()> {
    let name = file_name(fref.id, kind);
    report.files_checked += 1;
    let res = vfs.list().and_then(|mut names| {
        names.sort();
        open_small_file(vfs, &names, kind, &fref)?.read_body()
    });
    match res {
        Ok(_) => {
            report.bytes_checked = report.bytes_checked.saturating_add(fref.len);
            Ok(())
        }
        Err(e) => push_file_verify_err(
            vfs,
            name,
            e,
            VerifyFindingKind::FileMissing,
            VerifyFindingKind::FileCorrupted,
            report,
        ),
    }
}

/// Returns the latest historical `TableDef` recorded for `tid` in `catalog`, even if the table
/// was subsequently dropped (so `verify` still opens column-primary `.run` files with the right
/// `BlockFormat` until GC/compaction retires them).
pub(super) fn latest_table_def(
    catalog: &crate::catalog::Catalog,
    tid: TableId,
) -> Option<&TableDef> {
    catalog
        .tables
        .iter()
        .rev()
        .find(|e| e.def.id == tid)
        .map(|e| e.def.as_ref())
}

/// Returns the latest historical `IndexDef` recorded for `idx_id` in `catalog`, even if dropped.
pub(super) fn latest_index_def(
    catalog: &crate::catalog::Catalog,
    idx_id: IndexId,
) -> Option<&IndexDef> {
    catalog
        .indexes
        .iter()
        .rev()
        .find(|e| e.def.id == idx_id)
        .map(|e| &e.def)
}

pub(super) fn verify_run_file_on_vfs(
    vfs: &dyn Vfs,
    table: TableId,
    tree: Tree,
    run: &rizzdb_log::manifest::RunRef,
    format: &BlockFormat,
    check_cancel: &dyn Fn() -> Result<()>,
    report: &mut VerifyReport,
) -> Result<()> {
    check_cancel()?;
    let name = file_name(run.file.id, FileKind::Run);
    report.files_checked += 1;
    let res = RunHandle::open_format(vfs, run, tree, table, format)
        .and_then(|handle| handle.verify_all_blocks_cancellable(check_cancel));
    match res {
        Ok(bytes) => {
            report.bytes_checked = report.bytes_checked.saturating_add(bytes);
            Ok(())
        }
        Err(e) => push_file_verify_err(
            vfs,
            name,
            e,
            VerifyFindingKind::FileMissing,
            VerifyFindingKind::FileCorrupted,
            report,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn verify_index_segment_on_vfs(
    vfs: &dyn Vfs,
    family: IndexSegmentFamily,
    seg: &rizzdb_log::manifest::IndexSegmentRef,
    idx_def: Option<&IndexDef>,
    tdef: Option<&TableDef>,
    memory: &Arc<rizzdb_core::MemoryManager>,
    file_pool: Option<&Arc<rizzdb_log::FilePool>>,
    check_cancel: &dyn Fn() -> Result<()>,
    report: &mut VerifyReport,
) -> Result<()> {
    check_cancel()?;
    let name = file_name(seg.file.id, FileKind::IndexSegment);
    report.files_checked += 1;
    let uncached = crate::seg_store::uncached_segment_cache(Arc::clone(memory), file_pool.cloned());

    let res: Result<u64> = match (family, idx_def) {
        (IndexSegmentFamily::Bitmap, Some(def)) => match (&def.kind, tdef) {
            (IndexKind::Bitmap { columns }, Some(tdef)) => {
                let positions: Vec<PositionHeader> = columns
                    .iter()
                    .map(|c| PositionHeader {
                        column: c.column,
                        data_type: tdef.columns[c.column.index()].data_type,
                        bands: c.bands.clone(),
                    })
                    .collect();
                let expect = BitmapSegmentExpect {
                    def: def.clone(),
                    positions,
                };
                BitmapSegmentReader::open_in(
                    vfs,
                    seg,
                    &expect,
                    uncached,
                    rizzdb_core::MemoryClass::MaintenanceRecovery,
                )
                .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            (IndexKind::Bitmap { .. }, None) => Err(Error::checkpoint_corrupted(
                name.clone(),
                format!(
                    "manifest bitmap index {} references missing table {}",
                    def.id, def.table
                ),
            )),
            (other, _) => Err(Error::checkpoint_corrupted(
                name.clone(),
                format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            )),
        },
        (IndexSegmentFamily::JsonBitmap, Some(def)) => match &def.kind {
            IndexKind::JsonBitmap { column } => {
                let expect = JsonSegmentExpect {
                    index: def.id,
                    table: def.table,
                    column: *column,
                    is_base: seg.is_base,
                };
                JsonBitmapSegmentReader::open_in(
                    vfs,
                    seg,
                    &expect,
                    uncached,
                    rizzdb_core::MemoryClass::MaintenanceRecovery,
                )
                .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            other => Err(Error::checkpoint_corrupted(
                name.clone(),
                format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            )),
        },
        (IndexSegmentFamily::Fulltext, Some(def)) => match &def.kind {
            IndexKind::Fulltext { columns } => {
                let expect = FtsSegmentExpect {
                    index: def.id,
                    table: def.table,
                    columns: columns.clone(),
                    is_base: seg.is_base,
                };
                FtsSegmentReader::open_in(
                    vfs,
                    seg,
                    &expect,
                    uncached,
                    rizzdb_core::MemoryClass::MaintenanceRecovery,
                )
                .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            other => Err(Error::checkpoint_corrupted(
                name.clone(),
                format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            )),
        },
        (_, None) => verify_seg_envelope_only_on_vfs(vfs, seg, family, uncached.as_ref()),
    };

    match res {
        Ok(bytes) => {
            report.bytes_checked = report.bytes_checked.saturating_add(bytes);
            Ok(())
        }
        Err(e) => push_file_verify_err(
            vfs,
            name,
            e,
            VerifyFindingKind::FileMissing,
            VerifyFindingKind::FileCorrupted,
            report,
        ),
    }
}

pub(super) fn verify_seg_envelope_only_on_vfs(
    vfs: &dyn Vfs,
    seg: &rizzdb_log::manifest::IndexSegmentRef,
    family: IndexSegmentFamily,
    cache: &dyn rizzdb_index::segment::cache::SegmentCache,
) -> Result<u64> {
    verify_segment_envelope(vfs, seg, family, cache)
}

pub(super) fn verify_blob_file_on_vfs(
    vfs: &dyn Vfs,
    fid: FileId,
    fref: FileRef,
    check_cancel: &dyn Fn() -> Result<()>,
    verified_blobs: &mut FxMap<FileId, VerifiedBlob>,
    report: &mut VerifyReport,
) -> Result<()> {
    check_cancel()?;
    report.files_checked += 1;
    report.blobs_checked += 1;
    let name = file_name(fid, FileKind::Blob);
    match verify_blob_file_full_cancellable(vfs, fref, check_cancel) {
        Ok((_, bytes)) => {
            report.bytes_checked = report.bytes_checked.saturating_add(bytes);
            verified_blobs.insert(fid, VerifiedBlob::Ok(fref));
            Ok(())
        }
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => Err(abort),
            VerifyErrorClass::Io(err) => {
                verified_blobs.insert(fid, VerifiedBlob::IoError);
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: name,
                    detail: err.to_string(),
                });
                Ok(())
            }
            VerifyErrorClass::Corruption(err) => {
                let kind = match vfs.exists(&name) {
                    Ok(false) => VerifyFindingKind::BlobMissing,
                    Ok(true) => VerifyFindingKind::BlobCorrupted,
                    Err(_) => {
                        verified_blobs.insert(fid, VerifiedBlob::IoError);
                        VerifyFindingKind::IoError
                    }
                };
                report.findings.push(VerifyFinding {
                    kind,
                    target: name,
                    detail: err.to_string(),
                });
                Ok(())
            }
        },
    }
}

pub(super) fn verify_wal_on_vfs(
    vfs: &dyn Vfs,
    replay_from: Timestamp,
    pinned_wal_from: Timestamp,
    require_clean_tail: bool,
    check_all_segments: bool,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> Result<()> {
    let check_ctx = || ctx.check();
    ctx.check()?;
    match verify_wal_segments_cancellable(vfs, replay_from, require_clean_tail, &check_ctx) {
        Ok((segs, bytes)) => {
            report.wal_segments_checked += segs;
            report.bytes_checked = report.bytes_checked.saturating_add(bytes);
        }
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => return Err(abort),
            VerifyErrorClass::Io(err) => {
                let target = match &err {
                    Error::Io(io) if !io.file.is_empty() => io.file.clone(),
                    _ => "wal".to_owned(),
                };
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target,
                    detail: err.to_string(),
                });
            }
            VerifyErrorClass::Corruption(err) => {
                let target = match &err {
                    Error::WalCorrupted(c) if !c.file.is_empty() => c.file.clone(),
                    _ => "wal".to_owned(),
                };
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::WalCorrupted,
                    target,
                    detail: err.to_string(),
                });
            }
        },
    }
    ctx.check()?;
    if let Ok(all_segs) = list_segments(vfs) {
        for (i, (_, name)) in all_segs.iter().enumerate() {
            ctx.check()?;
            let is_last = i + 1 == all_segs.len();
            if !check_all_segments && !is_last && all_segs[i + 1].0 <= pinned_wal_from.next() {
                // Online verify skips already-covered segments not pinned by `FileHold` so it
                // never races with concurrent WAL cleanup (`docs/internals/storage-and-wal.md`).
                continue;
            }
            let allow_torn_tail = !require_clean_tail && is_last;
            if let Err(e) =
                verify_wal_segment_file_cancellable(vfs, name, allow_torn_tail, &check_ctx)
            {
                match classify_verify_err(e) {
                    VerifyErrorClass::Abort(abort) => return Err(abort),
                    VerifyErrorClass::Io(err) => {
                        if !report
                            .findings
                            .iter()
                            .any(|f| f.kind == VerifyFindingKind::IoError && f.target == *name)
                        {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IoError,
                                target: name.clone(),
                                detail: err.to_string(),
                            });
                        }
                    }
                    VerifyErrorClass::Corruption(err) => {
                        if !report
                            .findings
                            .iter()
                            .any(|f| f.kind == VerifyFindingKind::WalCorrupted && f.target == *name)
                        {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::WalCorrupted,
                                target: name.clone(),
                                detail: err.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn verify_no_orphans_on_vfs(
    vfs: &dyn Vfs,
    known_ids: &FxSet<FileId>,
    check_cancel: &dyn Fn() -> Result<()>,
    report: &mut VerifyReport,
) -> Result<()> {
    check_cancel()?;
    let names = match vfs.list() {
        Ok(n) => n,
        Err(e) => match classify_verify_err(e) {
            VerifyErrorClass::Abort(abort) => return Err(abort),
            VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: "vfs.list".to_owned(),
                    detail: err.to_string(),
                });
                return Ok(());
            }
        },
    };
    for (idx, name) in names.into_iter().enumerate() {
        if (idx & 0x3f) == 0 {
            check_cancel()?;
        }
        let Some((fid, kind)) = parse_file_name(&name) else {
            continue;
        };
        if !known_ids.contains(&fid) {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::OrphanFile,
                target: name,
                detail: format!(
                    "unreferenced {:?} file (id={}) not in manifest or committed blobs",
                    kind,
                    fid.get()
                ),
            });
        }
    }
    Ok(())
}
