//! Checkpoint and manifest files, the checkpointer and bootstrap (ADR 0002, 0012).

use std::sync::Arc;

use nexdb_core::{Error, Result, Timestamp};

use crate::codec::{Reader, Writer};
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

    /// Writes a checkpoint of `state` and a manifest naming it (steps 1–2). Returns `false`
    /// without doing anything if the current manifest already names a checkpoint at
    /// `state.visible_ts`. On success the caller runs [`Checkpointer::cleanup`].
    pub fn write(&mut self, state: &DurableState) -> Result<bool> {
        if self
            .current
            .as_ref()
            .is_some_and(|m| m.checkpoint_ts == state.visible_ts)
        {
            return Ok(false);
        }
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;

        mark(self.probe.as_ref(), Phase::CheckpointWrite);
        let name = checkpoint_name(state.visible_ts);
        let tmp = format!("{name}.tmp");
        if names.contains(&tmp) {
            vfs.remove(&tmp)?;
        }
        let mut w = Writer::new();
        for b in CHECKPOINT_MAGIC {
            w.u8(b);
        }
        state.encode(&mut w);
        let bytes = w.into_bytes();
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
            checkpoint_ts: state.visible_ts,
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
}
