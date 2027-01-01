//! Test support: the [`FixtureBuilder`] that
//! writes format 2 databases with chosen components at chosen replay points, WAL segment
//! writers, the byte patchers of the format check's tests, the model state of a
//! record list, the decoded state of a manifest (content equality), and the full-state writer
//! path with `MirroredDurable`.
//! Not used by the database itself.

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{Error, Result, RowChunk, TableId, Timestamp};

use crate::codec::{Writer, encode_record};
use crate::components::{TableFileHeader, TableFileWriter, write_system_file};
use crate::files::{
    FILE_ID_LEASE, FileId, FileRef, HEADER_LEN, SMALL_FOOTER_LEN, SmallFooter, corrupted,
    encode_header, file_name,
};
use crate::history::CatalogHistory;
use crate::manifest::{
    DerivedEntry, DerivedState, FullStateEntry, ManifestV2, RepKey, SystemEntry, TableComponent,
    manifest_name,
};
use crate::record::Record;
use crate::recovery::{FullStateTarget, plan};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::{SEGMENT_FORMAT, SegmentHeader, segment_name};

mod full_state;
mod mem_vfs;

pub use full_state::{
    ComponentFileWriters, FullRecovery, FullStateFiles, MirroredDurable, STATE_CHUNK_ROWS,
    StateSource, recover_full_state,
};
pub use mem_vfs::LoomVfs;

/// The state after applying the records with `commit_ts ≤ ts` of `records` (dense from 1),
/// each validated with every rule ([`DurableState::validate_and_apply`]).
///
/// # Errors
///
/// `InvalidRecord` naming the first record that fails.
pub fn model_at(records: &[Record], ts: Timestamp) -> Result<DurableState> {
    let mut state = DurableState::default();
    for r in records.iter().take_while(|r| r.commit_ts() <= ts) {
        state
            .validate_and_apply(r)
            .map_err(|reason| Error::InvalidRecord {
                reason: format!("{}: {reason}", r.describe()),
            })?;
    }
    Ok(state)
}

/// File name of the P0 checkpoint at `ts` (`checkpoint-<ts:020>.ckpt`): such a name above
/// timestamp 0 holds data for [`crate::checkpoint::holds_data`] (the database never
/// writes one).
pub fn checkpoint_name(ts: Timestamp) -> String {
    format!("checkpoint-{:020}.ckpt", ts.get())
}

/// Sets the format byte (byte 7) of a format 10 manifest file to `format`, leaving every other
/// byte (a byte patcher: a format byte 1 to 9 or above 10 is refused on the magic
/// alone, CRC or not; 0 only with a valid CRC over the whole file, [`seal_manifest_crc`]).
///
/// # Panics
///
/// If `data` is not a format 10 manifest.
pub fn rewrite_manifest_format(data: &mut [u8], format: u8) {
    assert_eq!(
        data[..8],
        crate::manifest::MANIFEST_V10_MAGIC,
        "this binary writes format 10"
    );
    data[7] = format;
}

/// Rewrites a format 10 manifest header into a pre-rename `NXMAN\0\0` header with format byte
/// `format` (docs/internals/storage-and-wal.md legacy refusal tests).
///
/// # Panics
///
/// If `data` is not a format 10 manifest.
pub fn rewrite_manifest_legacy_nx(data: &mut [u8], format: u8) {
    assert_eq!(
        data[..8],
        crate::manifest::MANIFEST_V10_MAGIC,
        "this binary writes format 10"
    );
    data[..7].copy_from_slice(b"NXMAN\0\0");
    data[7] = format;
}

/// Recomputes the CRC over the whole file but its last four bytes into those bytes: the
/// trailer manifest formats 0 to 8 ended in (a manifest whose byte 7 is 0 is
/// `UnsupportedFormat` only with this CRC valid, else a torn file).
///
/// # Panics
///
/// If `data` is shorter than four bytes.
pub fn seal_manifest_crc(data: &mut [u8]) {
    let at = data.len() - 4;
    let crc = crate::crc32c(&data[..at]);
    data[at..].copy_from_slice(&crc.to_le_bytes());
}

/// Sets the format byte (byte 7) of a WAL segment's header to `format` and recomputes the
/// 28-byte header's CRC (a byte patcher for the format check's tests).
///
/// # Panics
///
/// If `data` is shorter than a header.
pub fn patch_segment_format(data: &mut [u8], format: u8) {
    data[7] = format;
    let crc = crate::crc32c(&data[..24]);
    data[24..crate::wal::HEADER_LEN].copy_from_slice(&crc.to_le_bytes());
}

/// Rewrites a WAL segment's header to the pre-rename `NXWAL\0\0` magic with format byte
/// `format` and recomputes the 28-byte header CRC (docs/internals/storage-and-wal.md legacy refusal tests).
///
/// # Panics
///
/// If `data` is shorter than a header.
pub fn patch_segment_legacy_nx(data: &mut [u8], format: u8) {
    data[..7].copy_from_slice(b"NXWAL\0\0");
    patch_segment_format(data, format);
}

/// Sets the payload format byte (the payload's first byte) of frame `frame` of a current WAL
/// segment, or of every frame with `None`, to `format` and recomputes the frame CRCs. Frames
/// are walked from the header to the first zero length or the end.
///
/// # Panics
///
/// If `data` has no valid current header, or `frame` is not one of its frames.
pub fn patch_payload_format(data: &mut [u8], frame: Option<usize>, format: u8) {
    let header = SegmentHeader::parse(data).expect("a valid header");
    assert_eq!(header.format, SEGMENT_FORMAT, "a current segment");
    let mut pos = crate::wal::HEADER_LEN;
    let mut i = 0;
    let mut patched = false;
    while let Some(len) = data.get(pos..pos + 4) {
        let len = u32::from_le_bytes(len.try_into().expect("4 bytes")) as usize;
        let end = pos + 16 + len;
        if len == 0 || end > data.len() {
            break;
        }
        if frame.is_none_or(|f| f == i) {
            let synced = u64::from_le_bytes(data[pos + 8..pos + 16].try_into().expect("8 bytes"));
            let mut payload = data[pos + 16..end].to_vec();
            payload[0] = format;
            data[pos..end].copy_from_slice(&header.frame(&payload, Timestamp::new(synced)));
            patched = true;
        }
        pos = end;
        i += 1;
    }
    assert!(patched, "frame {frame:?} of {i}");
}

/// Appends `edit` as frame `seq` to the format 10 manifest `name` (its salt read from the
/// snapshot frame), synced: what installs write, for the recovery tests.
///
/// # Errors
///
/// I/O errors; `InvalidRecord` if `name` is not a format 10 manifest or the edit is too large.
pub fn append_manifest_edit(
    vfs: &dyn Vfs,
    name: &str,
    seq: u64,
    edit: &crate::manifest::ManifestEdit,
) -> Result<()> {
    let data = vfs.open(name)?.read_all()?;
    let bad = |reason: String| rizzdb_core::Error::InvalidRecord { reason };
    if data.get(..8) != Some(crate::manifest::MANIFEST_V10_MAGIC.as_slice()) {
        return Err(bad(format!("{name} is not a format 10 manifest")));
    }
    let salt = u64::from_le_bytes(data[8..16].try_into().expect("8 bytes"));
    let frame = crate::manifest::edit_frame(salt, seq, edit).map_err(|e| bad(e.to_string()))?;
    let mut file = vfs.open(name)?;
    file.append(&frame)?;
    file.sync()
}

/// Writes one WAL segment named after its first record holding `records` (dense), frames with
/// `synced_through = commit_ts − 1`, synced; with `cut > 0` the last `cut` bytes are left out
/// (a torn tail). `previous_salt` is avoided. Returns the name and the salt.
///
/// # Errors
///
/// I/O errors; `InvalidRecord` for an empty record list.
pub fn write_segment(
    vfs: &dyn Vfs,
    records: &[Record],
    cut: usize,
    previous_salt: Option<u64>,
) -> Result<(String, u64)> {
    let first = records.first().ok_or_else(|| Error::InvalidRecord {
        reason: "a segment needs a record".to_owned(),
    })?;
    let first_ts = first.commit_ts();
    let mut salt = vfs.random_u64();
    while Some(salt) == previous_salt {
        salt = vfs.random_u64();
    }
    let header = SegmentHeader::new(first_ts, salt);
    let mut bytes = header.encode();
    for r in records {
        // As a writer that synced every frame.
        let synced = Timestamp::new(r.commit_ts().get() - 1);
        bytes.extend_from_slice(&header.frame(&encode_record(r), synced));
    }
    bytes.truncate(bytes.len().saturating_sub(cut));
    let name = segment_name(first_ts);
    let mut file = vfs.create(&name)?;
    file.append(&bytes)?;
    file.sync()?;
    vfs.sync_dir()?;
    Ok((name, header.salt))
}

/// Writes `records` as segments of at most `per_segment` records each ([`write_segment`]), the
/// last one cut by `cut` bytes. Returns the segment names.
///
/// # Errors
///
/// I/O errors.
pub fn write_wal(
    vfs: &dyn Vfs,
    records: &[Record],
    per_segment: usize,
    cut: usize,
) -> Result<Vec<String>> {
    let chunks: Vec<&[Record]> = records.chunks(per_segment.max(1)).collect();
    let mut names = Vec::new();
    let mut salt = None;
    for (i, chunk) in chunks.iter().enumerate() {
        let cut = if i + 1 == chunks.len() { cut } else { 0 };
        let (name, s) = write_segment(vfs, chunk, cut, salt)?;
        salt = Some(s);
        names.push(name);
    }
    Ok(names)
}

/// The newest valid manifest of `vfs` and the state its components hold (for content
/// equality checks): the catalog and counters at `checkpoint_ts`,
/// every table's rows read from its file (a carried table's file holds its state at its raised
/// `replay_from`).
///
/// # Errors
///
/// The errors of [`crate::recovery::plan`] and of loading the component files.
pub fn manifest_state(vfs: &Arc<dyn Vfs>) -> Result<(ManifestV2, DurableState)> {
    let mut p = plan(vfs)?;
    let manifest = p.manifest.clone();
    let target = FullStateTarget::open(&mut p, vfs.as_ref())?;
    Ok((manifest, target.into_loaded()))
}

/// [`manifest_state`] for a manifest that may name LSM entries: their tables are
/// loaded without rows (catalog entry and counters only); the caller reads their runs.
///
/// # Errors
///
/// As [`manifest_state`], except `Unsupported` for LSM entries.
pub fn manifest_state_without_lsm_rows(vfs: &Arc<dyn Vfs>) -> Result<(ManifestV2, DurableState)> {
    let mut p = plan(vfs)?;
    let manifest = p.manifest.clone();
    let target = FullStateTarget::open_with(&mut p, vfs.as_ref(), true)?;
    Ok((manifest, target.into_loaded()))
}

/// Writes the file of a persisted derived entry for a [`FixtureBuilder`]: file `id`
/// of kind [`RepKey::file_kind`] for representation `key`, from `state`, the model at the
/// entry's `written_at` (`state.visible_ts`), which holds the representation's definition and
/// its table's rows. The file is synced; the builder syncs the directory. The real encoders
/// (segment and index files) live above `rizzdb-log`, which passes them in; the default is
/// [`write_placeholder_derived_file`].
pub type DerivedFileFn =
    dyn Fn(&dyn Vfs, FileId, RepKey, &DurableState) -> Result<FileRef> + Send + Sync;

/// The derived file writer of a [`FixtureBuilder`].
#[derive(Clone)]
struct DerivedFiles(Arc<DerivedFileFn>);

impl std::fmt::Debug for DerivedFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DerivedFiles(..)")
    }
}

/// A placeholder derived file (fixtures that exercise `rizzdb-log` only, which never decodes
/// derived files): the 16-byte header of the key's kind, a body of `written_at` and the
/// representation id, and a 32-byte footer whose last four bytes are the CRC of the first 28
/// (the `FileRef::footer_crc`): a [`crate::files::SmallFooter`] of an index file. Synced.
///
/// # Errors
///
/// I/O errors.
pub fn write_placeholder_derived_file(
    vfs: &dyn Vfs,
    id: FileId,
    key: RepKey,
    state: &DurableState,
) -> Result<FileRef> {
    let kind = key.file_kind();
    let mut body = Writer::new();
    body.u64(state.visible_ts.get());
    let RepKey::Index(index) = key;
    body.u32(index.get());
    let body = body.into_bytes();
    let header = encode_header(kind, id);
    let footer: [u8; SMALL_FOOTER_LEN] = SmallFooter {
        body_len: body.len() as u64,
        count: 0,
        body_crc: crate::crc32c_append(crate::crc32c(&header), &body),
    }
    .encode();
    let mut file = vfs.create(&file_name(id, kind))?;
    file.append(&header)?;
    file.append(&body)?;
    file.append(&footer)?;
    file.sync()?;
    Ok(FileRef {
        id,
        len: (HEADER_LEN + body.len() + SMALL_FOOTER_LEN) as u64,
        footer_crc: u32::from_le_bytes(footer[28..32].try_into().expect("4 bytes")),
    })
}

/// Writes format 2 databases whose components sit at chosen replay points, with their files
/// and WAL segments from a record list (review 13a-9): the recovery matrix's fixtures.
///
/// `records[i]` must have `commit_ts == i + 1`. The system component is at `system_at`; every
/// table created at or before it is at `system_at` unless set otherwise
/// ([`FixtureBuilder::table_at`], [`FixtureBuilder::table_carried`]); its file holds the
/// table's rows at `written_at` and its entry the `next_sequence` at `replay_from`. Every
/// bitmap index of the catalog at `system_at` is `rebuild-required` (kind 4) unless
/// persisted ([`FixtureBuilder::derived_at`], [`FixtureBuilder::derived_carried`]):
/// then its entry is kind 5 at `replay_from` with a file written from the model at
/// `written_at` by [`FixtureBuilder::derived_files`]' writer. The WAL holds the records from
/// `min_replay_from + 1` (persisted derived entries included, or
/// [`FixtureBuilder::wal_from`]) to the end (or [`FixtureBuilder::wal_through`]). Records
/// beyond every component's point are written as they are, valid or not (bad-record
/// fixtures).
#[derive(Clone, Debug)]
pub struct FixtureBuilder {
    records: Vec<Record>,
    system_at: u64,
    /// `table → (written_at, replay_from)`.
    tables: BTreeMap<TableId, (u64, u64)>,
    /// Persisted derived entries: `key → (written_at, replay_from)`.
    derived: BTreeMap<RepKey, (u64, u64)>,
    derived_files: DerivedFiles,
    wal_from: Option<u64>,
    wal_through: Option<u64>,
    per_segment: usize,
    cut: usize,
    manifest_n: u64,
}

impl FixtureBuilder {
    /// A fixture of `records` with the system component at 0 and 4 records per segment.
    pub fn new(records: Vec<Record>) -> Self {
        Self {
            records,
            system_at: 0,
            tables: BTreeMap::new(),
            derived: BTreeMap::new(),
            derived_files: DerivedFiles(Arc::new(write_placeholder_derived_file)),
            wal_from: None,
            wal_through: None,
            per_segment: 4,
            cut: 0,
            manifest_n: 1,
        }
    }

    /// The system component's `replay_from` (the manifest's `checkpoint_ts`).
    #[must_use]
    pub fn system_at(mut self, ts: u64) -> Self {
        self.system_at = ts;
        self
    }

    /// `table`'s component at `replay_from`, its file written there.
    #[must_use]
    pub fn table_at(mut self, table: TableId, replay_from: u64) -> Self {
        self.tables.insert(table, (replay_from, replay_from));
        self
    }

    /// `table`'s component carried forward: its file written at `written_at`, its entry
    /// raised to `replay_from` (no mutation of the table may lie in between).
    #[must_use]
    pub fn table_carried(mut self, table: TableId, written_at: u64, replay_from: u64) -> Self {
        self.tables.insert(table, (written_at, replay_from));
        self
    }

    /// Representation `key` persisted (kind 5) at `replay_from`, its file written there.
    #[must_use]
    pub fn derived_at(mut self, key: RepKey, replay_from: u64) -> Self {
        self.derived.insert(key, (replay_from, replay_from));
        self
    }

    /// Representation `key` persisted with its entry raised: its file written at
    /// `written_at`, its entry at `replay_from` (no mutation of its table may lie in between;
    /// corresponds to a `Raise` edit).
    #[must_use]
    pub fn derived_carried(mut self, key: RepKey, written_at: u64, replay_from: u64) -> Self {
        self.derived.insert(key, (written_at, replay_from));
        self
    }

    /// The writer of persisted derived files (default [`write_placeholder_derived_file`]).
    #[must_use]
    pub fn derived_files(mut self, writer: Arc<DerivedFileFn>) -> Self {
        self.derived_files = DerivedFiles(writer);
        self
    }

    /// The first record written to the WAL (default `min_replay_from + 1`).
    #[must_use]
    pub fn wal_from(mut self, ts: u64) -> Self {
        self.wal_from = Some(ts);
        self
    }

    /// The last record written to the WAL (default: the last record).
    #[must_use]
    pub fn wal_through(mut self, ts: u64) -> Self {
        self.wal_through = Some(ts);
        self
    }

    /// Records per WAL segment.
    #[must_use]
    pub fn records_per_segment(mut self, n: usize) -> Self {
        self.per_segment = n.max(1);
        self
    }

    /// Cuts the last `bytes` bytes of the last segment (a torn tail).
    #[must_use]
    pub fn torn_tail(mut self, bytes: usize) -> Self {
        self.cut = bytes;
        self
    }

    /// The manifest number (default 1).
    #[must_use]
    pub fn manifest_number(mut self, n: u64) -> Self {
        self.manifest_n = n;
        self
    }

    /// Writes the fixture into the empty `vfs`, everything synced; returns its manifest.
    ///
    /// # Errors
    ///
    /// `InvalidRecord` for records that are not dense from 1, a record up to a component's
    /// point that fails validation, a table point before its creation, or a carried table
    /// mutated between its two points; a derived point before its representation's creation,
    /// above `system_at`, with `written_at > replay_from`, or with its table mutated in between;
    /// the derived file writer's and I/O errors.
    pub fn write(&self, vfs: &dyn Vfs) -> Result<ManifestV2> {
        let invalid = |reason: String| Error::InvalidRecord { reason };
        if let Some((i, r)) = self
            .records
            .iter()
            .enumerate()
            .find(|(i, r)| r.commit_ts().get() != *i as u64 + 1)
        {
            return Err(invalid(format!("record {i} at {}", r.commit_ts())));
        }
        let ts = Timestamp::new;
        let system = model_at(&self.records, ts(self.system_at))?;
        let mut points: BTreeMap<TableId, (u64, u64)> = system
            .tables
            .keys()
            .map(|t| (*t, (self.system_at, self.system_at)))
            .collect();
        points.extend(self.tables.iter().map(|(t, p)| (*t, *p)));
        let mut models: BTreeMap<u64, DurableState> = BTreeMap::new();
        for &(w, r) in points.values().chain(self.derived.values()) {
            for at in [w, r] {
                if let std::collections::btree_map::Entry::Vacant(e) = models.entry(at) {
                    e.insert(model_at(&self.records, ts(at))?);
                }
            }
        }

        let mut history = CatalogHistory::default();
        for r in &self.records {
            if let Record::Catalog(c) = r
                && c.commit_ts <= ts(self.system_at)
            {
                history.push(c).map_err(|e| invalid(e.to_string()))?;
            }
        }
        let mut next_id = 1u64;
        let mut allocate = || {
            let id = FileId(next_id);
            next_id += 1;
            id
        };
        let system_file = write_system_file(
            vfs,
            allocate(),
            ts(self.system_at),
            system.next_txn_id,
            &history,
        )?;

        let mut tables = BTreeMap::new();
        for (&table, &(written_at, replay_from)) in &points {
            let written = &models[&written_at];
            let raised = &models[&replay_from];
            let Some(at_write) = written.tables.get(&table) else {
                return Err(invalid(format!(
                    "table {table} does not exist at {written_at}"
                )));
            };
            let at_replay = &raised.tables[&table];
            if at_write.rows != at_replay.rows || at_write.next_sequence != at_replay.next_sequence
            {
                return Err(invalid(format!(
                    "table {table} changes between {written_at} and {replay_from}"
                )));
            }
            let id = allocate();
            let mut writer = TableFileWriter::new(
                vfs,
                id,
                TableFileHeader {
                    table,
                    created_at: at_write.created_at,
                    written_at: ts(written_at),
                    next_sequence: at_write.next_sequence,
                },
            )?;
            let chunk = RowChunk {
                rows: at_write
                    .rows
                    .iter()
                    .map(|(id, (t, row))| (*id, *t, row.clone()))
                    .collect(),
                resume_after: None,
            };
            writer.push_chunk(&chunk)?;
            let file = writer.finish()?;
            let entry = FullStateEntry {
                table,
                replay_from: ts(replay_from),
                next_sequence: at_replay.next_sequence,
                file: Some(file),
            };
            tables.insert(table, TableComponent::FullState(entry));
        }

        let catalog = history.meta_at(ts(self.system_at));
        let mut derived: BTreeMap<RepKey, DerivedState> = catalog
            .bitmap_indexes()
            .map(|(&id, _)| RepKey::Index(id))
            .map(|k| (k, DerivedState::RebuildRequired))
            .collect();
        for (&key, &(written_at, replay_from)) in &self.derived {
            if written_at > replay_from || replay_from > self.system_at {
                return Err(invalid(format!(
                    "{key:?}: written at {written_at}, replay_from {replay_from}, system at {}",
                    self.system_at
                )));
            }
            let written = &models[&written_at];
            let RepKey::Index(index) = key;
            let table = written
                .indexes
                .get(&index)
                .map(|(d, _)| d.table)
                .ok_or_else(|| invalid(format!("{key:?} does not exist at {written_at}")))?;
            let at_replay = &models[&replay_from].tables[&table];
            let at_write = &written.tables[&table];
            if at_write.rows != at_replay.rows || at_write.next_sequence != at_replay.next_sequence
            {
                return Err(invalid(format!(
                    "{key:?}: table {table} changes between {written_at} and {replay_from}"
                )));
            }
            let file = (self.derived_files.0)(vfs, allocate(), key, written)?;
            derived.insert(
                key,
                DerivedState::Persisted(DerivedEntry {
                    replay_from: ts(replay_from),
                    file,
                }),
            );
        }
        vfs.sync_dir()?;
        let manifest = ManifestV2 {
            n: self.manifest_n,
            checkpoint_ts: ts(self.system_at),
            next_file_id: FileId(1 + FILE_ID_LEASE),
            system: SystemEntry {
                replay_from: ts(self.system_at),
                file: Some(system_file),
            },
            tables,
            derived,
            index_segments: BTreeMap::new(),
            blobs: BTreeMap::new(),
        };
        let name = manifest_name(manifest.n);
        let bytes = manifest
            .encode(vfs.random_u64())
            .map_err(|rule| corrupted(&name, rule))?;
        let mut file = vfs.create(&name)?;
        file.append(&bytes)?;
        file.sync()?;
        vfs.sync_dir()?;

        let from = self
            .wal_from
            .unwrap_or_else(|| manifest.min_replay_from().get() + 1)
            .max(1);
        let through = self.wal_through.unwrap_or(self.records.len() as u64);
        let wal: Vec<Record> = self
            .records
            .iter()
            .filter(|r| (from..=through).contains(&r.commit_ts().get()))
            .cloned()
            .collect();
        if wal.is_empty() && self.wal_through.is_none() {
            crate::wal::write_empty_segment(vfs, ts(from))?;
        } else {
            write_wal(vfs, &wal, self.per_segment, self.cut)?;
        }
        Ok(manifest)
    }
}
