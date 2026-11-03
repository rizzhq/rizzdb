//! Checkpoint and manifest files, the checkpointer and bootstrap (ADR 0002, 0012).

use std::sync::Arc;

use std::ops::Bound;

use nexdb_core::{Error, Result, RowChunk, RowId, TableId, Timestamp};

use crate::codec::{
    Reader, Writer, put_index_def, put_projection_def, put_row, put_row_id, put_table_def,
};
use crate::meta::DurableMeta;
use crate::probe::{Phase, PhaseProbe, mark};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::{list_segments, segment_holds_data};

/// Checkpoint file magic (last byte = format version).
pub const CHECKPOINT_MAGIC: [u8; 8] = *b"NXCKP\0\0\x01";
/// Manifest file magic (last byte = format version).
pub const MANIFEST_MAGIC: [u8; 8] = *b"NXMAN\0\0\x01";

/// File name of the checkpoint at `ts`.
pub fn checkpoint_name(ts: Timestamp) -> String {
    format!("checkpoint-{:020}.ckpt", ts.get())
}

/// The timestamp in a checkpoint file name.
pub fn parse_checkpoint_name(name: &str) -> Option<Timestamp> {
    parse_number(name.strip_prefix("checkpoint-")?.strip_suffix(".ckpt")?).map(Timestamp::new)
}

/// File name of manifest `n`.
pub fn manifest_name(n: u64) -> String {
    format!("MANIFEST-{n:020}")
}

/// The number in a manifest file name.
pub fn parse_manifest_name(name: &str) -> Option<u64> {
    parse_number(name.strip_prefix("MANIFEST-")?)
}

fn parse_number(digits: &str) -> Option<u64> {
    (digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// A decoded, checksum-verified manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// Manifest number.
    pub n: u64,
    /// Checkpoint file name.
    pub checkpoint: String,
    /// Checkpoint timestamp.
    pub checkpoint_ts: Timestamp,
    /// Checkpoint file length.
    pub checkpoint_len: u64,
    /// CRC32C of the checkpoint file.
    pub checkpoint_crc: u32,
}

impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        for b in MANIFEST_MAGIC {
            w.u8(b);
        }
        w.u64(self.n);
        w.str(&self.checkpoint);
        w.u64(self.checkpoint_ts.get());
        w.u64(self.checkpoint_len);
        w.u32(self.checkpoint_crc);
        let mut bytes = w.into_bytes();
        let crc = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    /// Decodes a manifest file; `None` if it is torn or invalid for `name`.
    pub fn decode(name: &str, data: &[u8]) -> Option<Self> {
        let (body, crc) = data.split_at_checked(data.len().checked_sub(4)?)?;
        if crc32c::crc32c(body).to_le_bytes() != crc {
            return None;
        }
        let mut r = Reader::new(body);
        if r.bytes(8).ok()? != MANIFEST_MAGIC {
            return None;
        }
        let m = Manifest {
            n: r.u64().ok()?,
            checkpoint: r.str().ok()?,
            checkpoint_ts: Timestamp::new(r.u64().ok()?),
            checkpoint_len: r.u64().ok()?,
            checkpoint_crc: r.u32().ok()?,
        };
        r.finish().ok()?;
        let consistent = parse_manifest_name(name) == Some(m.n)
            && parse_checkpoint_name(&m.checkpoint) == Some(m.checkpoint_ts);
        consistent.then_some(m)
    }
}

/// The valid manifest with the highest number, if any.
pub fn newest_valid_manifest(vfs: &dyn Vfs, names: &[String]) -> Result<Option<Manifest>> {
    let mut manifests: Vec<_> = names
        .iter()
        .filter_map(|n| parse_manifest_name(n).map(|k| (k, n)))
        .collect();
    manifests.sort();
    for (_, name) in manifests.into_iter().rev() {
        if let Some(m) = Manifest::decode(name, &vfs.open(name)?.read_all()?) {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

/// Loads and validates the checkpoint a manifest names.
pub fn load_checkpoint(vfs: &dyn Vfs, m: &Manifest) -> Result<DurableState> {
    let corrupted = |reason: String| Error::CheckpointCorrupted {
        file: m.checkpoint.clone(),
        reason,
    };
    if !vfs.list()?.contains(&m.checkpoint) {
        return Err(corrupted("checkpoint file missing".to_owned()));
    }
    let data = vfs.open(&m.checkpoint)?.read_all()?;
    if data.len() as u64 != m.checkpoint_len || crc32c::crc32c(&data) != m.checkpoint_crc {
        return Err(corrupted(
            "length or CRC does not match the manifest".to_owned(),
        ));
    }
    let mut r = Reader::new(&data);
    if r.bytes(8).map_err(corrupted)? != CHECKPOINT_MAGIC {
        return Err(corrupted("bad magic".to_owned()));
    }
    let state = DurableState::decode(&mut r).map_err(corrupted)?;
    r.finish().map_err(corrupted)?;
    if state.visible_ts != m.checkpoint_ts {
        return Err(corrupted(format!(
            "state at {}, manifest says {}",
            state.visible_ts, m.checkpoint_ts
        )));
    }
    Ok(state)
}

/// Rows for a checkpoint, read in bounded chunks (Phase 10 spec, "Checkpoints from a pinned
/// snapshot"): the engine reads them from a maintenance pin, recovery and tests from a
/// [`DurableState`].
pub trait CheckpointSource {
    /// Rows of `table` at the header's `visible_ts` after `after`, in `RowId` order.
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk>;
}

/// Rows per chunk when a [`DurableState`] is the source.
pub const STATE_CHUNK_ROWS: usize = 1024;

/// A [`DurableState`] as a checkpoint source, at most `max_rows` rows per chunk.
#[derive(Debug)]
pub struct StateSource<'a> {
    state: &'a DurableState,
    max_rows: usize,
}

impl<'a> StateSource<'a> {
    /// A source of `state` in chunks of [`STATE_CHUNK_ROWS`] rows.
    pub fn new(state: &'a DurableState) -> Self {
        Self::with_chunk_rows(state, STATE_CHUNK_ROWS)
    }

    /// A source of `state` in chunks of `max_rows` rows (at least 1).
    pub fn with_chunk_rows(state: &'a DurableState, max_rows: usize) -> Self {
        Self {
            state,
            max_rows: max_rows.max(1),
        }
    }
}

impl CheckpointSource for StateSource<'_> {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        let rows = &self
            .state
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?
            .rows;
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut chunk = RowChunk::default();
        for (id, (ts, row)) in rows.range((lower, Bound::Unbounded)) {
            if chunk.rows.len() == self.max_rows {
                chunk.resume_after = chunk.rows.last().map(|(id, _, _)| *id);
                break;
            }
            chunk.rows.push((*id, *ts, row.clone()));
        }
        Ok(chunk)
    }
}

impl CheckpointSource for DurableState {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        StateSource::new(self).next_chunk(table, after)
    }
}

/// Why encoding from a source failed.
enum SourceError {
    /// The source returned an error.
    Read(Error),
    /// The source broke the chunk contract.
    Contract(String),
}

/// Encodes a checkpoint file (magic, then the state) for `header` + `source`, byte-identical
/// to [`DurableState::encode`] of the same state. A table's rows go into their own buffer
/// while they are counted, because the count precedes the rows.
fn encode_checkpoint(
    header: &DurableMeta,
    source: &mut dyn CheckpointSource,
) -> std::result::Result<Vec<u8>, SourceError> {
    let mut w = Writer::new();
    for b in CHECKPOINT_MAGIC {
        w.u8(b);
    }
    w.u64(header.visible_ts.get());
    w.u64(header.catalog_version.get());
    w.u64(header.next_txn_id.get());
    w.len(header.tables.len());
    for (&id, t) in &header.tables {
        put_table_def(&mut w, &t.def);
        w.u64(t.created_at.get());
        w.u64(t.next_sequence);
        let mut rows = Writer::new();
        let mut count = 0usize;
        let mut after: Option<RowId> = None;
        loop {
            let chunk = source.next_chunk(id, after).map_err(SourceError::Read)?;
            let mut last = after;
            for (row_id, ts, row) in &chunk.rows {
                if last.is_some_and(|l| l >= *row_id) {
                    return Err(SourceError::Contract(format!(
                        "table {id}: {row_id:?} does not follow {last:?}"
                    )));
                }
                if *ts <= t.created_at || *ts > header.visible_ts {
                    return Err(SourceError::Contract(format!(
                        "table {id}: {row_id:?} commit_ts {ts} outside the table's lifetime"
                    )));
                }
                put_row_id(&mut rows, *row_id);
                rows.u64(ts.get());
                put_row(&mut rows, row);
                count += 1;
                last = Some(*row_id);
            }
            match chunk.resume_after {
                None => break,
                // The next chunk starts after every row of this one and strictly after the
                // previous resume point, so the scan terminates.
                Some(next) if last.is_none_or(|l| l <= next) && after.is_none_or(|a| a < next) => {
                    after = Some(next);
                }
                Some(next) => {
                    return Err(SourceError::Contract(format!(
                        "table {id}: resume point {next:?} after {after:?} does not advance"
                    )));
                }
            }
        }
        w.len(count);
        w.raw(&rows.into_bytes());
    }
    w.len(header.projections.len());
    for (def, created_at) in header.projections.values() {
        put_projection_def(&mut w, def);
        w.u64(created_at.get());
    }
    w.len(header.indexes.len());
    for (def, created_at) in header.indexes.values() {
        put_index_def(&mut w, def);
        w.u64(created_at.get());
    }
    Ok(w.into_bytes())
}

/// Writes checkpoints and manifests; the only component that deletes durable files.
pub struct Checkpointer {
    vfs: Arc<dyn Vfs>,
    probe: Option<PhaseProbe>,
    /// The manifest this checkpointer's state is based on.
    current: Option<Manifest>,
}

impl Checkpointer {
    /// A checkpointer whose current manifest is `current` (`None` before bootstrap).
    pub fn new(vfs: Arc<dyn Vfs>, current: Option<Manifest>, probe: Option<PhaseProbe>) -> Self {
        Self {
            vfs,
            probe,
            current,
        }
    }

    /// Replaces the phase probe (recovery reports its own phases while it checkpoints).
    pub fn set_probe(&mut self, probe: Option<PhaseProbe>) {
        self.probe = probe;
    }

    /// The current manifest.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.current.as_ref()
    }

    /// The timestamp of the current manifest's checkpoint.
    pub fn checkpoint_ts(&self) -> Option<Timestamp> {
        self.current.as_ref().map(|m| m.checkpoint_ts)
    }

    /// [`Checkpointer::write_from`] with `state` as both the header and the source.
    pub fn write(&mut self, state: &DurableState) -> Result<bool> {
        self.write_from(&state.meta(), &mut StateSource::new(state))
    }

    /// Steps 1–2 of ADR 0012 for the state `header` + `source`: writes the checkpoint at
    /// `header.visible_ts` and a manifest naming it. Returns `false` without doing anything if
    /// the current manifest already names a checkpoint at `header.visible_ts`. On success the
    /// caller runs [`Checkpointer::cleanup`].
    ///
    /// The file is byte-identical to [`DurableState::encode`] of the same state (format
    /// unchanged). Rows are read table by table in chunks; a source that breaks the chunk
    /// contract (rows not strictly ascending, a row `commit_ts` outside the table's lifetime,
    /// a resume point that does not advance) fails with `CheckpointCorrupted` before any file
    /// is written, so it never replaces a valid checkpoint.
    pub fn write_from(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
    ) -> Result<bool> {
        let ts = header.visible_ts;
        if self.checkpoint_ts() == Some(ts) {
            return Ok(false);
        }
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;

        mark(self.probe.as_ref(), Phase::CheckpointWrite);
        let name = checkpoint_name(ts);
        let bytes = encode_checkpoint(header, source).map_err(|e| match e {
            SourceError::Read(e) => e,
            SourceError::Contract(reason) => Error::CheckpointCorrupted {
                file: name.clone(),
                reason,
            },
        })?;
        let tmp = format!("{name}.tmp");
        if names.contains(&tmp) {
            vfs.remove(&tmp)?;
        }
        let mut file = vfs.create(&tmp)?;
        file.append(&bytes)?;
        file.sync()?;
        vfs.rename(&tmp, &name)?;
        vfs.sync_dir()?;

        mark(self.probe.as_ref(), Phase::ManifestWrite);
        let n = names
            .iter()
            .filter_map(|n| parse_manifest_name(n))
            .max()
            .unwrap_or(0)
            + 1;
        let manifest = Manifest {
            n,
            checkpoint: name,
            checkpoint_ts: ts,
            checkpoint_len: bytes.len() as u64,
            checkpoint_crc: crc32c::crc32c(&bytes),
        };
        let manifest_file = manifest_name(n);
        let mut file = vfs.create(&manifest_file)?;
        let durable = file
            .append(&manifest.encode())
            .and_then(|()| file.sync())
            .and_then(|()| vfs.sync_dir());
        if let Err(e) = durable {
            // A restart must not choose a manifest whose bytes may not be durable.
            let _ = vfs.remove(&manifest_file);
            let _ = vfs.sync_dir();
            return Err(e);
        }
        self.current = Some(manifest);
        Ok(true)
    }

    /// Step 3: deletes manifests and checkpoints older than the current manifest, temporary
    /// files, and WAL segments whose successor starts at or below `checkpoint_ts + 1`. Errors
    /// are ignored; cleanup repeats later.
    pub fn cleanup(&self) {
        let Some(current) = &self.current else { return };
        mark(self.probe.as_ref(), Phase::CheckpointCleanup);
        let _ = self.try_cleanup(current);
    }

    fn try_cleanup(&self, current: &Manifest) -> Result<()> {
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;
        let mut obsolete: Vec<&String> = names
            .iter()
            .filter(|n| {
                parse_manifest_name(n).is_some_and(|k| k < current.n)
                    || parse_checkpoint_name(n).is_some_and(|ts| ts < current.checkpoint_ts)
                    || n.ends_with(".tmp")
            })
            .collect();
        let segments = list_segments(vfs)?;
        let covered = segments
            .windows(2)
            .filter(|w| w[1].0 <= current.checkpoint_ts.next())
            .map(|w| &w[0].1);
        obsolete.extend(covered);
        for name in obsolete {
            vfs.remove(name)?;
        }
        vfs.sync_dir()
    }
}

/// Whether a directory without a valid manifest still holds data the protocol could have
/// acknowledged: a WAL segment with a valid frame or with an invalid header that is not a torn
/// empty segment (conservative, as in `read_wal`), or a checkpoint above timestamp 0 (which only
/// a completed bootstrap followed by a checkpoint can write).
pub fn holds_data(vfs: &dyn Vfs, names: &[String]) -> Result<bool> {
    if names
        .iter()
        .any(|n| parse_checkpoint_name(n).is_some_and(|ts| ts > Timestamp::ZERO))
    {
        return Ok(true);
    }
    for (_, segment) in list_segments(vfs)? {
        if segment_holds_data(&vfs.open(&segment)?.read_all()?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Bootstrap (ADR 0012): refuses a directory that holds a database, removes leftovers of an
/// interrupted bootstrap, and durably writes the empty checkpoint and `MANIFEST-1`.
pub fn bootstrap(vfs: Arc<dyn Vfs>, probe: Option<PhaseProbe>) -> Result<Checkpointer> {
    mark(probe.as_ref(), Phase::Create);
    let names = vfs.list()?;
    if newest_valid_manifest(vfs.as_ref(), &names)?.is_some() {
        return Err(Error::DatabaseExists);
    }
    if holds_data(vfs.as_ref(), &names)? {
        return Err(Error::DatabaseExists);
    }
    for name in &names {
        vfs.remove(name)?;
    }
    if !names.is_empty() {
        vfs.sync_dir()?;
    }
    // The bootstrap checkpoint is reported as `Create`, not as a regular checkpoint.
    let mut checkpointer = Checkpointer::new(vfs, None, None);
    checkpointer.write(&DurableState::default())?;
    checkpointer.set_probe(probe);
    Ok(checkpointer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimVfs;
    use crate::wal::{WalWriter, segment_name};

    fn state_at(ts: u64) -> DurableState {
        DurableState {
            visible_ts: Timestamp::new(ts),
            ..DurableState::default()
        }
    }

    #[test]
    fn manifest_round_trip_and_name_check() {
        let m = Manifest {
            n: 3,
            checkpoint: checkpoint_name(Timestamp::new(9)),
            checkpoint_ts: Timestamp::new(9),
            checkpoint_len: 10,
            checkpoint_crc: 7,
        };
        let bytes = m.encode();
        assert_eq!(Manifest::decode(&manifest_name(3), &bytes), Some(m));
        assert_eq!(Manifest::decode(&manifest_name(4), &bytes), None);
        for cut in 0..bytes.len() {
            assert_eq!(Manifest::decode(&manifest_name(3), &bytes[..cut]), None);
        }
    }

    #[test]
    fn bootstrap_then_checkpoints_and_cleanup() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared.clone(), None).unwrap();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(1), checkpoint_name(Timestamp::ZERO)]
        );
        assert!(matches!(
            bootstrap(shared.clone(), None),
            Err(Error::DatabaseExists)
        ));
        // Segments 1 and 5; a checkpoint at 4 covers segment 1.
        WalWriter::create(shared.clone(), Timestamp::new(1), 1 << 20, None).unwrap();
        WalWriter::create(shared.clone(), Timestamp::new(5), 1 << 20, None).unwrap();
        assert!(
            !c.write(&state_at(0)).unwrap(),
            "no-op at the same timestamp"
        );
        assert!(c.write(&state_at(4)).unwrap());
        c.cleanup();
        assert_eq!(
            vfs.list().unwrap(),
            vec![
                manifest_name(2),
                checkpoint_name(Timestamp::new(4)),
                segment_name(Timestamp::new(5))
            ]
        );
        let m = newest_valid_manifest(&vfs, &vfs.list().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(load_checkpoint(&vfs, &m).unwrap(), state_at(4));
        assert!(names_durable(&vfs));
    }

    fn names_durable(vfs: &SimVfs) -> bool {
        vfs.list()
            .unwrap()
            .iter()
            .all(|n| vfs.durable_content(n).is_some())
    }

    #[test]
    fn manifest_numbering_skips_leftovers_and_stale_tmp_is_replaced() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared.clone(), None).unwrap();
        vfs.create(&manifest_name(2))
            .unwrap()
            .append(b"torn")
            .unwrap();
        vfs.create(&format!("{}.tmp", checkpoint_name(Timestamp::new(3))))
            .unwrap();
        c.write(&state_at(3)).unwrap();
        assert_eq!(c.manifest().unwrap().n, 3);
        c.cleanup();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(3), checkpoint_name(Timestamp::new(3))]
        );
    }

    #[test]
    fn failed_manifest_sync_removes_the_manifest() {
        let vfs = SimVfs::new(2);
        let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
        vfs.fail_syncs_matching("MANIFEST-");
        assert!(c.write(&state_at(3)).is_err());
        assert!(!vfs.list().unwrap().contains(&manifest_name(2)));
        assert_eq!(c.manifest().unwrap().n, 1, "current manifest unchanged");
    }

    #[test]
    fn corrupt_checkpoint_is_detected() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared, None).unwrap();
        c.write(&state_at(2)).unwrap();
        let m = c.manifest().unwrap().clone();
        let mut data = vfs.durable_content(&m.checkpoint).unwrap();
        data[10] ^= 1;
        vfs.overwrite(&m.checkpoint, data);
        assert!(matches!(
            load_checkpoint(&vfs, &m),
            Err(Error::CheckpointCorrupted { .. })
        ));
    }

    #[test]
    fn checkpoint_state_must_match_manifest_timestamp() {
        let vfs = SimVfs::new(1);
        let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
        c.write(&state_at(2)).unwrap();
        let mut m = c.manifest().unwrap().clone();
        m.checkpoint_ts = Timestamp::new(3);
        assert!(
            matches!(load_checkpoint(&vfs, &m), Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("manifest says"))
        );
        m.checkpoint = checkpoint_name(Timestamp::new(9));
        assert!(
            matches!(load_checkpoint(&vfs, &m), Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("missing"))
        );
    }

    #[test]
    fn bootstrap_removes_leftovers() {
        let vfs = SimVfs::new(1);
        vfs.create(&checkpoint_name(Timestamp::ZERO)).unwrap();
        vfs.create(&segment_name(Timestamp::new(1)))
            .unwrap()
            .append(b"NXWAL")
            .unwrap();
        vfs.create(&manifest_name(1))
            .unwrap()
            .append(b"torn")
            .unwrap();
        bootstrap(Arc::new(vfs.clone()), None).unwrap();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(1), checkpoint_name(Timestamp::ZERO)]
        );
    }

    #[test]
    fn holds_data_uses_the_segment_salt() {
        use crate::record::{CatalogChange, CatalogRecord, Record};
        use crate::wal::{HEADER_LEN, SegmentHeader};
        use nexdb_core::{CatalogVersion, TableDef, TableId};

        let vfs = SimVfs::new(1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        w.append(&Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![],
                primary_key: nexdb_core::ColumnId::ZERO,
            }),
        }))
        .unwrap();
        let name = segment_name(Timestamp::new(1));
        assert!(holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        let data = vfs.durable_content(&name).unwrap();
        let header = SegmentHeader::parse(&data).unwrap();
        let mut resalted = SegmentHeader::new(header.first_commit_ts, !header.salt).encode();
        resalted.extend_from_slice(&data[HEADER_LEN..]);
        vfs.overwrite(&name, resalted);
        assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap());
    }

    mod write_from {
        use super::*;
        use crate::codec::strategies::{row, table_def};
        use crate::state::TableState;
        use nexdb_core::{
            CatalogVersion, ColumnId, IndexDef, IndexId, PartitionId, Row, TxnId, Value,
        };
        use proptest::prelude::*;

        fn id(seq: u64) -> RowId {
            RowId::new(PartitionId::ZERO, seq)
        }

        /// A state with arbitrary definitions and rows (not necessarily valid: the encoding
        /// does not validate), whose row timestamps lie in each table's lifetime.
        fn state() -> impl Strategy<Value = DurableState> {
            let rows = prop::collection::btree_map(any::<u64>(), (1u64..5, row()), 0..12);
            (
                prop::collection::vec((table_def(), rows, any::<u64>()), 0..4),
                0u64..3,
                any::<u64>(),
                any::<bool>(),
            )
                .prop_map(|(tables, extra, txn, index)| {
                    let mut s = DurableState {
                        visible_ts: Timestamp::new(10 + extra),
                        catalog_version: CatalogVersion::new(tables.len() as u64),
                        next_txn_id: TxnId::new(txn),
                        ..DurableState::default()
                    };
                    for (i, (mut def, rows, next_sequence)) in tables.into_iter().enumerate() {
                        let created = i as u64 + 1;
                        def.id = TableId::new(i as u32);
                        let mut t = TableState::new(def, Timestamp::new(created));
                        t.next_sequence = next_sequence;
                        for (seq, (age, row)) in rows {
                            t.rows.insert(id(seq), (Timestamp::new(created + age), row));
                        }
                        s.tables.insert(t.def.id, t);
                    }
                    if index && !s.tables.is_empty() {
                        let def = IndexDef {
                            id: IndexId::ZERO,
                            name: "i".to_owned(),
                            table: TableId::ZERO,
                            column: ColumnId::ZERO,
                        };
                        s.indexes.insert(IndexId::ZERO, (def, Timestamp::new(9)));
                    }
                    s
                })
        }

        fn reference(s: &DurableState) -> Vec<u8> {
            let mut w = Writer::new();
            for b in CHECKPOINT_MAGIC {
                w.u8(b);
            }
            s.encode(&mut w);
            w.into_bytes()
        }

        fn encoded(header: &DurableMeta, source: &mut dyn CheckpointSource) -> Vec<u8> {
            match encode_checkpoint(header, source) {
                Ok(bytes) => bytes,
                Err(SourceError::Read(e)) => panic!("{e}"),
                Err(SourceError::Contract(reason)) => panic!("{reason}"),
            }
        }

        proptest! {
            /// The chunked encoding equals the P0 encoding of the same state, for every chunk
            /// size (Phase 10 exit criterion 6: the checkpoint file is byte-identical).
            #[test]
            fn chunked_encoding_equals_state_encoding(s in state(), chunk in 1usize..6) {
                let expected = reference(&s);
                let header = s.meta();
                prop_assert_eq!(
                    &encoded(&header, &mut StateSource::with_chunk_rows(&s, chunk)),
                    &expected
                );
                let mut whole = s.clone();
                prop_assert_eq!(&encoded(&header, &mut whole), &expected);
                // The state a validator starts from holds exactly these rows.
                let rebuilt = DurableState::from_source(
                    &header,
                    &mut StateSource::with_chunk_rows(&s, chunk),
                )
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(&reference(&rebuilt), &expected);
            }
        }

        /// A source that returns scripted chunks.
        struct Scripted(Vec<Result<RowChunk>>);

        impl CheckpointSource for Scripted {
            fn next_chunk(&mut self, _: TableId, _: Option<RowId>) -> Result<RowChunk> {
                if self.0.is_empty() {
                    return Ok(RowChunk::default());
                }
                self.0.remove(0)
            }
        }

        fn one_table_header(visible: u64) -> DurableMeta {
            let s = DurableState {
                visible_ts: Timestamp::new(visible),
                catalog_version: CatalogVersion::new(1),
                ..DurableState::default()
            };
            let mut meta = s.meta();
            meta.tables.insert(
                TableId::ZERO,
                crate::meta::TableMeta {
                    def: nexdb_core::TableDef {
                        id: TableId::ZERO,
                        name: "t".to_owned(),
                        columns: vec![nexdb_core::ColumnDef {
                            name: "k".to_owned(),
                            data_type: nexdb_core::DataType::Int64,
                            nullable: false,
                        }],
                        primary_key: ColumnId::ZERO,
                    },
                    created_at: Timestamp::new(1),
                    next_sequence: 10,
                },
            );
            meta
        }

        fn chunk(rows: &[(u64, u64)], resume_after: Option<u64>) -> Result<RowChunk> {
            Ok(RowChunk {
                rows: rows
                    .iter()
                    .map(|&(seq, ts)| {
                        let key = Value::Int64(i64::try_from(seq).unwrap());
                        (id(seq), Timestamp::new(ts), Row::new(vec![key]))
                    })
                    .collect(),
                resume_after: resume_after.map(id),
            })
        }

        #[test]
        fn a_source_breaking_the_chunk_contract_writes_nothing() {
            let cases: Vec<(Vec<Result<RowChunk>>, &str)> = vec![
                (vec![chunk(&[(2, 3), (1, 3)], None)], "does not follow"),
                (
                    vec![chunk(&[(1, 3)], Some(1)), chunk(&[(1, 3)], None)],
                    "does not follow",
                ),
                (vec![chunk(&[(1, 1)], None)], "lifetime"),
                (vec![chunk(&[(1, 6)], None)], "lifetime"),
                (vec![chunk(&[(4, 3)], Some(2))], "does not advance"),
                (
                    vec![chunk(&[], Some(2)), chunk(&[], Some(2))],
                    "does not advance",
                ),
            ];
            for (script, expected) in cases {
                let vfs = SimVfs::new(1);
                let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
                let before = vfs.list().unwrap();
                let err = c
                    .write_from(&one_table_header(5), &mut Scripted(script))
                    .unwrap_err();
                assert!(
                    matches!(&err, Error::CheckpointCorrupted { reason, .. } if reason.contains(expected)),
                    "{err}, expected {expected:?}"
                );
                assert_eq!(vfs.list().unwrap(), before, "nothing written");
                assert_eq!(c.checkpoint_ts(), Some(Timestamp::ZERO));
            }
            // A source error is returned as is.
            let vfs = SimVfs::new(1);
            let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
            let failing = Err(Error::Poisoned);
            assert_eq!(
                c.write_from(&one_table_header(5), &mut Scripted(vec![failing])),
                Err(Error::Poisoned)
            );
        }

        #[test]
        fn chunks_with_gaps_and_empty_chunks_are_accepted() {
            let vfs = SimVfs::new(1);
            let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
            let script = vec![
                chunk(&[(1, 2)], Some(3)),
                chunk(&[], Some(5)),
                chunk(&[(7, 5)], None),
            ];
            assert!(
                c.write_from(&one_table_header(5), &mut Scripted(script))
                    .unwrap()
            );
            assert_eq!(c.checkpoint_ts(), Some(Timestamp::new(5)));
            let state = load_checkpoint(&vfs, c.manifest().unwrap()).unwrap();
            let rows: Vec<RowId> = state.tables[&TableId::ZERO].rows.keys().copied().collect();
            assert_eq!(rows, vec![id(1), id(7)]);
            assert!(
                !c.write_from(&one_table_header(5), &mut Scripted(vec![]))
                    .unwrap(),
                "no-op at the current checkpoint_ts"
            );
        }
    }
}
