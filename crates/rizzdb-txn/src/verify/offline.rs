//! Offline read-only consistency verification (`Engine::verify_offline`) and shared
//! VFS-level file/manifest/WAL verification helpers (`ADR-0101`).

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
    /// Strictly read-only offline consistency verification over `ro_vfs` (`ADR-0101`).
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
        mut config: EngineConfig,
        options: VerifyOptions,
    ) -> Result<VerifyReport> {
        // Probe directory readability up front so a missing/unreadable path returns `Err(Io)`.
        let _ = ro_vfs.list()?;

        let mut report = VerifyReport::default();

        // Step A: Raw on-disk plan + manifest/file/WAL checks directly on `ro_vfs`.
        let plan = match rizzdb_log::recovery::plan(&ro_vfs) {
            Ok(p) => p,
            Err(e) => match classify_verify_err(e) {
                VerifyErrorClass::Abort(abort) => return Err(abort),
                VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                    report.findings.push(finding_from_recovery_error(&err));
                    return Ok(report);
                }
            },
        };

        let held = &plan.manifest;
        report.manifest_n = held.n;
        verify_manifest_on_vfs(ro_vfs.as_ref(), held, &mut report)?;

        let plan_meta = plan.history.meta_at(plan.history.last_ts());
        let mut known_ids: FxSet<FileId> = FxSet::new();
        let mut verified_blobs: FxMap<FileId, VerifiedBlob> = FxMap::new();
        let mut deferred_lsm_runs: Vec<(TableId, Vec<rizzdb_log::manifest::RunRef>)> = Vec::new();
        let mut deferred_index_segs: Vec<(
            IndexId,
            IndexSegmentFamily,
            rizzdb_log::manifest::IndexSegmentRef,
        )> = Vec::new();

        if let Some(fref) = held.system.file {
            known_ids.insert(fref.id);
            verify_small_file_on_vfs(ro_vfs.as_ref(), FileKind::System, fref, &mut report)?;
        }

        for (&tid, comp) in &held.tables {
            match comp {
                TableComponent::FullState(fs) => {
                    if let Some(fref) = fs.file {
                        known_ids.insert(fref.id);
                        verify_small_file_on_vfs(
                            ro_vfs.as_ref(),
                            FileKind::Table,
                            fref,
                            &mut report,
                        )?;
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
                                ro_vfs.as_ref(),
                                tid,
                                Tree::Index(ix_entry.index),
                                run,
                                &BlockFormat::Entries,
                                &|| Ok(()),
                                &mut report,
                            )?;
                        }
                    }
                }
            }
        }

        for (_, d) in held.persisted_derived() {
            known_ids.insert(d.file.id);
            verify_small_file_on_vfs(ro_vfs.as_ref(), FileKind::Index, d.file, &mut report)?;
        }

        let overlay_memory = rizzdb_core::MemoryManager::new(config.lsm.memory_budget);

        for (&idx_id, entry) in &held.index_segments {
            let idx_def = plan_meta.indexes.get(&idx_id).map(|(d, _)| d);
            let tdef = idx_def.and_then(|d| plan_meta.tables.get(&d.table).map(|m| &m.def));
            for seg in entry.segments() {
                known_ids.insert(seg.file.id);
                if idx_def.is_some() {
                    verify_index_segment_on_vfs(
                        ro_vfs.as_ref(),
                        entry.family,
                        seg,
                        idx_def,
                        tdef,
                        &overlay_memory,
                        None,
                        &|| Ok(()),
                        &mut report,
                    )?;
                } else {
                    deferred_index_segs.push((idx_id, entry.family, *seg));
                }
            }
        }

        for (&fid, entry) in &held.blobs {
            known_ids.insert(fid);
            verify_blob_file_on_vfs(
                ro_vfs.as_ref(),
                fid,
                entry.file,
                &|| Ok(()),
                &mut verified_blobs,
                &mut report,
            )?;
        }

        // Offline WAL check enforces strict clean-tail on every on-disk segment so torn/damaged
        // tails are always detected before overlay replay (`ADR-0101`).
        verify_wal_on_vfs(
            ro_vfs.as_ref(),
            held.min_replay_from(),
            held.min_replay_from(),
            true,
            true,
            VerifyCtx::offline(),
            &mut report,
        )?;

        // Step B: Open temporary `Engine` on an in-memory `ReadOnlyOverlayVfs` wrapping `ro_vfs`.
        config.maintenance = Maintenance::Manual;
        config.scrub.enabled = false;
        let overlay_vfs: Arc<dyn Vfs> = Arc::new(ReadOnlyOverlayVfs::new(
            Arc::clone(&ro_vfs),
            Arc::clone(&overlay_memory),
            rizzdb_core::MemoryClass::MaintenanceRecovery,
        ));
        match Engine::open(overlay_vfs, config) {
            Ok(overlay) => {
                let rec = overlay.recovery_report().clone();
                let cat_snap = overlay.inner.catalog_snapshot();

                // Complete verification of LSM row runs (including post-`.sys` `ADD COLUMN` and
                // `DROP TABLE` history) and any index segments created after `.sys`.
                for (tid, runs) in deferred_lsm_runs {
                    let row_format = latest_table_def(&cat_snap.catalog, tid)
                        .or_else(|| plan_meta.tables.get(&tid).map(|m| &m.def))
                        .map(crate::lsm::block_format)
                        .unwrap_or(BlockFormat::Entries);
                    for run in &runs {
                        verify_run_file_on_vfs(
                            ro_vfs.as_ref(),
                            tid,
                            Tree::Rows,
                            run,
                            &row_format,
                            &|| Ok(()),
                            &mut report,
                        )?;
                    }
                }
                for (idx_id, family, seg) in deferred_index_segs {
                    let idx_def = latest_index_def(&cat_snap.catalog, idx_id).cloned();
                    let tdef = idx_def
                        .as_ref()
                        .and_then(|d| latest_table_def(&cat_snap.catalog, d.table))
                        .cloned();
                    verify_index_segment_on_vfs(
                        ro_vfs.as_ref(),
                        family,
                        &seg,
                        idx_def.as_ref(),
                        tdef.as_ref(),
                        &overlay_memory,
                        Some(overlay.inner.lsm_env.files.pool()),
                        &|| Ok(()),
                        &mut report,
                    )?;
                }

                // Verify committed uncheckpointed `.blb` files discovered by WAL replay on disk.
                for e in overlay.inner.blobs.all_entries() {
                    let fid = e.file.id;
                    if known_ids.insert(fid) {
                        verify_blob_file_on_vfs(
                            ro_vfs.as_ref(),
                            fid,
                            e.file,
                            &|| Ok(()),
                            &mut verified_blobs,
                            &mut report,
                        )?;
                    }
                }

                // Surface any error-triggered derived rebuild not already reported above using
                // typed `DerivedRebuildKind` rather than parsing diagnostic strings (`ADR-0101`).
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
                                    VerifyFindingKind::FileCorrupted
                                        | VerifyFindingKind::FileMissing
                                ) && (f.target == target || f.target.ends_with(".seg"))
                            }) {
                                report.findings.push(VerifyFinding {
                                    kind: VerifyFindingKind::FileCorrupted,
                                    target,
                                    detail: format!(
                                        "derived index required rebuild during replay: {reason}"
                                    ),
                                });
                            }
                        }
                    }
                }

                if options.check_orphans {
                    verify_no_orphans_on_vfs(ro_vfs.as_ref(), &known_ids, &mut report);
                }

                if options.check_cross_structures {
                    let ro = overlay.inner.begin_read_only();
                    let _ro_stmt_guard = enter_verify_statement(&ro, &overlay_memory, None, None);
                    overlay.inner.verify_cross_structures_with_vfs(
                        &ro,
                        ro_vfs.as_ref(),
                        &verified_blobs,
                        VerifyCtx::offline(),
                        &mut report,
                    )?;
                }

                report.recovery = Some(rec);
                // Drop `overlay` without `close()` (all writes stay strictly in memory anyway).
            }
            Err(e) => match classify_verify_err(e) {
                VerifyErrorClass::Abort(abort) => return Err(abort),
                VerifyErrorClass::Io(err) | VerifyErrorClass::Corruption(err) => {
                    // Verify deferred runs/segments with fallback envelope check so findings are
                    // complete.
                    for (tid, runs) in deferred_lsm_runs {
                        let row_format = plan_meta
                            .tables
                            .get(&tid)
                            .map(|m| crate::lsm::block_format(&m.def))
                            .unwrap_or(BlockFormat::Entries);
                        for run in &runs {
                            verify_run_file_on_vfs(
                                ro_vfs.as_ref(),
                                tid,
                                Tree::Rows,
                                run,
                                &row_format,
                                &|| Ok(()),
                                &mut report,
                            )?;
                        }
                    }
                    for (_, family, seg) in deferred_index_segs {
                        verify_index_segment_on_vfs(
                            ro_vfs.as_ref(),
                            family,
                            &seg,
                            None,
                            None,
                            &overlay_memory,
                            None,
                            &|| Ok(()),
                            &mut report,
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
            },
        }

        Ok(report)
    }
}

fn finding_from_recovery_error(err: &Error) -> VerifyFinding {
    match err {
        Error::ManifestMissing => VerifyFinding {
            kind: VerifyFindingKind::ManifestCorrupted,
            target: "manifest".to_owned(),
            detail: err.to_string(),
        },
        Error::WalCorrupted { file, .. } => VerifyFinding {
            kind: VerifyFindingKind::WalCorrupted,
            target: if file.is_empty() {
                "wal".to_owned()
            } else {
                file.clone()
            },
            detail: err.to_string(),
        },
        Error::CheckpointCorrupted { file, .. } | Error::StorageCorrupted { file, .. } => {
            let kind = if file.starts_with("MANIFEST-") {
                VerifyFindingKind::ManifestCorrupted
            } else if file.ends_with(".blb") {
                VerifyFindingKind::BlobCorrupted
            } else {
                VerifyFindingKind::FileCorrupted
            };
            VerifyFinding {
                kind,
                target: file.clone(),
                detail: err.to_string(),
            }
        }
        Error::UnsupportedFormat { file, .. } => VerifyFinding {
            kind: VerifyFindingKind::FileCorrupted,
            target: file.clone(),
            detail: err.to_string(),
        },
        Error::Io { file, .. } => VerifyFinding {
            kind: VerifyFindingKind::IoError,
            target: file.clone(),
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
                detail: reason,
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
                BitmapSegmentReader::open(vfs, seg, &expect, uncached)
                    .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            (IndexKind::Bitmap { .. }, None) => Err(Error::CheckpointCorrupted {
                file: name.clone(),
                reason: format!(
                    "manifest bitmap index {} references missing table {}",
                    def.id, def.table
                ),
            }),
            (other, _) => Err(Error::CheckpointCorrupted {
                file: name.clone(),
                reason: format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            }),
        },
        (IndexSegmentFamily::JsonBitmap, Some(def)) => match &def.kind {
            IndexKind::JsonBitmap { column } => {
                let expect = JsonSegmentExpect {
                    index: def.id,
                    table: def.table,
                    column: *column,
                    is_base: seg.is_base,
                };
                JsonBitmapSegmentReader::open(vfs, seg, &expect, uncached)
                    .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            other => Err(Error::CheckpointCorrupted {
                file: name.clone(),
                reason: format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            }),
        },
        (IndexSegmentFamily::Fulltext, Some(def)) => match &def.kind {
            IndexKind::Fulltext { columns } => {
                let expect = FtsSegmentExpect {
                    index: def.id,
                    table: def.table,
                    columns: columns.clone(),
                    is_base: seg.is_base,
                };
                FtsSegmentReader::open(vfs, seg, &expect, uncached)
                    .and_then(|r| r.verify_all_blocks_cancellable(check_cancel))
            }
            other => Err(Error::CheckpointCorrupted {
                file: name.clone(),
                reason: format!(
                    "manifest segment family {family:?} disagrees with catalog index kind {other:?}"
                ),
            }),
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
                    Error::Io { file, .. } if !file.is_empty() => file.clone(),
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
                    Error::WalCorrupted { file, .. } if !file.is_empty() => file.clone(),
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
                // never races with concurrent WAL cleanup (`ADR-0101`).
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
    report: &mut VerifyReport,
) {
    let names = match vfs.list() {
        Ok(n) => n,
        Err(e) => {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IoError,
                target: "vfs.list".to_owned(),
                detail: e.to_string(),
            });
            return;
        }
    };
    for name in names {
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
}
