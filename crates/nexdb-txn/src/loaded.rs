//! Persisted representations at recovery (Phase 14 spec, "Recovery", steps 2–5 and 7; ADR 0022
//! amendments 2, 5 and 6; ADR 0016 note at the Phase 14 spec).
//!
//! Recovery loads every kind 5 entry's file into a **private** writer ([`LoadedRep`]): an
//! index's [`LoadedIndexWriter`] (Phase 25b, ADR 0035: indexes are the only persisted
//! representations; a database written before Phase 25b, which may hold a projection, is
//! refused at its manifest). Replay hands each loaded writer the records of its table above
//! its own `replay_from`, under `catch_unwind` (a panic drops that writer: reason "replay panic").
//! At the end of replay, after the authorities, each loaded writer is checked against the
//! recovered table (`next_sequence`, rule X8), and an index settles its loaded D. The
//! survivors are re-persisted (written if they replayed
//! a mutation, raised otherwise) and attached at the engine start without the handover (P4).
//! Every failure makes that representation rebuild through the handover instead (P3), with the
//! reason in [`RecoveryReport::derived_rebuilt`](nexdb_log::recovery::RecoveryReport).

use std::collections::BTreeMap;

use nexdb_core::{IndexId, Result, TableId, Timestamp};
use nexdb_log::files::FileRef;
use nexdb_log::manifest::{DerivedState, RepKey};
use nexdb_log::recovery::RecoveryPlan;
use nexdb_log::{CommitRecord, DurableMeta, Vfs};

use crate::index::source::RowSource;
use crate::index::writer::{LoadedIndexWriter, SettlePath};
use crate::synchronous::{SyncStats, SyncWriter, with_injection};
use nexdb_base::sync::Arc;
use nexdb_index::file::IndexFileExpect;
use nexdb_index::persist::PersistState;
use nexdb_index::rep::RepId;
use nexdb_index::shared::{IndexShared, IndexStats};

/// The shared states of the representations recovery handles, created before the engine so the
/// loaded writers (which hold them) and the engine's maps are the same objects; the engine
/// start creates the states of representations created in the replayed tail.
#[derive(Default)]
pub struct RepStates {
    /// Per index of the recovered catalog, its shared state.
    pub indexes: BTreeMap<IndexId, Arc<IndexShared>>,
    /// The engine's `SyncStats`.
    pub sync_stats: std::sync::Arc<SyncStats>,
    /// The engine's `IndexStats` (index writers count into it).
    pub index_stats: std::sync::Arc<IndexStats>,
}

/// What the engine start receives from recovery (Phase 14 recovery step 7).
#[derive(Default)]
pub struct Recovered {
    /// The representations' shared states, handed to the engine.
    pub states: RepStates,
    /// Loaded writers to attach (root → `Attached` → `applied = visible_ts`), each with its
    /// entry in the manifest now current (`replay_wal = 0`; the epoch is set at the attach).
    pub attach: Vec<(Box<dyn SyncWriter>, PersistState)>,
    /// Per table, the last replayed commit that mutated it (5a review M1: set when the first
    /// catalog snapshot is built, before any storage task or checkpoint can run).
    pub last_mutation: BTreeMap<TableId, Timestamp>,
}

/// What the loading of representations takes from the engine's configuration (Phase 29c,
/// B11: built by recovery from `EngineConfig`'s accessors, so this module names no engine
/// type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadOptions {
    /// Load kind 5 entries' files (`EngineConfig::test_load_representations`); off, every
    /// persisted representation is rebuilt.
    pub load: bool,
    /// The index code limit (`EngineConfig::test_max_index_codes`): a file with more values
    /// fails its checks (X6).
    pub max_codes: u32,
    /// The settle's chunk size (`EngineConfig::test_work_batch`, at least 1).
    pub work_batch: usize,
}

/// A loaded writer before the end of replay.
enum Writer {
    Index(Box<LoadedIndexWriter>),
}

/// One representation loaded from its kind 5 entry (recovery step 2).
pub struct LoadedRep {
    /// The representation's table.
    pub table: TableId,
    /// The entry's `replay_from`: only records above it are applied.
    pub replay_from: Timestamp,
    /// The file's `next_sequence` (the table's at `written_at`; X8 after replay).
    pub next_sequence: u64,
    /// Replayed a mutation of its table (re-persist: `Write`, else `Raise`).
    pub replayed: bool,
    writer: Writer,
}

/// A loaded writer after the end of replay, ready for the re-persist and the attach.
pub struct Ready {
    /// The representation's manifest key.
    pub key: RepKey,
    /// Its table.
    pub table: TableId,
    /// The loaded entry's `replay_from`.
    pub replay_from: Timestamp,
    /// Replayed a mutation of its table (re-persist: `Write`, else `Raise`).
    pub replayed: bool,
    /// The settled writer, to attach.
    pub writer: Box<dyn SyncWriter>,
}

/// What the derived steps record for the report.
#[derive(Default)]
pub struct DerivedReport {
    /// The representations rebuilt instead of loaded, each with its reason.
    pub rebuilt: Vec<(RepKey, String)>,
    /// Bytes of the representation files read.
    pub bytes_read: u64,
    /// Rows the end-of-replay settles read.
    pub settle_rows: u64,
    /// Time spent loading the files (measurement).
    pub load_nanos: u64,
    /// Time spent in the settles (measurement).
    pub settle_nanos: u64,
}

/// Nanoseconds since `start` (measurement only).
#[allow(clippy::disallowed_methods)] // measurement only (Phase 10 spec, "Clock seam")
fn now() -> std::time::Instant {
    std::time::Instant::now()
}

fn nanos(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Recovery step 2 for derived components: the shared states of every representation of the
/// catalog at the chosen manifest's `checkpoint_ts`, and a private writer for every kind 5
/// entry whose file passes its checks (unless `load_representations` is off). Kind 4 entries,
/// and entries whose load failed, are recorded in `report.rebuilt` with the reason (P3: a
/// failed load never fails the open).
pub fn load(
    plan: &RecoveryPlan,
    opts: &LoadOptions,
    vfs: &dyn Vfs,
    report: &mut DerivedReport,
) -> (RepStates, BTreeMap<RepKey, LoadedRep>) {
    let catalog = plan.history.meta_at(plan.manifest.checkpoint_ts);
    let mut states = RepStates::default();
    for (&i, (def, _)) in catalog.bitmap_indexes() {
        states.indexes.insert(i, {
            let table = &catalog.tables[&def.table].def;
            Arc::new(IndexShared::of(def.clone(), table))
        });
    }
    let started = now();
    let mut loaded = BTreeMap::new();
    for (&key, state) in &plan.manifest.derived {
        let entry = match state {
            DerivedState::RebuildRequired => {
                report.rebuilt.push((key, "rebuild-required".to_owned()));
                continue;
            }
            DerivedState::Persisted(_) if !opts.load => {
                report.rebuilt.push((
                    key,
                    "rebuild-required (load_representations off)".to_owned(),
                ));
                continue;
            }
            DerivedState::Persisted(e) => *e,
        };
        match load_one(
            &catalog,
            &states,
            opts,
            vfs,
            plan.names(),
            key,
            entry.file,
            entry.replay_from,
        ) {
            Ok(rep) => {
                report.bytes_read += entry.file.len;
                loaded.insert(key, rep);
            }
            // Phase 14 invariant P3: a file that fails its checks, or cannot be read, makes the
            // representation rebuild (decided by agent judgment, delegated 2026-11-02: I/O
            // errors too, as item 4's `from_file` documents). An I/O error (a missing file is
            // S1/X1, a check) has its own reason (code review of item 6, L2): it is not a
            // content failure, and criterion 5's crash tests tell them apart. It still
            // rebuilds rather than failing the open (decided by agent judgment, delegated
            // 2026-11-02): unlike a table file, a representation file is derived and its
            // rebuild reads only the tables, as for the settle's read errors.
            Err(e) => report.rebuilt.push((key, load_reason(&e))),
        }
    }
    report.load_nanos = nanos(started);
    (states, loaded)
}

/// The `derived_rebuilt` reason of a failed load: `"file read error: …"` for an I/O error,
/// `"file check: …"` for everything else (a decode rule, `Unsupported`; a missing file is
/// S1/X1, checked against the directory listing; code review of item 6, L2).
fn load_reason(e: &nexdb_core::Error) -> String {
    match e {
        nexdb_core::Error::Io { .. } => format!("file read error: {e}"),
        _ => format!("file check: {e}"),
    }
}

/// Loads one kind 5 entry's file into a private writer (recovery step 2).
///
/// A file that does not match the engine's configuration fails its checks and rebuilds: an
/// index file with more distinct values than `max_index_codes` allows (X6, the code limit).
///
/// Not under `catch_unwind` (code review of item 6, L3; decided by agent judgment, delegated
/// 2026-11-02): like [`LoadedIndexWriter::settle`] in [`end_replay`], a panic here fails the open
/// instead of rebuilding the representation. The loaders and the settle return every decode-rule
/// violation, read error and code-limit error as an `Err` (P3), so a panic is an engine bug, which
/// an open should surface; only the replay apply runs under `catch_unwind`, as Phase 11's apply
/// discipline requires.
#[allow(clippy::too_many_arguments)]
fn load_one(
    catalog: &DurableMeta,
    states: &RepStates,
    opts: &LoadOptions,
    vfs: &dyn Vfs,
    names: &[String],
    key: RepKey,
    file: FileRef,
    replay_from: Timestamp,
) -> Result<LoadedRep> {
    match key {
        RepKey::Index(i) => {
            let (def, _) = &catalog.indexes[&i];
            let table = &catalog.tables[&def.table].def;
            let expect = IndexFileExpect {
                def: def.clone(),
                data_types: def
                    .columns()
                    .iter()
                    .map(|c| table.columns[c.index()].data_type)
                    .collect(),
                column_slots: u32::try_from(table.columns.len()).unwrap_or(u32::MAX),
                replay_from,
                max_codes: opts.max_codes,
            };
            let (writer, header) = LoadedIndexWriter::from_file(
                states.indexes[&i].clone(),
                states.index_stats.clone(),
                vfs,
                names,
                &file,
                &expect,
            )?;
            Ok(LoadedRep {
                table: def.table,
                replay_from,
                next_sequence: header.next_sequence,
                replayed: false,
                writer: Writer::Index(Box::new(writer)),
            })
        }
    }
}

/// The lowest `replay_from` of the loaded writers over `table`
/// (`ReplayTarget::derived_replay_from`).
pub fn derived_replay_from(
    loaded: &BTreeMap<RepKey, LoadedRep>,
    table: TableId,
) -> Option<Timestamp> {
    loaded
        .values()
        .filter(|l| l.table == table)
        .map(|l| l.replay_from)
        .min()
}

/// The [`RepId`] of a manifest key.
pub fn rep_id(key: RepKey) -> RepId {
    let RepKey::Index(i) = key;
    RepId::Index(i)
}

/// Recovery step 3 for derived components: gives `record` to every loaded writer of a table it
/// mutates whose own `replay_from` is below the record (per-writer filter: two components on
/// one table at different points each skip what their file holds), each under `catch_unwind`
/// (Phase 11's apply discipline); a panic drops that writer (reason "replay panic"), and so
/// does an index's code-limit error (reason "replay error", code review of item 6, L3). The
/// `inject_rep_panic` hook fires for a writer at a replayed timestamp. Phase 22: `images` are the
/// record's resolved patch after-images (all `None` for a record the tables do not replay); a
/// writer that needs an image it does not get fails the record ("patch in derived replay")
/// and is rebuilt.
pub fn apply(
    loaded: &mut BTreeMap<RepKey, LoadedRep>,
    record: &CommitRecord,
    images: &[Option<nexdb_core::Row>],
    inject: Option<(RepId, Timestamp)>,
    report: &mut DerivedReport,
) {
    let ts = record.commit_ts;
    let mut failed = Vec::new();
    for (key, l) in loaded.iter_mut() {
        if l.replay_from >= ts || !record.mutations.iter().any(|m| m.table == l.table) {
            continue;
        }
        let injected = inject == Some((rep_id(*key), ts));
        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_injection(injected, || match &mut l.writer {
                Writer::Index(w) => w.apply_replay_commit(record, images),
            })
        }));
        match applied {
            Ok(Ok(())) => l.replayed = true,
            // The index code limit (code review of item 6, L3): an error, not a panic.
            Ok(Err(e)) => failed.push((*key, format!("replay error (record at {ts}): {e}"))),
            Err(_) => failed.push((*key, format!("replay panic (record at {ts})"))),
        }
    }
    for (key, reason) in failed {
        loaded.remove(&key);
        report.rebuilt.push((key, reason));
    }
}

/// Recovery step 4 for derived components (after the authorities ended replay at
/// `meta.visible_ts`): each loaded writer whose file names a `next_sequence` above the recovered
/// table's is dropped (X8 after replay: reason "file check"); each index settles its
/// loaded D against its table's authority (a read error or the code limit: reason "settle read
/// error"). Returns the survivors.
pub fn end_replay<R: RowSource + ?Sized>(
    loaded: BTreeMap<RepKey, LoadedRep>,
    meta: &DurableMeta,
    authority: &dyn Fn(TableId) -> std::sync::Arc<R>,
    opts: &LoadOptions,
    report: &mut DerivedReport,
) -> Vec<Ready> {
    let visible_ts = meta.visible_ts;
    let mut ready = Vec::new();
    for (key, l) in loaded {
        let recovered = meta.tables.get(&l.table).map_or(0, |t| t.next_sequence);
        if l.next_sequence > recovered {
            report.rebuilt.push((
                key,
                format!(
                    "file check: X8: the file's next_sequence {} is above the recovered \
                     table's {recovered}",
                    l.next_sequence
                ),
            ));
            continue;
        }
        let writer: Box<dyn SyncWriter> = match l.writer {
            Writer::Index(w) => {
                let started = now();
                let settled = (*w).settle(
                    &*authority(l.table),
                    visible_ts,
                    opts.work_batch,
                    SettlePath::Auto,
                );
                report.settle_nanos += nanos(started);
                match settled {
                    Ok((w, s)) => {
                        report.settle_rows += s.rows;
                        Box::new(w) as Box<dyn SyncWriter>
                    }
                    Err(e) => {
                        report
                            .rebuilt
                            .push((key, format!("settle read error: {e}")));
                        continue;
                    }
                }
            }
        };
        ready.push(Ready {
            key,
            table: l.table,
            replay_from: l.replay_from,
            replayed: l.replayed,
            writer,
        });
    }
    ready
}

/// Records "created in the tail" for every representation of the recovered catalog that the
/// chosen manifest has no entry for, and sorts the rebuilt list by key.
pub fn finish_report(plan: &RecoveryPlan, meta: &DurableMeta, report: &mut DerivedReport) {
    let keys = meta.bitmap_indexes().map(|(&i, _)| RepKey::Index(i));
    for key in keys {
        if !plan.manifest.derived.contains_key(&key) {
            report.rebuilt.push((key, "created in the tail".to_owned()));
        }
    }
    report.rebuilt.sort_by_key(|(k, _)| *k);
}
