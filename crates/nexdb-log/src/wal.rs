//! WAL segments: writer and reader (ADR 0002; Phase 1 spec, "WAL").

use std::sync::Arc;

use nexdb_core::{Error, Result, Timestamp};

use crate::codec::{FORMAT_VERSION, KIND_CATALOG, KIND_COMMIT, decode_record, encode_record};
use crate::probe::{Phase, PhaseProbe, mark};
use crate::record::Record;
use crate::vfs::{Vfs, VfsFile};

/// Maximum encoded record size.
pub const MAX_RECORD: usize = 16 * 1024 * 1024;
/// Segment header: magic (last byte = segment format version) + `first_commit_ts`.
pub const SEGMENT_MAGIC: [u8; 8] = *b"NXWAL\0\0\x01";
/// Segment header length.
pub const HEADER_LEN: usize = 16;
const FRAME_HEADER: usize = 8;

/// File name of the segment whose first record has `first_commit_ts`.
pub fn segment_name(first_commit_ts: Timestamp) -> String {
    format!("wal-{:020}.log", first_commit_ts.get())
}

/// The `first_commit_ts` encoded in a segment file name.
pub fn parse_segment_name(name: &str) -> Option<Timestamp> {
    let digits = name.strip_prefix("wal-")?.strip_suffix(".log")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().map(Timestamp::new)
}

/// Segment names in the directory, sorted by `first_commit_ts`.
pub fn list_segments(vfs: &dyn Vfs) -> Result<Vec<(Timestamp, String)>> {
    let mut segments: Vec<_> = vfs
        .list()?
        .into_iter()
        .filter_map(|n| parse_segment_name(&n).map(|ts| (ts, n)))
        .collect();
    segments.sort();
    Ok(segments)
}

fn segment_header(first_commit_ts: Timestamp) -> [u8; HEADER_LEN] {
    let mut h = [0; HEADER_LEN];
    h[..8].copy_from_slice(&SEGMENT_MAGIC);
    h[8..].copy_from_slice(&first_commit_ts.get().to_le_bytes());
    h
}

/// Frames a payload: `len | crc32c(len bytes, payload) | payload`.
pub fn frame(payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len())
        .expect("payload bounded by MAX_RECORD")
        .to_le_bytes();
    let crc = crc32c::crc32c_append(crc32c::crc32c(&len), payload);
    let mut out = Vec::with_capacity(FRAME_HEADER + payload.len());
    out.extend_from_slice(&len);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The valid frame at `pos`, with its total length, if there is one.
fn frame_at(data: &[u8], pos: usize) -> Option<(Record, usize)> {
    let header = data.get(pos..pos.checked_add(FRAME_HEADER)?)?;
    let len = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
    if len == 0 || len > MAX_RECORD {
        return None;
    }
    let payload = data.get(pos + FRAME_HEADER..pos + FRAME_HEADER + len)?;
    let crc = u32::from_le_bytes(header[4..8].try_into().ok()?);
    if crc32c::crc32c_append(crc32c::crc32c(&header[..4]), payload) != crc {
        return None;
    }
    decode_record(payload).ok().map(|r| (r, FRAME_HEADER + len))
}

/// Whether a segment's bytes contain any valid frame (header ignored).
pub(crate) fn has_valid_frame(data: &[u8]) -> bool {
    valid_frame_after(data, 0, Timestamp::ZERO)
}

/// Whether any valid frame starts after `from`, considering only frames whose record could
/// follow `last_ts` (cheap pre-filter before the CRC).
fn valid_frame_after(data: &[u8], from: usize, last_ts: Timestamp) -> bool {
    (from..data.len()).any(|pos| {
        let Some(h) = data.get(pos..pos + FRAME_HEADER + 10) else {
            return false;
        };
        let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let plausible = (10..=MAX_RECORD).contains(&len)
            && pos + FRAME_HEADER + len <= data.len()
            && h[8] == FORMAT_VERSION
            && (h[9] == KIND_COMMIT || h[9] == KIND_CATALOG);
        if !plausible {
            return false;
        }
        let ts_bytes = data.get(pos + FRAME_HEADER + 2..pos + FRAME_HEADER + 10);
        let ts = ts_bytes.map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
        ts.is_some_and(|ts| ts > last_ts.get()) && frame_at(data, pos).is_some()
    })
}

fn corrupted(file: &str, offset: usize, reason: impl Into<String>) -> Error {
    Error::WalCorrupted {
        file: file.to_owned(),
        offset: offset as u64,
        reason: reason.into(),
    }
}

/// A record read from the WAL and where it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalEntry {
    /// The record.
    pub record: Record,
    /// Segment file.
    pub file: String,
    /// Offset of the frame.
    pub offset: u64,
}

/// Result of [`read_wal`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalScan {
    /// Records with `commit_ts > after`, dense and in order.
    pub entries: Vec<WalEntry>,
    /// The last segment ended in a torn frame or a torn header.
    pub torn_tail: bool,
}

/// Reads all records with `commit_ts > after`.
pub fn read_wal(vfs: &dyn Vfs, after: Timestamp) -> Result<WalScan> {
    let segments = list_segments(vfs)?;
    let mut scan = WalScan::default();
    let mut expected = after.next();
    let mut first_read = true;
    for (i, (name_ts, name)) in segments.iter().enumerate() {
        let last = i + 1 == segments.len();
        if !last && segments[i + 1].0 <= after.next() {
            continue; // every record here is <= after
        }
        let data = vfs.open(name)?.read_all()?;
        let header_ok = data.len() >= HEADER_LEN
            && data[..8] == SEGMENT_MAGIC
            && data[8..16] == name_ts.get().to_le_bytes();
        if *name_ts == Timestamp::ZERO {
            return Err(corrupted(name, 0, "segments start at timestamp 1"));
        }
        // Contiguity by name is checked before a torn header is accepted, so a missing segment
        // cannot hide behind a torn last segment.
        if first_read {
            if *name_ts > expected {
                return Err(corrupted(
                    name,
                    0,
                    format!("segment starts at {name_ts}, expected <= {expected}"),
                ));
            }
        } else if *name_ts != expected {
            return Err(corrupted(
                name,
                0,
                format!("segment starts at {name_ts}, expected {expected}"),
            ));
        }
        if !header_ok {
            if last && !valid_frame_after(&data, 0, Timestamp::ZERO) {
                scan.torn_tail = true;
                break;
            }
            return Err(corrupted(name, 0, "invalid segment header"));
        }
        first_read = false;
        let mut seg_next = *name_ts;
        let mut pos = HEADER_LEN;
        while pos < data.len() {
            match frame_at(&data, pos) {
                Some((record, len)) => {
                    let ts = record.commit_ts();
                    if ts != seg_next {
                        return Err(corrupted(
                            name,
                            pos,
                            format!("record {ts}, expected {seg_next}"),
                        ));
                    }
                    seg_next = ts.next();
                    if ts > after {
                        expected = ts.next();
                        scan.entries.push(WalEntry {
                            record,
                            file: name.clone(),
                            offset: pos as u64,
                        });
                    }
                    pos += len;
                }
                None => {
                    let last_ts = Timestamp::new(seg_next.get().saturating_sub(1));
                    if last && !valid_frame_after(&data, pos + 1, last_ts) {
                        scan.torn_tail = true;
                        break;
                    }
                    return Err(corrupted(name, pos, "invalid frame"));
                }
            }
        }
        if !last && seg_next <= after {
            // A read segment must reach past `after`, or its successor would have been skipped.
            return Err(corrupted(
                name,
                data.len(),
                "segment ends before the checkpoint",
            ));
        }
    }
    Ok(scan)
}

/// Appends records to segments this writer created (ADR 0002).
pub struct WalWriter {
    vfs: Arc<dyn Vfs>,
    segment_size: u64,
    file: Box<dyn VfsFile>,
    len: u64,
    frames: u64,
    poisoned: bool,
    probe: Option<PhaseProbe>,
}

impl WalWriter {
    /// Creates segment `first_commit_ts` (header synced, directory synced) and writes to it.
    pub fn create(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        probe: Option<PhaseProbe>,
    ) -> Result<Self> {
        let file = new_segment(vfs.as_ref(), first_commit_ts)?;
        Ok(Self {
            vfs,
            segment_size,
            file,
            len: HEADER_LEN as u64,
            frames: 0,
            poisoned: false,
            probe,
        })
    }

    /// Replaces the phase probe.
    #[must_use]
    pub fn with_probe(mut self, probe: Option<PhaseProbe>) -> Self {
        self.probe = probe;
        self
    }

    /// Whether an earlier failure poisoned the writer.
    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// Appends a record and syncs it. `Ok` means the record is durable.
    pub fn append(&mut self, record: &Record) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let payload = encode_record(record);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let framed = frame(&payload);
        self.write(&framed, record.commit_ts()).map_err(|_| {
            self.poisoned = true;
            Error::CommitOutcomeUnknown
        })
    }

    fn write(&mut self, framed: &[u8], commit_ts: Timestamp) -> Result<()> {
        if self.frames > 0 && self.len + framed.len() as u64 > self.segment_size {
            mark(self.probe.as_ref(), Phase::Rollover);
            self.file = new_segment(self.vfs.as_ref(), commit_ts)?;
            self.len = HEADER_LEN as u64;
            self.frames = 0;
        }
        mark(self.probe.as_ref(), Phase::Append);
        self.file.append(framed)?;
        self.file.sync_data()?;
        self.len += framed.len() as u64;
        self.frames += 1;
        Ok(())
    }
}

fn new_segment(vfs: &dyn Vfs, first_commit_ts: Timestamp) -> Result<Box<dyn VfsFile>> {
    let mut file = vfs.create(&segment_name(first_commit_ts))?;
    file.append(&segment_header(first_commit_ts))?;
    file.sync()?;
    vfs.sync_dir()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use nexdb_core::{CatalogVersion, PartitionId, Row, RowId, TableId, TxnId, Value};

    fn rec(ts: u64, size: usize) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::ZERO,
                row_id: RowId::new(PartitionId::ZERO, ts),
                op: MutationOp::Put(Row::new(vec![Value::text(&"x".repeat(size))])),
            }],
        })
    }

    fn setup(segment_size: u64, n: u64) -> (SimVfs, WalWriter) {
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), segment_size, None)
            .unwrap();
        for ts in 1..=n {
            w.append(&rec(ts, 100)).unwrap();
        }
        (vfs, w)
    }

    fn timestamps(scan: &WalScan) -> Vec<u64> {
        scan.entries
            .iter()
            .map(|e| e.record.commit_ts().get())
            .collect()
    }

    #[test]
    fn segment_names() {
        assert_eq!(
            segment_name(Timestamp::new(7)),
            "wal-00000000000000000007.log"
        );
        assert_eq!(
            parse_segment_name("wal-00000000000000000007.log"),
            Some(Timestamp::new(7))
        );
        assert_eq!(parse_segment_name("wal-7.log"), None);
    }

    #[test]
    fn round_trip_with_rollover_and_skip() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        assert!(segments.len() > 2, "rolled over: {segments:?}");
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(6)).unwrap()),
            (7..=10).collect::<Vec<_>>()
        );
        // Every rollover synced the directory: all segments are durable.
        assert!(
            segments
                .iter()
                .all(|(_, n)| vfs.durable_content(n).is_some())
        );
    }

    #[test]
    fn covered_segments_are_not_read() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.overwrite(&segments[0].1, b"garbage".to_vec());
        let after = Timestamp::new(segments[1].0.get() - 1);
        assert!(read_wal(&vfs, after).is_ok());
        assert!(read_wal(&vfs, Timestamp::ZERO).is_err());
    }

    #[test]
    fn oversized_frame_goes_alone_into_an_empty_segment() {
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 256, None).unwrap();
        w.append(&rec(1, 1000)).unwrap();
        w.append(&rec(2, 1000)).unwrap();
        assert_eq!(list_segments(&vfs).unwrap().len(), 2);
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1, 2]
        );
    }

    #[test]
    fn too_large_is_rejected_without_poisoning() {
        let (vfs, mut w) = setup(1 << 20, 1);
        assert!(matches!(
            w.append(&rec(2, MAX_RECORD)),
            Err(Error::TransactionTooLarge { .. })
        ));
        assert!(!w.poisoned());
        w.append(&rec(2, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1, 2]
        );
    }

    #[test]
    fn io_failure_poisons() {
        let (vfs, mut w) = setup(1 << 20, 1);
        vfs.fail_syncs(1.0);
        assert_eq!(w.append(&rec(2, 10)), Err(Error::CommitOutcomeUnknown));
        vfs.fail_syncs(0.0);
        assert_eq!(w.append(&rec(3, 10)), Err(Error::Poisoned));
    }

    fn last_segment(vfs: &SimVfs) -> (String, Vec<u8>) {
        let name = list_segments(vfs).unwrap().last().unwrap().1.clone();
        let data = vfs.durable_content(&name).unwrap();
        (name, data)
    }

    #[test]
    fn torn_tails_are_detected() {
        for cut in [1, 5, 20, 60] {
            let (vfs, _) = setup(1 << 20, 3);
            let (name, data) = last_segment(&vfs);
            vfs.overwrite(&name, data[..data.len() - cut].to_vec());
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (timestamps(&scan), scan.torn_tail),
                (vec![1, 2], true),
                "cut {cut}"
            );
        }
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data.extend_from_slice(&[0; 700]);
        vfs.overwrite(&name, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (timestamps(&scan), scan.torn_tail),
            (vec![1, 2, 3], true),
            "zero tail"
        );
    }

    #[test]
    fn corruption_before_a_valid_frame_is_an_error() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[HEADER_LEN + 20] ^= 0xff; // inside record 1, records 2 and 3 follow
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn corruption_in_a_non_last_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let name = &segments[segments.len() - 2].1;
        let mut data = vfs.durable_content(name).unwrap();
        let n = data.len();
        data[n - 3] ^= 0xff;
        vfs.overwrite(name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn missing_middle_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.remove(&segments[1].1).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn header_must_match_name() {
        let (vfs, _) = setup(1 << 20, 2);
        let (name, mut data) = last_segment(&vfs);
        data[8] = 9;
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn torn_header_of_last_segment_is_a_torn_tail() {
        let (vfs, _) = setup(1 << 20, 1);
        let mut f = vfs.create(&segment_name(Timestamp::new(2))).unwrap();
        f.append(&SEGMENT_MAGIC[..5]).unwrap();
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.torn_tail), (vec![1], true));
    }

    #[test]
    fn torn_last_header_does_not_hide_a_missing_segment() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let n = segments.len();
        vfs.remove(&segments[n - 2].1).unwrap();
        vfs.overwrite(&segments[n - 1].1, SEGMENT_MAGIC[..3].to_vec());
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn missing_first_segment_is_an_error() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        vfs.remove(&segments[0].1).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn records_must_be_dense_within_a_segment() {
        let vfs = SimVfs::new(1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append(&rec(1, 10)).unwrap(); // duplicate timestamp
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::WalCorrupted { reason, .. }) if reason.contains("expected"))
        );
        let vfs = SimVfs::new(1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append(&rec(3, 10)).unwrap(); // gap
        assert!(read_wal(&vfs, Timestamp::ZERO).is_err());
        // Records <= after are still checked for density.
        assert!(read_wal(&vfs, Timestamp::new(5)).is_err());
    }

    #[test]
    fn garbage_then_next_frame_in_last_segment_is_corruption() {
        let (vfs, _) = setup(1 << 20, 2);
        let (name, mut data) = last_segment(&vfs);
        data.extend_from_slice(&[0xab; 37]);
        data.extend_from_slice(&frame(&encode_record(&rec(3, 10))));
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn invalid_frames() {
        let payload = encode_record(&rec(1, 10));
        let good = frame(&payload);
        assert!(frame_at(&good, 0).is_some());
        let mut zero_len = good.clone();
        zero_len[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(frame_at(&zero_len, 0).is_none());
        let mut huge = good.clone();
        huge[..4].copy_from_slice(&(MAX_RECORD as u32 + 1).to_le_bytes());
        assert!(frame_at(&huge, 0).is_none());
        let undecodable = frame(&[9, 9, 9]); // valid CRC, unknown format version
        assert!(frame_at(&undecodable, 0).is_none());
        assert!(frame_at(&good[..good.len() - 1], 0).is_none());
    }

    #[test]
    fn write_and_rollover_failures_poison() {
        let (vfs, mut w) = setup(1 << 20, 1);
        vfs.fail_writes(1.0);
        assert_eq!(w.append(&rec(2, 10)), Err(Error::CommitOutcomeUnknown));
        vfs.clear_faults();
        assert_eq!(w.append(&rec(2, 10)), Err(Error::Poisoned));

        let (vfs, mut w) = setup(200, 1);
        vfs.halt_after(0); // the rollover's create fails
        assert_eq!(w.append(&rec(2, 100)), Err(Error::CommitOutcomeUnknown));
        assert!(w.poisoned());
    }

    #[test]
    fn segment_zero_is_corruption_not_a_panic() {
        let vfs = SimVfs::new(1);
        let mut f = vfs.create(&segment_name(Timestamp::ZERO)).unwrap();
        f.append(&segment_header(Timestamp::ZERO)).unwrap();
        f.append(&[1, 2, 3]).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// Known limitation (spec Implementation notes): a torn in-flight frame whose payload embeds
    /// a valid frame for the same timestamp is reported as corruption, not as a torn tail.
    #[test]
    fn embedded_frame_in_torn_tail_is_reported_as_corruption() {
        let (vfs, _) = setup(1 << 20, 1);
        // Find an inner frame for timestamp 2 made only of ASCII bytes, so it fits in a Text.
        let inner = (0u64..)
            .map(|txn| {
                let mut r = rec(2, 1);
                if let Record::Commit(c) = &mut r {
                    c.txn_id = TxnId::new(txn);
                }
                frame(&encode_record(&r))
            })
            .find(|f| f.iter().all(u8::is_ascii))
            .unwrap();
        let text: String = inner.iter().map(|b| char::from(*b)).collect();
        let mut outer = rec(2, 0);
        if let Record::Commit(c) = &mut outer
            && let MutationOp::Put(row) = &mut c.mutations[0].op
        {
            *row = Row::new(vec![Value::text(&text)]);
        }
        let (name, mut data) = last_segment(&vfs);
        let mut torn = frame(&encode_record(&outer));
        torn[..8].fill(0); // the sector holding the outer frame's header was lost
        data.extend_from_slice(&torn);
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }
}
