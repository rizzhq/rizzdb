//! WAL segments: writer and reader (ADR 0002, 0018; Phase 1 spec, "WAL"; Phase 9 spec).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use nexdb_core::{Error, Result, Timestamp};

use crate::codec::{
    CATALOG_KIND_VERSION_2, FORMAT_1, FORMAT_VERSION, KIND_CATALOG, KIND_COMMIT, KIND_VERSION,
    PAYLOAD_FORMAT_2, PAYLOAD_FORMAT_3, PAYLOAD_FORMAT_4, PAYLOAD_FORMAT_5, decode_record,
    encode_record,
};
use crate::probe::{Phase, PhaseProbe, mark};
use crate::record::Record;
use crate::vfs::{SyncHandle, Vfs, VfsFile};

/// Maximum encoded record size.
pub const MAX_RECORD: usize = 16 * 1024 * 1024;
/// Segment magic; the format byte follows it.
pub const SEGMENT_MAGIC: [u8; 7] = *b"NXWAL\0\0";
/// Segment format this binary writes and reads (ADR 0018; frames carry `synced_through` since
/// format 3, ADR 0023 decision 5; format 4: Phase 22's payload format, ADR 0025; format 5:
/// Phase 23's, ADR 0029/0030; format 6: Phase 24b's, ADR 0033). A format 1 (P0), format 2 (P1),
/// format 3 (before Phase 22), format 4 (before Phase 23) or format 5 (before Phase 24b) segment
/// is recognized and refused, never read (Phases 19, 20, 22, 23 and 24b, decision D2).
pub const SEGMENT_FORMAT: u8 = 6;
/// The P1 segment format (frames without `synced_through`): recognized and refused.
pub const FORMAT_2: u8 = 2;
/// The segment format before Phase 22 (frames as in format 4, payload format 2): recognized and
/// refused.
pub const FORMAT_3: u8 = 3;
/// The `Unsupported` reason of a format 3 segment that must be read (Phase 22, decision D2).
pub const FORMAT_3_UNSUPPORTED: &str = "WAL format 3, a database written before Phase 22, which \
     this binary no longer reads (decision D2)";
/// The segment format of Phase 22 (frames as in format 5, payload format 3): recognized and
/// refused.
pub const FORMAT_4: u8 = 4;
/// The `Unsupported` reason of a format 4 segment that must be read (Phase 23, decision D2).
pub const FORMAT_4_UNSUPPORTED: &str = "WAL format 4, a database written before Phase 23, which \
     this binary no longer reads (decision D2)";
/// The segment format of Phase 23 (frames as in format 6, payload format 4): recognized and
/// refused.
pub const FORMAT_5: u8 = 5;
/// The `Unsupported` reason of a format 5 segment that must be read (Phase 24b, decision D2).
pub const FORMAT_5_UNSUPPORTED: &str = "WAL format 5, a database written before Phase 24b, which \
     this binary no longer reads (decision D2)";
/// The `Unsupported` reason of a format 6 segment holding payload format 5 frames (Phases 24b
/// and 25a) in a directory without a valid manifest (Phase 25b, decision D2; with a manifest,
/// such a database is refused at its v6 manifest first).
pub const PAYLOAD_5_UNSUPPORTED: &str = "WAL payload format 5, a database written before Phase \
     25b, which this binary no longer reads (decision D2)";
/// Header length of a format 1 segment: magic, format byte, `first_commit_ts`.
pub const HEADER_LEN_V1: usize = 16;
/// Header length of a format 2 to 6 segment: format 1's, then `salt` and `header_crc`.
pub const HEADER_LEN: usize = 28;
/// Frame header of formats 1 and 2: `len`, `crc`.
const FRAME_HEADER_V2: usize = 8;
/// Frame header from format 3 on: `len`, `crc`, `synced_through`.
const FRAME_HEADER: usize = 16;

/// A valid segment header (Phase 9 spec, "Segment header").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    /// Segment format: 1 (P0), 2 (P1), 3 (before Phase 22) or 4 (before Phase 23), recognized
    /// and refused, or 5. Record payloads use record format 1 in a format 1 segment, record
    /// format 2 in formats 2 and 3, record format 3 in format 4, and [`FORMAT_VERSION`] in
    /// format 5 ([`SegmentHeader::record_format`]).
    pub format: u8,
    /// Commit timestamp of the segment's first record (also in the file name).
    pub first_commit_ts: Timestamp,
    /// Mixed into every frame CRC from format 2 on, so a frame is valid only in its own
    /// segment; 0 in format 1, which has no salt.
    pub salt: u64,
}

impl SegmentHeader {
    /// A header of this binary's format ([`SEGMENT_FORMAT`]).
    pub fn new(first_commit_ts: Timestamp, salt: u64) -> Self {
        Self {
            format: SEGMENT_FORMAT,
            first_commit_ts,
            salt,
        }
    }

    /// Length of the encoded header.
    pub fn header_len(&self) -> usize {
        if self.format == FORMAT_1 {
            HEADER_LEN_V1
        } else {
            HEADER_LEN
        }
    }

    /// The header bytes; formats 2 to 5 end with `crc32c` of the bytes before it.
    pub fn encode(&self) -> Vec<u8> {
        let mut h = Vec::with_capacity(HEADER_LEN);
        h.extend_from_slice(&SEGMENT_MAGIC);
        h.push(self.format);
        h.extend_from_slice(&self.first_commit_ts.get().to_le_bytes());
        if self.format != FORMAT_1 {
            h.extend_from_slice(&self.salt.to_le_bytes());
            let crc = crc32c::crc32c(&h);
            h.extend_from_slice(&crc.to_le_bytes());
        }
        h
    }

    /// Parses the header at the start of a segment's bytes. `None` if it is too short, has an
    /// unknown magic or format byte, or (formats 2 to 5) its `header_crc` does not match.
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.get(..7)? != SEGMENT_MAGIC {
            return None;
        }
        let format = *data.get(7)?;
        let ts = Timestamp::new(u64::from_le_bytes(data.get(8..16)?.try_into().ok()?));
        match format {
            FORMAT_1 => Some(Self {
                format,
                first_commit_ts: ts,
                salt: 0,
            }),
            FORMAT_2 | FORMAT_3 | FORMAT_4 | FORMAT_5 | SEGMENT_FORMAT => {
                let salt = u64::from_le_bytes(data.get(16..24)?.try_into().ok()?);
                let crc = u32::from_le_bytes(data.get(24..28)?.try_into().ok()?);
                (crc32c::crc32c(&data[..24]) == crc).then_some(Self {
                    format,
                    first_commit_ts: ts,
                    salt,
                })
            }
            _ => None,
        }
    }

    /// The record format of the payloads in this segment.
    pub fn record_format(&self) -> u8 {
        match self.format {
            FORMAT_1 => FORMAT_1,
            FORMAT_2 | FORMAT_3 => PAYLOAD_FORMAT_2,
            FORMAT_4 => PAYLOAD_FORMAT_3,
            FORMAT_5 => PAYLOAD_FORMAT_4,
            _ => FORMAT_VERSION,
        }
    }

    /// Length of a frame header in this segment: 8 bytes (`len`, `crc`) in formats 1 and 2,
    /// 16 from format 3 on (`synced_through` follows the CRC).
    pub fn frame_header_len(&self) -> usize {
        if self.format >= FORMAT_3 {
            FRAME_HEADER
        } else {
            FRAME_HEADER_V2
        }
    }

    /// Frame CRC: `crc32c(len_le ‖ payload)` in format 1, `crc32c(salt_le ‖ len_le ‖
    /// payload)` in format 2, `crc32c(salt_le ‖ len_le ‖ synced_through_le ‖ payload)` from
    /// format 3 on (`extra` is the `synced_through` bytes, empty before format 3).
    fn frame_crc(&self, len_le: &[u8], extra: &[u8], payload: &[u8]) -> u32 {
        let seed = if self.format == FORMAT_1 {
            0
        } else {
            crc32c::crc32c(&self.salt.to_le_bytes())
        };
        let seed = crc32c::crc32c_append(crc32c::crc32c_append(seed, len_le), extra);
        crc32c::crc32c_append(seed, payload)
    }

    /// Frames a payload for this segment: `len | crc | payload`, and from format 3 on
    /// `len | crc | synced_through | payload` (ADR 0023 decision 5: `synced_through` is the
    /// WAL's durable timestamp when the frame was appended; ignored before format 3).
    pub fn frame(&self, payload: &[u8], synced_through: Timestamp) -> Vec<u8> {
        let len = u32::try_from(payload.len())
            .expect("payload bounded by MAX_RECORD")
            .to_le_bytes();
        let synced = synced_through.get().to_le_bytes();
        let extra: &[u8] = if self.format >= FORMAT_3 {
            &synced
        } else {
            &[]
        };
        let crc = self.frame_crc(&len, extra, payload);
        let mut out = Vec::with_capacity(self.frame_header_len() + payload.len());
        out.extend_from_slice(&len);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(extra);
        out.extend_from_slice(payload);
        out
    }
}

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

/// The WAL segments of a database in memory (Phase 26, ADR 0036 decision 6), sorted by
/// `first_commit_ts`: seeded by the writer's listing at create or recovery, appended at each
/// rollover, and pruned by [`crate::Checkpointer::cleanup`], which deletes covered segments
/// from it instead of listing the directory. A leaf lock: every hold is O(segments) at most,
/// and nothing is locked under it.
#[derive(Clone, Debug, Default)]
pub struct SegmentList(Arc<Mutex<Vec<(Timestamp, String)>>>);

impl SegmentList {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(Timestamp, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A list holding `segments` (sorted here).
    pub fn new(mut segments: Vec<(Timestamp, String)>) -> Self {
        segments.sort();
        Self(Arc::new(Mutex::new(segments)))
    }

    /// The segments, in order.
    pub fn segments(&self) -> Vec<(Timestamp, String)> {
        self.lock().clone()
    }

    fn push(&self, first_commit_ts: Timestamp) {
        let mut list = self.lock();
        let name = segment_name(first_commit_ts);
        if !list.iter().any(|(_, n)| *n == name) {
            list.push((first_commit_ts, name));
            list.sort();
        }
    }

    /// The segments whose successor starts at or below `replayed_after`: every record they
    /// hold is at or below it (ADR 0018).
    pub fn covered(&self, replayed_after: Timestamp) -> Vec<String> {
        self.lock()
            .windows(2)
            .filter(|w| w[1].0 <= replayed_after)
            .map(|w| w[0].1.clone())
            .collect()
    }

    /// Forgets `names` (deleted).
    pub fn remove(&self, names: &[String]) {
        self.lock().retain(|(_, n)| !names.contains(n));
    }
}

/// A CRC-valid frame's payload, total length and `synced_through` (zero before format 3).
fn checked_frame<'d>(
    data: &'d [u8],
    pos: usize,
    header: &SegmentHeader,
) -> Option<(&'d [u8], usize, Timestamp)> {
    let fh = header.frame_header_len();
    let frame_header = data.get(pos..pos.checked_add(fh)?)?;
    let len = u32::from_le_bytes(frame_header[..4].try_into().ok()?) as usize;
    if len == 0 || len > MAX_RECORD {
        return None;
    }
    let payload = data.get(pos + fh..pos + fh + len)?;
    let crc = u32::from_le_bytes(frame_header[4..8].try_into().ok()?);
    if header.frame_crc(&frame_header[..4], &frame_header[8..], payload) != crc {
        return None;
    }
    let synced = frame_header
        .get(8..16)
        .map_or(0, |b| u64::from_le_bytes(b.try_into().expect("8 bytes")));
    Some((payload, fh + len, Timestamp::new(synced)))
}

/// The valid frame at `pos` of a segment with `header`, with its total length and
/// `synced_through`, if there is one.
fn frame_at(data: &[u8], pos: usize, header: &SegmentHeader) -> Option<(Record, usize, Timestamp)> {
    let (payload, len, synced) = checked_frame(data, pos, header)?;
    decode_record(payload, header.record_format())
        .ok()
        .map(|r| (r, len, synced))
}

/// Whether a segment's bytes may hold acknowledged data: a CRC-valid frame (not decoded: any
/// payload format of its segment format, [`valid_frame_after`]) after a valid format 2 to 6
/// header, a genuine format 1 header followed by a non-zero byte (P0 frames are not decoded
/// any more, Phase 19), an invalid header that is not a torn empty segment (non-zero bytes
/// after the header area), or a format 2 header whose format byte was corrupted to 1. The last
/// three are conservative: their frames, format or salt are not checked, and [`read_wal`]
/// refuses or reports them, so a caller must not treat the segment as empty.
pub(crate) fn segment_holds_data(data: &[u8]) -> bool {
    // Phase 24b (review of items 2–3): a newer binary's segment, which `read_wal` refuses,
    // holds data as far as this binary knows (so `Engine::create` never deletes it).
    if newer_segment_format(data).is_some() {
        return true;
    }
    match SegmentHeader::parse(data) {
        Some(h) if h.format == FORMAT_1 && disguised_format_2(data) => true,
        Some(h) if h.format == FORMAT_1 => data[HEADER_LEN_V1..].iter().any(|b| *b != 0),
        Some(h) => valid_frame_after(data, h.header_len(), Timestamp::ZERO, &h),
        None => !torn_header(data),
    }
}

/// Whether a segment's bytes start with a genuine format 1 (P0) header: one that parses as
/// format 1 and is not a format 2 header whose format byte was corrupted to 1.
pub(crate) fn is_format_1_segment(data: &[u8]) -> bool {
    SegmentHeader::parse(data).is_some_and(|h| h.format == FORMAT_1) && !disguised_format_2(data)
}

/// Whether a header that parses as format 1 is a format 2 to 5 header whose format byte was
/// corrupted to 1: its first 28 bytes with byte 7 set to 2, 3, 4 or 5 carry a valid `header_crc`. A
/// genuine format 1 segment matches only by a 2^-32 chance (bytes 16..28 are frame bytes).
fn disguised_format_2(data: &[u8]) -> bool {
    let Some(head) = data.get(..HEADER_LEN) else {
        return false;
    };
    if head[7] != FORMAT_1 {
        return false;
    }
    let mut head = head.to_vec();
    [FORMAT_2, FORMAT_3, FORMAT_4, FORMAT_5, SEGMENT_FORMAT]
        .into_iter()
        .any(|format| {
            head[7] = format;
            SegmentHeader::parse(&head).is_some()
        })
}

/// Cheap pre-filter before the CRC: whether a frame of a segment with `header` starting at
/// `pos` could hold a record after `last_ts`. Payload byte 0 is the segment's record format
/// (in a format 6 segment, payload format 5 of Phases 24b and 25a, this binary's
/// [`FORMAT_VERSION`] or a newer binary's, all with format 6's payload prefix; Phase 25b review
/// of B4, M1), byte 1 a known kind; record format 1 has `commit_ts` at payload offset 2 (minimum payload
/// 10 bytes), record formats 2 and 3 a known `kind_version` at 2 and `commit_ts` at 3 (minimum
/// 11 bytes).
fn plausible_frame(data: &[u8], pos: usize, last_ts: Timestamp, header: &SegmentHeader) -> bool {
    let (min_payload, ts_at) = if header.format == FORMAT_1 {
        (10, 2)
    } else {
        (11, 3)
    };
    let fh = header.frame_header_len();
    let Some(h) = data.get(pos..pos + fh + min_payload) else {
        return false;
    };
    let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
    let p = &h[fh..];
    let mut ts = [0; 8];
    ts.copy_from_slice(&p[ts_at..ts_at + 8]);
    (min_payload..=MAX_RECORD).contains(&len)
        && pos + fh + len <= data.len()
        && if header.format == SEGMENT_FORMAT {
            p[0] >= PAYLOAD_FORMAT_5
        } else {
            p[0] == header.record_format()
        }
        && (p[1] == KIND_COMMIT || p[1] == KIND_CATALOG)
        && (header.format == FORMAT_1
            || p[2] == KIND_VERSION
            || (p[1] == KIND_CATALOG && p[2] == CATALOG_KIND_VERSION_2))
        && u64::from_le_bytes(ts) > last_ts.get()
}

/// Whether any CRC-valid frame of a segment with `header` starts at or after `from`,
/// considering only frames whose record could follow `last_ts`. The record is not decoded: a
/// frame of an older payload format (which this binary no longer decodes, among them payload
/// format 5 in a format 6 segment) holds an older database's acknowledged data, one of a newer
/// payload format a newer binary's, and one of this format that does not decode is
/// corruption, which [`read_wal`] reports (Phase 25b review of B4, M1).
fn valid_frame_after(data: &[u8], from: usize, last_ts: Timestamp, header: &SegmentHeader) -> bool {
    (from..data.len()).any(|pos| {
        plausible_frame(data, pos, last_ts, header) && checked_frame(data, pos, header).is_some()
    })
}

/// The payload format byte of the first CRC-valid frame of a format 6 segment, if it is one
/// and has such a frame (Phase 25b review of B4, M1: [`crate::checkpoint::legacy_database`]
/// tells a Phase 24b or 25a database, payload format 5, and a newer binary's from this one's).
pub(crate) fn format_6_payload_format(data: &[u8]) -> Option<u8> {
    let header = SegmentHeader::parse(data).filter(|h| h.format == SEGMENT_FORMAT)?;
    (header.header_len()..data.len()).find_map(|pos| {
        if !plausible_frame(data, pos, Timestamp::ZERO, &header) {
            return None;
        }
        checked_frame(data, pos, &header).map(|(payload, ..)| payload[0])
    })
}

/// The `Unsupported` error of a CRC-valid frame of segment `name` whose payload format is
/// newer than [`FORMAT_VERSION`], if `payload` is one.
fn newer_payload(name: &str, payload: &[u8]) -> Option<Error> {
    payload
        .first()
        .filter(|f| **f > FORMAT_VERSION)
        .map(|f| newer_format_unsupported(name, &format!("record payload format {f}")))
}

/// The `Unsupported` error of a Phase 24b or 25a database's format 6 segment `name` (payload
/// format 5 frames), or of a newer binary's (a newer payload format), for
/// [`crate::checkpoint::legacy_database`].
pub(crate) fn format_6_unsupported(name: &str, data: &[u8]) -> Option<Error> {
    match format_6_payload_format(data)? {
        PAYLOAD_FORMAT_5 => Some(Error::Unsupported {
            message: format!("{name}: {PAYLOAD_5_UNSUPPORTED}"),
        }),
        f => newer_payload(name, &[f]),
    }
}

/// The torn-group rule (ADR 0023 decision 5) for an invalid frame at `pos` of the last segment,
/// after the valid frames up to `last_ts` (N): the number of valid frames after it (the frames
/// lost after the tear) if every one holds a record above N + 1 with `synced_through < N + 1`
/// (frame N + 1 was never known durable when they were appended); `None` otherwise
/// (corruption). Before format 3 frames carry no `synced_through`: any valid frame after a tear
/// is corruption there. A CRC-valid frame after the tear that does not decode is corruption
/// too, and one of a newer payload format is a newer binary's (`Err`, `Unsupported` naming
/// segment `name`), as at the frame position itself (Phase 25b review of B4, L1).
fn torn_group(
    name: &str,
    data: &[u8],
    pos: usize,
    last_ts: Timestamp,
    header: &SegmentHeader,
) -> Result<Option<u64>> {
    let torn = last_ts.next();
    let mut lost = 0;
    let mut at = pos + 1;
    while at < data.len() {
        if !plausible_frame(data, at, last_ts, header) {
            at += 1;
            continue;
        }
        let Some((payload, len, synced)) = checked_frame(data, at, header) else {
            at += 1;
            continue;
        };
        if let Some(e) = newer_payload(name, payload) {
            return Err(e);
        }
        let Ok(record) = decode_record(payload, header.record_format()) else {
            return Ok(None);
        };
        if header.format != SEGMENT_FORMAT || record.commit_ts() <= torn || synced >= torn {
            return Ok(None);
        }
        lost += 1;
        at += len;
    }
    Ok(Some(lost))
}

/// Whether a segment whose header is invalid can be a torn empty last segment: every byte after
/// the header area is zero, since the writer syncs the header before appending any frame.
/// The area is 16 bytes when the format byte says format 1, else 28.
fn torn_header(data: &[u8]) -> bool {
    let area = if data.get(7) == Some(&FORMAT_1) {
        HEADER_LEN_V1
    } else {
        HEADER_LEN
    };
    data.get(area..)
        .is_none_or(|rest| rest.iter().all(|b| *b == 0))
}

/// The `Unsupported` error of a segment `name` of an older `format` that must be read, if it is
/// one (decision D2): format 1 (P0, Phase 19), format 2 (P1, no `synced_through`, Phase 20) and
/// format 3 (payload format 2: row ids with a partition, single-column keys; Phase 22) and
/// format 4 (payload format 3: no ordered indexes in the catalog records; Phase 23) and
/// format 5 (payload format 4: bitmap indexes of one unbanded column; Phase 24b).
pub(crate) fn old_format_unsupported(name: &str, format: u8) -> Option<Error> {
    match format {
        FORMAT_1 => Some(crate::checkpoint::legacy_unsupported(name, "WAL format 1")),
        FORMAT_2 => Some(Error::Unsupported {
            message: format!(
                "{name}: WAL format 2, which this binary no longer reads (Phase 20, WAL format 3; \
                 decision D2)"
            ),
        }),
        FORMAT_3 => Some(Error::Unsupported {
            message: format!("{name}: {FORMAT_3_UNSUPPORTED}"),
        }),
        FORMAT_4 => Some(Error::Unsupported {
            message: format!("{name}: {FORMAT_4_UNSUPPORTED}"),
        }),
        FORMAT_5 => Some(Error::Unsupported {
            message: format!("{name}: {FORMAT_5_UNSUPPORTED}"),
        }),
        _ => None,
    }
}

/// Phase 24b (review round 2, M1): the format byte of a segment written by a newer binary: its
/// 28-byte header has a valid header CRC under this binary's layout and a format byte above
/// [`SEGMENT_FORMAT`]. Any other invalid header keeps the torn and junk handling.
pub(crate) fn newer_segment_format(data: &[u8]) -> Option<u8> {
    let head = data.get(..HEADER_LEN)?;
    let format = head[7];
    let crc = u32::from_le_bytes(head[24..28].try_into().ok()?);
    (head[..7] == SEGMENT_MAGIC && format > SEGMENT_FORMAT && crc32c::crc32c(&head[..24]) == crc)
        .then_some(format)
}

/// The `Unsupported` error of a segment `name` of a newer binary (`format` above
/// [`SEGMENT_FORMAT`], or a CRC-valid frame of a newer payload format).
fn newer_format_unsupported(name: &str, what: &str) -> Error {
    Error::Unsupported {
        message: format!("{name}: {what}, written by a newer binary"),
    }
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
    /// Valid frames after an accepted tear (a torn group, ADR 0023 decision 5), dropped.
    pub lost_after_tear: u64,
}

/// Reads all records with `commit_ts > after`: every segment of a [`WalReader`], collected.
pub fn read_wal(vfs: &dyn Vfs, after: Timestamp) -> Result<WalScan> {
    let mut reader = WalReader::new(vfs, after)?;
    let mut scan = WalScan::default();
    while let Some(segment) = reader.next_segment()? {
        scan.entries.extend(segment.entries);
        scan.torn_tail |= segment.torn_tail;
        scan.lost_after_tear += segment.lost_after_tear;
    }
    Ok(scan)
}

/// One segment as read by a [`WalReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalSegment {
    /// The segment's file name.
    pub name: String,
    /// The `first_commit_ts` of its name.
    pub first_commit_ts: Timestamp,
    /// Its records with `commit_ts > after`, dense and continuing the previous segment's.
    pub entries: Vec<WalEntry>,
    /// The segment is the last one and ended in a torn frame or a torn header.
    pub torn_tail: bool,
    /// Valid frames after the tear of an accepted torn group (ADR 0023 decision 5): never
    /// known durable, dropped with the torn frame. Zero for a plain torn tail.
    pub lost_after_tear: u64,
}

/// The WAL as a segment iterator (Phase 13a spec, recovery step 3: replay memory is one
/// segment): the Phase 1/9 header, frame, density, torn-tail and format rules of [`read_wal`],
/// applied one segment at a time. Segments whose every record is at or below `after` are
/// skipped unread.
pub struct WalReader<'a> {
    vfs: &'a dyn Vfs,
    after: Timestamp,
    segments: Vec<(Timestamp, String)>,
    /// Index of the next segment to look at.
    next: usize,
    /// The next record timestamp a read segment must reach.
    expected: Timestamp,
    first_read: bool,
    /// The newest segment format read so far (a database never goes back to an older one).
    newest_format: u8,
    done: bool,
}

impl<'a> WalReader<'a> {
    /// A reader of the records after `after` over the segments listed now.
    ///
    /// # Errors
    ///
    /// The listing's I/O error.
    pub fn new(vfs: &'a dyn Vfs, after: Timestamp) -> Result<Self> {
        Ok(Self {
            vfs,
            after,
            segments: list_segments(vfs)?,
            next: 0,
            expected: after.next(),
            first_read: true,
            newest_format: 0,
            done: false,
        })
    }

    /// The next segment holding (or able to hold) records after `after`; `None` after the last
    /// one or a torn tail.
    ///
    /// # Errors
    ///
    /// `WalCorrupted` for a rule violation (missing or misnamed segment, invalid header that is
    /// not a torn tail, invalid frame before a valid one that is not an accepted torn group, a
    /// gap, a segment of an older format after a newer one); `Unsupported` naming the segment
    /// for any other format 1, 2 or 3 segment it must read (Phase 19, 20 and 22, decision D2:
    /// covered ones are skipped unread); I/O errors. After an error the reader yields nothing more.
    pub fn next_segment(&mut self) -> Result<Option<WalSegment>> {
        if self.done {
            return Ok(None);
        }
        let result = self.read_next();
        if !matches!(&result, Ok(Some(s)) if !s.torn_tail) {
            self.done = true;
        }
        result
    }

    fn read_next(&mut self) -> Result<Option<WalSegment>> {
        let after = self.after;
        while self.next < self.segments.len() {
            let i = self.next;
            self.next += 1;
            let last = i + 1 == self.segments.len();
            if !last && self.segments[i + 1].0 <= after.next() {
                continue; // every record here is <= after
            }
            let (name_ts, name) = self.segments[i].clone();
            let data = self.vfs.open(&name)?.read_all()?;
            let header = SegmentHeader::parse(&data).filter(|h| h.first_commit_ts == name_ts);
            if name_ts == Timestamp::ZERO {
                return Err(corrupted(&name, 0, "segments start at timestamp 1"));
            }
            // Contiguity by name is checked before a torn header is accepted, so a missing
            // segment cannot hide behind a torn last segment.
            let expected = self.expected;
            if self.first_read {
                if name_ts > expected {
                    return Err(corrupted(
                        &name,
                        0,
                        format!("segment starts at {name_ts}, expected <= {expected}"),
                    ));
                }
            } else if name_ts != expected {
                return Err(corrupted(
                    &name,
                    0,
                    format!("segment starts at {name_ts}, expected {expected}"),
                ));
            }
            let mut segment = WalSegment {
                name: name.clone(),
                first_commit_ts: name_ts,
                entries: Vec::new(),
                torn_tail: false,
                lost_after_tear: 0,
            };
            let Some(header) = header else {
                // Phase 24b: a newer binary's segment is refused, not taken for a tear.
                if let Some(format) = newer_segment_format(&data) {
                    return Err(newer_format_unsupported(
                        &name,
                        &format!("WAL format {format}"),
                    ));
                }
                // A torn header is followed only by zeros; anything else (a corrupted salt,
                // say) could hide acknowledged commits behind a "torn tail".
                if last && torn_header(&data) {
                    segment.torn_tail = true;
                    return Ok(Some(segment));
                }
                return Err(corrupted(&name, 0, "invalid segment header"));
            };
            // Without a CRC a format 1 header cannot detect a corrupted format byte itself; a
            // format 2 header read as format 1 would fail every (unsalted) frame CRC and turn
            // its acknowledged commits into a "torn tail".
            if header.format == FORMAT_1 && disguised_format_2(&data) {
                return Err(corrupted(&name, 7, "format byte 1 on a format 2 header"));
            }
            // A database continues in the newer format from its first segment after an
            // upgrade; it never goes back.
            if header.format < self.newest_format {
                return Err(corrupted(
                    &name,
                    0,
                    format!(
                        "format {} segment after a format {} segment",
                        header.format, self.newest_format
                    ),
                ));
            }
            if let Some(e) = old_format_unsupported(&name, header.format) {
                return Err(e);
            }
            self.newest_format = header.format;
            self.first_read = false;
            let mut seg_next = name_ts;
            let mut pos = header.header_len();
            while pos < data.len() {
                // Phase 20 exit 6: a preallocated segment's zero tail (or zeros a crash left
                // past the written frames) is the end of the log, in any segment: neither a tear
                // nor corruption. A missing frame still breaks density at the next segment.
                if data[pos..].iter().all(|b| *b == 0) {
                    break;
                }
                match frame_at(&data, pos, &header) {
                    Some((record, len, _)) => {
                        let ts = record.commit_ts();
                        if ts != seg_next {
                            return Err(corrupted(
                                &name,
                                pos,
                                format!("record {ts}, expected {seg_next}"),
                            ));
                        }
                        seg_next = ts.next();
                        if ts > after {
                            self.expected = ts.next();
                            segment.entries.push(WalEntry {
                                record,
                                file: name.clone(),
                                offset: pos as u64,
                            });
                        }
                        pos += len;
                    }
                    None => {
                        if let Some((payload, ..)) = checked_frame(&data, pos, &header) {
                            // Phase 24b: a CRC-valid frame of a newer payload format is a
                            // newer binary's record, not a tear or corruption.
                            if let Some(e) = newer_payload(&name, payload) {
                                return Err(e);
                            }
                            // Phase 25b (exit 11): any other CRC-valid frame that does not
                            // decode (an older payload format, catalog change tags 1 and 7) is
                            // corruption, not a tear: a torn frame fails its CRC.
                            if let Err(reason) = decode_record(payload, header.record_format()) {
                                return Err(corrupted(&name, pos, format!("record: {reason}")));
                            }
                        }
                        let last_ts = Timestamp::new(seg_next.get().saturating_sub(1));
                        // ADR 0023 decision 5: a tear in the last segment, with valid frames
                        // after it only if none of them was appended after a sync covering
                        // the torn one.
                        if last && let Some(lost) = torn_group(&name, &data, pos, last_ts, &header)?
                        {
                            segment.torn_tail = true;
                            segment.lost_after_tear = lost;
                            return Ok(Some(segment));
                        }
                        return Err(corrupted(&name, pos, "invalid frame"));
                    }
                }
            }
            if !last && seg_next <= after {
                // A read segment must reach past `after`, or its successor would have been
                // skipped.
                return Err(corrupted(
                    &name,
                    data.len(),
                    "segment ends before the checkpoint",
                ));
            }
            return Ok(Some(segment));
        }
        Ok(None)
    }

    /// The operator option's loss scan (Phase 13a spec, "The operator option"): over the
    /// segments not yet returned, counts the CRC-valid frames (no decode beyond the timestamp)
    /// up to the first invalid frame of each segment, returning the count and the highest
    /// timestamp seen. A segment with an invalid header counts nothing. The reader yields
    /// nothing afterwards.
    ///
    /// # Errors
    ///
    /// I/O errors.
    pub fn count_remaining_frames(&mut self) -> Result<(u64, Option<Timestamp>)> {
        self.done = true;
        let (mut count, mut last) = (0u64, None::<Timestamp>);
        while self.next < self.segments.len() {
            let name = self.segments[self.next].1.clone();
            self.next += 1;
            let data = self.vfs.open(&name)?.read_all()?;
            let Some(header) = SegmentHeader::parse(&data) else {
                continue;
            };
            let mut pos = header.header_len();
            while let Some((ts, len)) = frame_ts_at(&data, pos, &header) {
                count += 1;
                last = last.max(Some(ts));
                pos += len;
            }
        }
        Ok((count, last))
    }
}

/// The timestamp and total length of a CRC-valid frame at `pos`, without decoding the record
/// beyond its timestamp (record format 1: payload offset 2, record formats 2 and 3: offset 3).
fn frame_ts_at(data: &[u8], pos: usize, header: &SegmentHeader) -> Option<(Timestamp, usize)> {
    let (payload, len, _) = checked_frame(data, pos, header)?;
    let at = if header.format == FORMAT_1 { 2 } else { 3 };
    let ts = u64::from_le_bytes(payload.get(at..at + 8)?.try_into().ok()?);
    Some((Timestamp::new(ts), len))
}

/// Sub-buckets per power of two of [`SyncStats`]'s histogram.
const SYNC_SUB: usize = 16;
/// Powers of two of [`SyncStats`]'s histogram (nanoseconds up to about 69 s).
const SYNC_OCTAVES: usize = 36;

/// Durations of the WAL's `sync_data` calls (Phase 10 spec, "Group commit decision"):
/// count, total and a log2 histogram in nanoseconds with 16 linear sub-buckets per power of
/// two (quantiles within about 4 %). Measurement only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncStats {
    /// Number of syncs.
    pub count: u64,
    /// Sum of their durations.
    pub total: Duration,
    /// Longest sync.
    pub max: Duration,
    histogram: Vec<u64>,
}

impl Default for SyncStats {
    fn default() -> Self {
        Self {
            count: 0,
            total: Duration::ZERO,
            max: Duration::ZERO,
            histogram: vec![0; SYNC_OCTAVES * SYNC_SUB],
        }
    }
}

impl SyncStats {
    fn bucket(ns: u64) -> usize {
        if ns < SYNC_SUB as u64 {
            return ns as usize;
        }
        let octave = 63 - ns.leading_zeros() as usize; // ns >= 2^octave
        let sub = ((ns >> (octave - 4)) & (SYNC_SUB as u64 - 1)) as usize;
        ((octave - 3) * SYNC_SUB + sub).min(SYNC_OCTAVES * SYNC_SUB - 1)
    }

    /// The midpoint of a bucket in nanoseconds.
    fn midpoint(bucket: usize) -> u64 {
        if bucket < SYNC_SUB {
            return bucket as u64;
        }
        let octave = bucket / SYNC_SUB + 3;
        let sub = (bucket % SYNC_SUB) as u64;
        let width = 1u64 << (octave - 4);
        (1u64 << octave) + sub * width + width / 2
    }

    /// Records one sync.
    pub fn record(&mut self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.count += 1;
        self.total += d;
        self.max = self.max.max(d);
        self.histogram[Self::bucket(ns)] += 1;
    }

    /// Mean sync duration (zero without syncs).
    pub fn mean(&self) -> Duration {
        self.total
            .checked_div(u32::try_from(self.count).unwrap_or(u32::MAX))
            .unwrap_or_default()
    }

    /// Quantile `q` (0..=1) of the sync durations (bucket midpoint; zero without syncs).
    pub fn quantile(&self, q: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let rank = ((self.count as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, n) in self.histogram.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Duration::from_nanos(Self::midpoint(i)).min(self.max);
            }
        }
        self.max
    }

    /// The syncs recorded since `earlier` (a snapshot of the same writer); `max` is kept.
    pub fn since(&self, earlier: &SyncStats) -> SyncStats {
        SyncStats {
            count: self.count - earlier.count,
            total: self.total.saturating_sub(earlier.total),
            max: self.max,
            histogram: self
                .histogram
                .iter()
                .zip(&earlier.histogram)
                .map(|(a, b)| a - b)
                .collect(),
        }
    }
}

/// What a writer shares with its sync points (ADR 0023 decision 2.3): the permanent failure
/// flag, the synced-through timestamp and the sync statistics.
#[derive(Debug, Default)]
struct WalShared {
    /// Set by any failed write or sync: every later append, sync point and sync fails with
    /// `CommitOutcomeUnknown`, and `durable` never rises again (a later `fsync` may succeed
    /// after the kernel dropped dirty pages).
    failed: AtomicBool,
    /// Every frame at or below it is durable: raised by successful syncs (`fetch_max`); written
    /// into every frame as `synced_through`.
    durable: AtomicU64,
    /// Durations of every `sync_data` (writer and sync points); a leaf mutex.
    stats: Mutex<SyncStats>,
    /// Serializes every `sync_data` of the WAL with the failure flag's update (code review of
    /// Phase 20, finding 2): the handles share one open file description, and a concurrent
    /// `fdatasync` may return success after another one consumed the error (`errseq`). Held
    /// across the `sync_data`, the failure check and the `durable` raise; a leaf of the log
    /// crate (nothing is locked under it but `stats`). A drainer or a rollover holding the
    /// commit section may wait here for at most one in-progress sync (no wait cycle: the
    /// holder takes no other lock).
    sync_lock: Mutex<()>,
    /// The spare segment ready for the next rollover ([`SpareMaker`]); a leaf.
    spare: Mutex<Option<Spare>>,
    /// Names of this writer's spares.
    spare_seq: AtomicU64,
    /// Rollovers that used a spare.
    spares_used: AtomicU64,
    /// Phase 26: the database's segments, for cleanup without listing.
    segments: SegmentList,
    /// Consecutive failed spare creations.
    spare_failures: AtomicU64,
    /// Calls of `SpareMaker::make` to skip before the next attempt (backoff).
    spare_skip: AtomicU64,
}

impl WalShared {
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    fn record(&self, d: Duration) {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(d);
    }

    /// Syncs `file` and raises `durable` to `through` (unless a failure happened before).
    /// Serialized by `sync_lock`: a sync never overlaps another, and a failure is recorded
    /// (`fail`) before the lock is released and before any bookkeeping, so no later sync can
    /// raise `durable` (decision 2.3). A sync already covered when the lock is acquired is
    /// skipped.
    fn sync(&self, file: &dyn SyncHandle, through: Timestamp) -> Result<Duration> {
        let _serial = self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        if self.durable.load(Ordering::Acquire) >= through.get() {
            return Ok(Duration::ZERO);
        }
        #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": WAL sync timing only
        let started = std::time::Instant::now();
        let synced = file.sync_data();
        if synced.is_err() {
            self.fail();
            return Err(Error::CommitOutcomeUnknown);
        }
        // The synced-through timestamp rises before any bookkeeping, so frames appended from
        // now on carry it (finding 1b).
        self.durable.fetch_max(through.get(), Ordering::AcqRel);
        let took = started.elapsed();
        self.record(took);
        Ok(took)
    }
}

/// A sync point (Phase 20 spec, `WalWriter::sync_point`): the appended-through timestamp and a
/// handle syncing the segment holding it. Earlier segments were synced at their rollover, so a
/// successful [`SyncPoint::sync`] makes every frame up to [`SyncPoint::through`] durable. Cheap
/// to clone; usable from any thread with no lock held.
#[derive(Clone)]
pub struct SyncPoint {
    through: Timestamp,
    file: Arc<dyn SyncHandle>,
    shared: Arc<WalShared>,
}

impl std::fmt::Debug for SyncPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncPoint")
            .field("through", &self.through)
            .finish_non_exhaustive()
    }
}

impl SyncPoint {
    /// The highest timestamp appended when the point was taken.
    pub fn through(&self) -> Timestamp {
        self.through
    }

    /// Makes every frame up to [`SyncPoint::through`] durable (`sync_data` of the segment,
    /// skipped when the WAL is already synced through it) and returns `through`.
    ///
    /// # Errors
    ///
    /// `CommitOutcomeUnknown` if the sync failed or the WAL failed earlier (or concurrently):
    /// the WAL is then permanently failed, and no later sync raises its durable timestamp.
    pub fn sync(&self) -> Result<Timestamp> {
        if self.shared.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        if self.shared.durable.load(Ordering::Acquire) >= self.through.get() {
            return Ok(self.through);
        }
        self.shared.sync(self.file.as_ref(), self.through)?;
        Ok(self.through)
    }
}

/// Appends records to segments this writer created (ADR 0002; group commit, ADR 0023: frames are
/// appended unsynced and synced through [`SyncPoint`]s).
pub struct WalWriter {
    vfs: Arc<dyn Vfs>,
    segment_size: u64,
    file: Box<dyn VfsFile>,
    /// The current segment's sync handle.
    handle: Arc<dyn SyncHandle>,
    header: SegmentHeader,
    len: u64,
    frames: u64,
    /// The highest timestamp appended (the timestamp before the first segment's at create).
    appended_through: Timestamp,
    /// The size new segments are preallocated to (`None`: not preallocated).
    preallocate: Option<u64>,
    probe: Option<PhaseProbe>,
    shared: Arc<WalShared>,
    /// Encoded frame bytes appended since this writer was created (Phase 13b: the checkpoint
    /// task's WAL-volume rule); shared so it can be read without the commit section.
    appended: Arc<std::sync::atomic::AtomicU64>,
    /// The last successful append's rollover and its sync of the old segment (Phase 13b item
    /// 2a: the commit-section anatomy splits the WAL write into append and sync without another
    /// clock read).
    last: LastWrite,
}

/// What the last successful append did (measurement only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LastWrite {
    /// Duration of its `sync_data` calls in the appending thread: [`WalWriter::append`]'s
    /// sync, and a rollover's sync of the old segment ([`WalWriter::append_unsynced`]).
    pub sync: Duration,
    /// Whether it created a new segment first (rollover: old segment sync, create, header
    /// sync, directory sync).
    pub rollover: bool,
}

impl WalWriter {
    /// Creates segment `first_commit_ts` (header synced, directory synced) and writes to it.
    /// Its salt differs from the salt of the newest earlier segment with a valid header. Every
    /// record before `first_commit_ts` counts as durable (recovery replayed it from durable
    /// files).
    pub fn create(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        probe: Option<PhaseProbe>,
    ) -> Result<Self> {
        Self::create_with(vfs, first_commit_ts, segment_size, probe, false)
    }

    /// [`WalWriter::create`]; with `preallocate` (Phase 20 exit 6) every segment it creates is
    /// first written zero-filled to `segment_size` ([`Vfs::create_preallocated`]) and synced
    /// with its header, so a commit's `sync_data` does not record a size change. The reader
    /// treats the zero tail as the end of the log.
    pub fn create_with(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        probe: Option<PhaseProbe>,
        preallocate: bool,
    ) -> Result<Self> {
        let preallocate = preallocate.then_some(segment_size);
        // Leftover spares of an earlier writer are never log data.
        let spares: Vec<String> = vfs
            .list()?
            .into_iter()
            .filter(|n| n.starts_with(SPARE_PREFIX))
            .collect();
        // Tolerantly: a junk spare never fails open or recovery (finding 4).
        for name in &spares {
            let _ = vfs.remove(name);
        }
        if !spares.is_empty() {
            let _ = vfs.sync_dir();
        }
        let previous = previous_salt(vfs.as_ref(), first_commit_ts)?;
        let (file, header) = new_segment(vfs.as_ref(), first_commit_ts, previous, preallocate)?;
        let handle: Arc<dyn SyncHandle> = file.sync_handle()?.into();
        let before = Timestamp::new(first_commit_ts.get().saturating_sub(1));
        let shared = Arc::new(WalShared {
            segments: SegmentList::new(list_segments(vfs.as_ref())?),
            ..WalShared::default()
        });
        shared.durable.store(before.get(), Ordering::Release);
        Ok(Self {
            vfs,
            segment_size,
            file,
            handle,
            header,
            len: HEADER_LEN as u64,
            frames: 0,
            appended_through: before,
            preallocate,
            probe,
            shared,
            appended: Arc::default(),
            last: LastWrite::default(),
        })
    }

    /// The database's segments in memory (Phase 26): seeded by this writer's listing at
    /// create, appended at each rollover; [`crate::Checkpointer::set_segments`] hands it to
    /// cleanup.
    pub fn segment_list(&self) -> SegmentList {
        self.shared.segments.clone()
    }

    /// Encoded frame bytes appended so far (headers of new segments not counted).
    pub fn appended_bytes(&self) -> u64 {
        self.appended.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The shared counter behind [`WalWriter::appended_bytes`] (read without the writer).
    pub fn appended_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.appended.clone()
    }

    /// Replaces the phase probe.
    #[must_use]
    pub fn with_probe(mut self, probe: Option<PhaseProbe>) -> Self {
        self.probe = probe;
        self
    }

    /// Whether an earlier failure (a write, or a sync through any sync point) permanently
    /// failed the writer.
    pub fn poisoned(&self) -> bool {
        self.shared.failed()
    }

    /// Durations of this writer's `sync_data` calls, its sync points' included (measurement).
    pub fn sync_stats(&self) -> SyncStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The last successful append's sync duration and rollover (measurement).
    pub fn last_write(&self) -> LastWrite {
        self.last
    }

    /// The highest timestamp appended.
    pub fn appended_through(&self) -> Timestamp {
        self.appended_through
    }

    /// Every frame at or below it is durable (monotonic; frozen after a failure).
    pub fn synced_through(&self) -> Timestamp {
        Timestamp::new(self.shared.durable.load(Ordering::Acquire))
    }

    /// Ends the current segment cleanly (code review of Phase 20, finding 1a): if it holds
    /// frames, syncs it and starts a new, empty segment at `appended_through + 1`. A segment
    /// that is not the last one admits no tear, so the final group's frames — protected by no
    /// later frame's `synced_through` — can no longer pass as a torn group. For a clean close;
    /// recovery replaces the empty segment with its fresh one.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier failure; `CommitOutcomeUnknown` if the sync or the new
    /// segment fails (the writer is then permanently failed).
    pub fn seal(&mut self) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        if self.frames == 0 {
            return Ok(());
        }
        let next = self.appended_through.next();
        let sealed = (|| {
            self.shared
                .sync(self.handle.as_ref(), self.appended_through)?;
            self.next_segment(next)
        })();
        sealed.map_err(|_: Error| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// The current sync point: the appended-through timestamp and the current segment's handle
    /// (Phase 20 spec, "WAL").
    ///
    /// # Errors
    ///
    /// `CommitOutcomeUnknown` after a failure.
    pub fn sync_point(&self) -> Result<SyncPoint> {
        if self.shared.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        Ok(SyncPoint {
            through: self.appended_through,
            file: self.handle.clone(),
            shared: self.shared.clone(),
        })
    }

    /// Appends a record and syncs it. `Ok` means the record is durable.
    ///
    /// # Errors
    ///
    /// As [`WalWriter::append_unsynced`], and `CommitOutcomeUnknown` if the sync fails.
    pub fn append(&mut self, record: &Record) -> Result<()> {
        self.append_unsynced(record)?;
        let took = self
            .shared
            .sync(self.handle.as_ref(), self.appended_through)?;
        self.last.sync += took;
        Ok(())
    }

    /// Appends a record without syncing it (ADR 0023 decision 2.2). A rollover first syncs the
    /// old segment (raising the synced-through timestamp to its last frame), then creates the
    /// new segment. The frame carries the synced-through timestamp (from segment format 3 on).
    ///
    /// # Errors
    ///
    /// `TransactionTooLarge` (nothing written, the writer stays usable); `Poisoned` after an
    /// earlier failure (nothing written: code review of Phase 20, finding 4);
    /// `CommitOutcomeUnknown` if this write fails (the writer is then permanently failed; the
    /// frame may be partly written).
    pub fn append_unsynced(&mut self, record: &Record) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_record(record);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        self.write(&payload, record.commit_ts()).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// Starts the segment at `first_commit_ts` (the old one is synced): a preallocated spare
    /// prepared outside the commit section ([`SpareMaker`]) is renamed to the segment's name and
    /// given its header (header sync, directory sync), so no zero-fill runs on the commit path;
    /// without a spare the segment is created (and preallocated) here.
    fn next_segment(&mut self, first_commit_ts: Timestamp) -> Result<()> {
        let spare = self
            .shared
            .spare
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let (file, header) = match spare {
            // A failed rename (atomic: nothing renamed) drops the spare and falls back to the
            // inline creation (code review of 8b33d43, finding 3).
            Some(Spare { mut file, name })
                if self
                    .vfs
                    .rename(&name, &segment_name(first_commit_ts))
                    .is_ok() =>
            {
                let header =
                    fresh_header(self.vfs.as_ref(), first_commit_ts, Some(self.header.salt));
                file.append(&header.encode())?;
                file.sync()?;
                self.vfs.sync_dir()?;
                self.shared.spares_used.fetch_add(1, Ordering::Relaxed);
                (file, header)
            }
            spare => {
                if let Some(Spare { file, name }) = spare {
                    drop(file);
                    let _ = self.vfs.remove(&name);
                }
                new_segment(
                    self.vfs.as_ref(),
                    first_commit_ts,
                    Some(self.header.salt),
                    self.preallocate,
                )?
            }
        };
        self.handle = file.sync_handle()?.into();
        self.file = file;
        self.header = header;
        self.len = HEADER_LEN as u64;
        self.frames = 0;
        self.shared.segments.push(first_commit_ts);
        Ok(())
    }

    /// The maker of preallocated spare segments (`None` without preallocation).
    pub fn spare_maker(&self) -> Option<SpareMaker> {
        self.preallocate.map(|size| SpareMaker {
            vfs: self.vfs.clone(),
            size,
            shared: self.shared.clone(),
        })
    }

    /// Rollovers that used a spare segment (measurement).
    pub fn spares_used(&self) -> u64 {
        self.shared.spares_used.load(Ordering::Relaxed)
    }

    fn write(&mut self, payload: &[u8], commit_ts: Timestamp) -> Result<()> {
        let framed_len = (FRAME_HEADER + payload.len()) as u64;
        let rollover = self.frames > 0 && self.len + framed_len > self.segment_size;
        let mut synced = Duration::ZERO;
        if rollover {
            mark(self.probe.as_ref(), Phase::Rollover);
            // The old segment is synced before the new one exists (decision 5: a tear can then
            // only be in the last segment).
            synced = self
                .shared
                .sync(self.handle.as_ref(), self.appended_through)?;
            self.next_segment(commit_ts)?;
        }
        // Framed after a rollover: the CRC carries the salt of the segment it goes into.
        let framed = self.header.frame(payload, self.synced_through());
        mark(self.probe.as_ref(), Phase::Append);
        self.file.append(&framed)?;
        self.last = LastWrite {
            sync: synced,
            rollover,
        };
        self.appended_through = commit_ts;
        self.len += framed.len() as u64;
        self.frames += 1;
        self.appended
            .fetch_add(framed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// A header of this binary's format at `first_commit_ts` with a fresh salt, redrawn while it
/// equals `previous_salt`.
fn fresh_header(
    vfs: &dyn Vfs,
    first_commit_ts: Timestamp,
    previous_salt: Option<u64>,
) -> SegmentHeader {
    let mut salt = vfs.random_u64();
    while Some(salt) == previous_salt {
        salt = vfs.random_u64();
    }
    SegmentHeader::new(first_commit_ts, salt)
}

/// Prefix of the names of spare segments ([`SpareMaker`]): not segment names, so readers never
/// see them; a writer's creation removes leftovers.
pub const SPARE_PREFIX: &str = "wal-spare-";

/// A preallocated, synced, unused file waiting to become the next segment.
struct Spare {
    file: Box<dyn VfsFile>,
    name: String,
}

impl std::fmt::Debug for Spare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spare")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Prepares the next preallocated segment outside the commit section (Phase 20 item 4: the
/// zero-fill and its sync off the commit path): a background step calls [`SpareMaker::make`];
/// the writer's next rollover renames the spare to the segment's name and writes its header.
/// A spare is never log data: it is named `wal-spare-<n>.spare` (no segment name, so recovery's
/// reader never lists it), holds only zeros, and the next writer's creation (open, recovery)
/// removes leftovers. A crash after the rename leaves a segment whose header is torn or valid,
/// followed by zeros: a torn empty last segment or an empty one.
#[derive(Clone)]
pub struct SpareMaker {
    vfs: Arc<dyn Vfs>,
    size: u64,
    shared: Arc<WalShared>,
}

impl std::fmt::Debug for SpareMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpareMaker")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl SpareMaker {
    /// Whether no spare is ready (and the WAL has not failed).
    pub fn needed(&self) -> bool {
        !self.shared.failed()
            && self
                .shared
                .spare
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
    }

    /// Creates the spare if none is ready: a preallocated file of the segment size, synced,
    /// the directory synced. Returns whether it made one. Takes no lock while writing.
    ///
    /// # Errors
    ///
    /// I/O errors (the half-made spare is removed on the next writer creation).
    pub fn make(&self) -> Result<bool> {
        if !self.needed() {
            return Ok(false);
        }
        // Back off after failures (code review of 8b33d43, finding 1): skip 2^k − 1 calls after
        // the k-th consecutive failure, and stop making spares after `MAX_SPARE_FAILURES` (the
        // rollover then creates its segment inline).
        let failures = self.shared.spare_failures.load(Ordering::Relaxed);
        if failures >= MAX_SPARE_FAILURES {
            return Ok(false);
        }
        if self.shared.spare_skip.load(Ordering::Relaxed) > 0 {
            self.shared.spare_skip.fetch_sub(1, Ordering::Relaxed);
            return Ok(false);
        }
        let n = self.shared.spare_seq.fetch_add(1, Ordering::Relaxed);
        // Not `.tmp`: checkpoint cleanup deletes temporary files.
        let name = format!("{SPARE_PREFIX}{n:020}.spare");
        let made = (|| {
            let mut file = self.vfs.create_preallocated(&name, self.size)?;
            file.sync()?;
            self.vfs.sync_dir()?;
            Ok::<_, Error>(file)
        })();
        let file = match made {
            Ok(file) => {
                self.shared.spare_failures.store(0, Ordering::Relaxed);
                file
            }
            Err(e) => {
                // A partly written spare (ENOSPC during the zero-fill, a failed sync) is
                // removed at once; a failing removal is left to the next writer's creation.
                let _ = self.vfs.remove(&name);
                let k = self.shared.spare_failures.fetch_add(1, Ordering::Relaxed) + 1;
                self.shared
                    .spare_skip
                    .store((1u64 << k.min(20)) - 1, Ordering::Relaxed);
                return Err(e);
            }
        };
        let mut slot = self
            .shared
            .spare
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(Spare { file, name });
            return Ok(true);
        }
        drop(slot);
        drop(file);
        let _ = self.vfs.remove(&name);
        Ok(false)
    }

    /// Consecutive failed spare creations (0 after a success).
    pub fn failures(&self) -> u64 {
        self.shared.spare_failures.load(Ordering::Relaxed)
    }
}

/// Consecutive failed spare creations after which no spare is made any more.
pub const MAX_SPARE_FAILURES: u64 = 8;

/// Creates a segment of this binary's format with a fresh salt, redrawn while it equals
/// `previous_salt`; preallocated to `preallocate` zero bytes if given. The header (and the
/// zeros) are synced, then the directory.
fn new_segment(
    vfs: &dyn Vfs,
    first_commit_ts: Timestamp,
    previous_salt: Option<u64>,
    preallocate: Option<u64>,
) -> Result<(Box<dyn VfsFile>, SegmentHeader)> {
    let header = fresh_header(vfs, first_commit_ts, previous_salt);
    let name = segment_name(first_commit_ts);
    let mut file = match preallocate {
        Some(len) => vfs.create_preallocated(&name, len)?,
        None => vfs.create(&name)?,
    };
    file.append(&header.encode())?;
    file.sync()?;
    vfs.sync_dir()?;
    Ok((file, header))
}

/// The salt of the newest segment before `first_commit_ts` with a valid format 2, 3 or 4 header, if
/// any: the segment a new one at `first_commit_ts` follows.
fn previous_salt(vfs: &dyn Vfs, first_commit_ts: Timestamp) -> Result<Option<u64>> {
    for (ts, name) in list_segments(vfs)?.into_iter().rev() {
        if ts >= first_commit_ts {
            continue;
        }
        if let Some(h) = SegmentHeader::parse(&vfs.open(&name)?.read_at(0, HEADER_LEN)?) {
            return Ok((h.format != FORMAT_1).then_some(h.salt));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sync histogram's quantiles are within one sub-bucket (about 6 %) of the true value
    /// at every scale, and `since` subtracts an earlier snapshot.
    #[test]
    fn sync_stats_quantiles_and_deltas() {
        let mut s = SyncStats::default();
        assert_eq!(s.quantile(0.5), Duration::ZERO);
        for ns in [3u64, 15, 16, 17, 999, 50_000, 1_234_567, 9_000_000_000] {
            let mut one = SyncStats::default();
            one.record(Duration::from_nanos(ns));
            let q = one.quantile(0.5).as_nanos() as f64;
            assert!((q - ns as f64).abs() <= ns as f64 * 0.07 + 1.0, "{ns}: {q}");
        }
        for us in 1..=100 {
            s.record(Duration::from_micros(us));
        }
        let before = s.clone();
        let p50 = s.quantile(0.5).as_nanos() as f64;
        assert!((p50 - 50_000.0).abs() < 50_000.0 * 0.07, "{p50}");
        assert_eq!(s.mean(), Duration::from_nanos(50_500));
        s.record(Duration::from_millis(7));
        let delta = s.since(&before);
        assert_eq!(delta.count, 1);
        assert_eq!(delta.total, Duration::from_millis(7));
        assert!(delta.quantile(0.5) > Duration::from_micros(6_500));
    }
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use nexdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

    /// `appended_bytes` counts every encoded frame (rollovers included), not segment headers.
    #[test]
    fn appended_bytes_count_encoded_frames() {
        let vfs = SimVfs::new(3);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut w = WalWriter::create(shared, Timestamp::new(1), 300, None).unwrap();
        let counter = w.appended_counter();
        let mut expected = 0;
        for ts in 1..=6 {
            let r = rec(ts, 100);
            expected += (FRAME_HEADER + encode_record(&r).len()) as u64;
            w.append(&r).unwrap();
        }
        assert!(list_segments(&vfs).unwrap().len() > 1, "rolled over");
        assert_eq!(w.appended_bytes(), expected);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), expected);
    }

    fn rec(ts: u64, size: usize) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::ZERO,
                row_id: RowId::new(ts),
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

    /// The frame offsets of a segment's valid frames, in order.
    fn frame_offsets(data: &[u8]) -> Vec<usize> {
        let h = SegmentHeader::parse(data).unwrap();
        let mut pos = h.header_len();
        let mut out = Vec::new();
        while let Some((_, len, _)) = frame_at(data, pos, &h) {
            out.push(pos);
            pos += len;
        }
        out
    }

    /// Phase 20 (ADR 0023 decision 2): unsynced appends carry the synced-through timestamp;
    /// a sync point syncs from another handle and raises it; `append` still syncs each frame.
    #[test]
    fn unsynced_appends_and_sync_points() {
        let vfs = SimVfs::new(2);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        assert_eq!(
            (w.appended_through(), w.synced_through()),
            (Timestamp::ZERO, Timestamp::ZERO)
        );
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        assert_eq!(w.appended_through(), Timestamp::new(3));
        assert_eq!(w.synced_through(), Timestamp::ZERO);
        let (name, _) = last_segment(&vfs);
        assert_eq!(
            vfs.durable_content(&name).unwrap().len(),
            HEADER_LEN,
            "nothing synced"
        );
        let point = w.sync_point().unwrap();
        #[allow(clippy::disallowed_methods)] // ADR 0011: a real thread syncs the shared handle
        let synced = std::thread::scope(|s| s.spawn(|| point.sync()).join().unwrap());
        assert_eq!(synced, Ok(Timestamp::new(3)));
        assert_eq!(w.synced_through(), Timestamp::new(3));
        w.append_unsynced(&rec(4, 10)).unwrap();
        w.append(&rec(5, 10)).unwrap();
        assert_eq!(w.synced_through(), Timestamp::new(5));
        let data = vfs.durable_content(&name).unwrap();
        let h = SegmentHeader::parse(&data).unwrap();
        let synced: Vec<u64> = frame_offsets(&data)
            .into_iter()
            .map(|pos| frame_at(&data, pos, &h).unwrap().2.get())
            .collect();
        assert_eq!(synced, vec![0, 0, 0, 3, 3], "synced_through per frame");
        assert_eq!(w.sync_stats().count, 2);
        // An old point already covered skips its sync.
        assert_eq!(point.sync(), Ok(Timestamp::new(3)));
        assert_eq!(w.sync_stats().count, 2);
    }

    /// A rollover syncs the old segment before creating the new one, and raises the
    /// synced-through timestamp to the old segment's last frame.
    #[test]
    fn rollover_syncs_the_old_segment_first() {
        let vfs = SimVfs::new(4);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400, None).unwrap();
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append_unsynced(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        let segments = list_segments(&vfs).unwrap();
        let first = vfs.durable_content(&segments[0].1).unwrap();
        assert_eq!(
            frame_offsets(&first).len() as u64,
            ts - 2,
            "every old frame durable"
        );
        assert_eq!(w.synced_through(), Timestamp::new(ts - 2));
        assert!(w.last_write().rollover);
        for seed in 0..10 {
            assert_eq!(
                vfs.crash(seed)
                    .open(&segments[0].1)
                    .unwrap()
                    .read_all()
                    .unwrap(),
                first
            );
        }
    }

    /// Writes records 1..=n into one segment, syncing only through `synced` (the rest are an
    /// unsynced group), and returns the file system and the segment's name.
    fn group(n: u64, synced: u64) -> (SimVfs, String) {
        let vfs = SimVfs::new(9);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        for ts in 1..=n {
            w.append_unsynced(&rec(ts, 600)).unwrap();
            if ts == synced {
                w.sync_point().unwrap().sync().unwrap();
            }
        }
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        (vfs, name)
    }

    /// Damages frame `i` (0-based) of `name`'s current content, as a torn sector would.
    fn tear(vfs: &SimVfs, name: &str, i: usize) {
        let mut data = vfs.open(name).unwrap().read_all().unwrap();
        let at = frame_offsets(&data)[i] + 30;
        data[at] ^= 0xff;
        vfs.overwrite(name, data);
    }

    /// ADR 0023 decision 5: frame N + 1 torn and N + 2 valid in the last segment is a torn
    /// group (a prefix ending at N, one frame lost after the tear) when N + 2 was appended
    /// before any sync covering N + 1.
    #[test]
    fn torn_group_in_the_last_segment_is_a_prefix() {
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 1);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (timestamps(&scan), scan.torn_tail, scan.lost_after_tear),
            (vec![1], true, 1)
        );
        // Two frames after the tear.
        let (vfs, name) = group(4, 1);
        tear(&vfs, &name, 1);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.lost_after_tear), (vec![1], 2));
        // A plain torn tail loses nothing after it.
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 2);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.lost_after_tear), (vec![1, 2], 0));
    }

    /// A tear followed by a frame appended after a sync covering the torn frame is
    /// corruption (bit rot in a frame known durable), as is a valid frame repeating the torn
    /// timestamp.
    #[test]
    fn tear_of_a_synced_frame_is_corruption() {
        let (vfs, name) = group(3, 2);
        tear(&vfs, &name, 1);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
        // The frame after the tear carries the torn timestamp: not a torn group.
        let (vfs, name) = group(2, 1);
        let mut data = vfs.open(&name).unwrap().read_all().unwrap();
        let h = SegmentHeader::parse(&data).unwrap();
        let second = frame_offsets(&data)[1];
        data.truncate(second);
        data.extend_from_slice(&[0xab; 40]);
        data.extend_from_slice(&h.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// Code review of Phase 20, finding 1 (the residual window, ADR 0023 amendment): the final
    /// group of the last segment, synced with no later frame appended, has no frame whose
    /// `synced_through` covers it. Bit rot in its first frame then reads as a torn group: a
    /// prefix without the synced frames, reported as `lost_after_tear` (here the whole group;
    /// the caller sees them lost). After `seal` (a clean close) the same damage is corruption.
    #[test]
    fn bit_rot_in_the_final_synced_group_is_reported_and_seal_closes_the_window() {
        let damage = |vfs: &SimVfs, name: &str| {
            let mut data = vfs.durable_content(name).unwrap();
            let at = frame_offsets(&data)[0] + FRAME_HEADER + 5;
            data[at] ^= 0x01;
            vfs.overwrite(name, data);
        };
        let vfs = SimVfs::new(13);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        assert_eq!(w.sync_point().unwrap().sync(), Ok(Timestamp::new(3)));
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        damage(&vfs, &name);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (scan.entries.len(), scan.torn_tail, scan.lost_after_tear),
            (0, true, 2),
            "the residual window: reported, not detected as corruption"
        );
        // The same group, then a clean close: the segment is no longer the last one.
        let vfs = SimVfs::new(13);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        for ts in 1..=3 {
            w.append_unsynced(&rec(ts, 10)).unwrap();
        }
        w.seal().unwrap();
        assert_eq!(w.synced_through(), Timestamp::new(3));
        assert_eq!(list_segments(&vfs).unwrap().len(), 2);
        w.seal().unwrap();
        assert_eq!(
            list_segments(&vfs).unwrap().len(),
            2,
            "an empty segment stays"
        );
        let name = list_segments(&vfs).unwrap()[0].1.clone();
        damage(&vfs, &name);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// A handle that counts overlapping `sync_data` calls and fails the first one.
    struct Overlap {
        active: AtomicU64,
        max: AtomicU64,
        calls: AtomicU64,
    }

    impl SyncHandle for Overlap {
        fn sync_data(&self) -> Result<()> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            #[allow(clippy::disallowed_methods)] // ADR 0011: real threads race on the handle
            std::thread::sleep(Duration::from_millis(2));
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(Error::Io {
                    op: "sync_data",
                    file: String::new(),
                    message: "EIO".to_owned(),
                })
            } else {
                Ok(())
            }
        }
    }

    /// Code review of Phase 20, finding 2: syncs of one WAL never overlap (a concurrent
    /// `fdatasync` could succeed after another consumed the error), and once one failed no
    /// later sync raises `durable`.
    #[test]
    fn syncs_are_serialized_and_a_failure_is_final() {
        let shared = Arc::new(WalShared::default());
        let file = Arc::new(Overlap {
            active: AtomicU64::new(0),
            max: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        });
        let point = |t| SyncPoint {
            through: Timestamp::new(t),
            file: file.clone(),
            shared: shared.clone(),
        };
        let results: Vec<Result<Timestamp>> = {
            #[allow(clippy::disallowed_methods)] // ADR 0011: real threads race on the handle
            std::thread::scope(|scope| {
                let handles: Vec<_> = (1..=4)
                    .map(|t| {
                        let p = point(t);
                        scope.spawn(move || p.sync())
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        };
        assert_eq!(
            file.max.load(Ordering::SeqCst),
            1,
            "no overlapping sync_data"
        );
        assert!(results.iter().all(Result::is_err), "{results:?}");
        assert!(shared.failed());
        assert_eq!(shared.durable.load(Ordering::SeqCst), 0);
    }

    /// Phase 20 exit 6: preallocated segments are full-size zero-filled files from creation;
    /// frames overwrite the zeros; the zero tail reads as the end of the log in the last and in
    /// earlier segments; a torn group inside the zeros is still a torn group; unsynced frames
    /// may tear across a crash, synced ones survive.
    #[test]
    fn preallocated_segments_read_their_zero_tail_as_the_end() {
        let vfs = SimVfs::new(17);
        let size = 800;
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, None, true)
                .unwrap();
        let first = list_segments(&vfs).unwrap()[0].1.clone();
        assert_eq!(
            vfs.durable_content(&first).unwrap().len(),
            size as usize,
            "synced zeros"
        );
        for ts in 1..=12 {
            w.append(&rec(ts, 100)).unwrap();
        }
        let segments = list_segments(&vfs).unwrap();
        assert!(segments.len() > 2, "rolled over: {segments:?}");
        for (_, n) in &segments {
            assert_eq!(vfs.durable_content(n).unwrap().len(), size as usize, "{n}");
        }
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..=12).collect::<Vec<_>>());
        assert!(!scan.torn_tail, "a zero tail is a clean end");
        // Unsynced frames in the zeros: a crash keeps a prefix (possibly a torn group).
        for ts in 13..=15 {
            w.append_unsynced(&rec(ts, 100)).unwrap();
        }
        let mut lengths = std::collections::BTreeSet::new();
        for seed in 0..30 {
            let crashed = vfs.crash(seed);
            let scan = read_wal(&crashed, Timestamp::ZERO).unwrap();
            let got = timestamps(&scan);
            assert_eq!(
                got,
                (1..=got.len() as u64).collect::<Vec<_>>(),
                "seed {seed}"
            );
            assert!(got.len() >= 12, "synced frames survive: seed {seed}");
            lengths.insert(got.len());
        }
        assert!(
            lengths.len() > 1,
            "unsynced frames may be lost: {lengths:?}"
        );
        // Torn group in a preallocated last segment.
        let last = list_segments(&vfs).unwrap().last().unwrap().1.clone();
        let mut data = Vfs::open(&vfs, &last).unwrap().read_all().unwrap();
        let offsets = frame_offsets(&data);
        let torn = offsets[offsets.len() - 2];
        data[torn + 30] ^= 0xff;
        vfs.overwrite(&last, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((scan.torn_tail, scan.lost_after_tear), (true, 1));
        assert_eq!(timestamps(&scan).last(), Some(&13));
    }

    /// Phase 20 item 4: a spare preallocated segment made outside the writer becomes the next
    /// segment at rollover (renamed, header written); spares are never read as log data, and a
    /// new writer removes leftovers. A halt at any operation of a rollover from a spare,
    /// followed by a crash, leaves a WAL that reads as a dense prefix.
    #[test]
    fn spare_segments_become_the_next_segment() {
        let size = 800;
        let vfs = SimVfs::new(23);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, None, true)
                .unwrap();
        let maker = w.spare_maker().unwrap();
        assert!(maker.needed());
        assert!(maker.make().unwrap());
        assert!(
            !maker.needed() && !maker.make().unwrap(),
            "one spare at a time"
        );
        let spare = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.starts_with(SPARE_PREFIX))
            .unwrap();
        assert_eq!(vfs.durable_content(&spare).unwrap(), vec![0; size as usize]);
        assert_eq!(
            list_segments(&vfs).unwrap().len(),
            1,
            "a spare is no segment"
        );
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert_eq!(w.spares_used(), 1);
        assert!(
            !vfs.list()
                .unwrap()
                .iter()
                .any(|n| n.starts_with(SPARE_PREFIX))
        );
        assert!(maker.needed());
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..ts).collect::<Vec<_>>());
        // A leftover spare is removed by the next writer.
        assert!(maker.make().unwrap());
        drop(w);
        let w = WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(ts), size, None, true)
            .unwrap();
        assert!(
            !vfs.list()
                .unwrap()
                .iter()
                .any(|n| n.starts_with(SPARE_PREFIX))
        );
        drop(w);
        // Crash at every operation of appends that roll over onto a spare.
        let run = |halt: Option<u64>| {
            let vfs = SimVfs::new(29);
            let mut w =
                WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, None, true)
                    .unwrap();
            for ts in 1..=3 {
                w.append(&rec(ts, 100)).unwrap();
            }
            w.spare_maker().unwrap().make().unwrap();
            let start = vfs.ops();
            if let Some(k) = halt {
                vfs.halt_after(k);
            }
            for ts in 4..=12 {
                if w.append(&rec(ts, 100)).is_err() {
                    break;
                }
            }
            (vfs.clone(), vfs.ops() - start)
        };
        let (_, total) = run(None);
        for k in 0..=total {
            let (vfs, _) = run(Some(k));
            for seed in 0..4 {
                let crashed = vfs.crash(seed);
                let scan = read_wal(&crashed, Timestamp::ZERO)
                    .unwrap_or_else(|e| panic!("halt {k}, seed {seed}: {e:?}"));
                let got = timestamps(&scan);
                assert_eq!(got, (1..=got.len() as u64).collect::<Vec<_>>());
                assert!(got.len() >= 3, "synced frames survive");
            }
        }
    }

    /// Code review of 8b33d43, findings 1 and 3: a failing spare creation leaves no file and
    /// backs off (a bounded number of attempts, then none); a spare whose rename fails is
    /// dropped and the rollover creates its segment inline without failing the WAL.
    #[test]
    fn failed_spares_leave_no_files_and_back_off() {
        let size = 800;
        let vfs = SimVfs::new(37);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, None, true)
                .unwrap();
        let maker = w.spare_maker().unwrap();
        let spares = |vfs: &SimVfs| {
            vfs.list()
                .unwrap()
                .into_iter()
                .filter(|n| n.starts_with(SPARE_PREFIX))
                .count()
        };
        vfs.fail_syncs(1.0);
        let before = vfs.appended_bytes(SPARE_PREFIX);
        for _ in 0..10_000 {
            let _ = maker.make();
        }
        let attempts = (vfs.appended_bytes(SPARE_PREFIX) - before) / size;
        assert_eq!(attempts, MAX_SPARE_FAILURES, "bounded attempts, then none");
        assert_eq!(spares(&vfs), 0, "no leftover spare");
        vfs.clear_faults();
        assert!(!maker.make().unwrap(), "stopped after the failures");
        // The rollovers create their segments inline.
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 3 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert_eq!(w.spares_used(), 0);
        // A spare whose rename fails (removed behind the writer's back) is dropped.
        let vfs = SimVfs::new(41);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, None, true)
                .unwrap();
        assert!(w.spare_maker().unwrap().make().unwrap());
        let name = vfs
            .list()
            .unwrap()
            .into_iter()
            .find(|n| n.starts_with(SPARE_PREFIX))
            .unwrap();
        vfs.remove(&name).unwrap();
        let mut ts = 1;
        while list_segments(&vfs).unwrap().len() < 2 {
            w.append(&rec(ts, 100)).unwrap();
            ts += 1;
        }
        assert!(!w.poisoned());
        assert_eq!(w.spares_used(), 0);
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            (1..ts).collect::<Vec<_>>()
        );
    }

    /// The torn-group pattern in a segment that is not the last one is corruption.
    #[test]
    fn torn_group_in_an_earlier_segment_is_corruption() {
        let (vfs, name) = group(3, 1);
        tear(&vfs, &name, 1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20, None).unwrap();
        w.append(&rec(4, 10)).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// After a failed sync no later sync raises the synced-through timestamp, through any
    /// sync point, even when the device would now succeed.
    #[test]
    fn no_durable_rise_after_a_sync_failure() {
        let vfs = SimVfs::new(3);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append_unsynced(&rec(2, 10)).unwrap();
        let earlier = w.sync_point().unwrap();
        w.append_unsynced(&rec(3, 10)).unwrap();
        let point = w.sync_point().unwrap();
        vfs.fail_syncs(1.0);
        assert_eq!(point.sync(), Err(Error::CommitOutcomeUnknown));
        vfs.clear_faults();
        assert_eq!(point.sync(), Err(Error::CommitOutcomeUnknown));
        assert_eq!(earlier.sync(), Err(Error::CommitOutcomeUnknown));
        assert_eq!(w.append_unsynced(&rec(4, 10)), Err(Error::Poisoned));
        assert!(w.poisoned());
        assert_eq!(w.synced_through(), Timestamp::new(1));
    }

    /// Phase 20 (decision D2): a format 2 segment that must be read is refused.
    #[test]
    fn format_2_segments_are_refused() {
        let vfs = SimVfs::new(1);
        crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], FORMAT_2, 0, None).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::Unsupported { message }) if message.contains("WAL format 2")
        ));
        // Covered by the replay start, it is skipped unread.
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20, None).unwrap();
        w.append(&rec(3, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
            vec![3]
        );
    }

    /// Phase 22 (decision D2): a format 3 segment (payload format 2, before Phase 22) that must
    /// be read is refused, and covered by the replay start, it is skipped unread.
    #[test]
    fn format_3_segments_are_refused() {
        let vfs = SimVfs::new(1);
        crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], FORMAT_3, 0, None).unwrap();
        match read_wal(&vfs, Timestamp::ZERO) {
            Err(Error::Unsupported { message }) => assert_eq!(
                message,
                format!(
                    "{}: {FORMAT_3_UNSUPPORTED}",
                    segment_name(Timestamp::new(1))
                )
            ),
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert!(FORMAT_3_UNSUPPORTED.contains("a database written before Phase 22"));
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20, None).unwrap();
        w.append(&rec(3, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
            vec![3]
        );
        // A format 3 segment after a format 6 one is corruption, as any older format is.
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], SEGMENT_FORMAT, 0, None).unwrap();
        crate::testing::write_segment(&vfs, &[rec(2, 10)], FORMAT_3, 0, None).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { reason, .. }) if reason.contains("format 3 segment after a format 6")
        ));
    }

    /// Phase 23 (decision D2): a format 4 segment (payload format 3, before Phase 23) that must
    /// be read is refused, and covered by the replay start, it is skipped unread.
    #[test]
    fn format_4_segments_are_refused() {
        let vfs = SimVfs::new(1);
        crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], FORMAT_4, 0, None).unwrap();
        match read_wal(&vfs, Timestamp::ZERO) {
            Err(Error::Unsupported { message }) => assert_eq!(
                message,
                format!(
                    "{}: {FORMAT_4_UNSUPPORTED}",
                    segment_name(Timestamp::new(1))
                )
            ),
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert!(FORMAT_4_UNSUPPORTED.contains("a database written before Phase 23"));
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20, None).unwrap();
        w.append(&rec(3, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
            vec![3]
        );
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], SEGMENT_FORMAT, 0, None).unwrap();
        crate::testing::write_segment(&vfs, &[rec(2, 10)], FORMAT_4, 0, None).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { reason, .. }) if reason.contains("format 4 segment after a format 6")
        ));
    }

    /// Phase 24b (decision D2): a format 5 segment (payload format 4, before Phase 24b) that must
    /// be read is refused, covered by the replay start it is skipped unread, and after a format
    /// 6 segment it is corruption.
    #[test]
    fn format_5_segments_are_refused() {
        let vfs = SimVfs::new(1);
        crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], FORMAT_5, 0, None).unwrap();
        match read_wal(&vfs, Timestamp::ZERO) {
            Err(Error::Unsupported { message }) => assert_eq!(
                message,
                format!(
                    "{}: {FORMAT_5_UNSUPPORTED}",
                    segment_name(Timestamp::new(1))
                )
            ),
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert!(FORMAT_5_UNSUPPORTED.contains("a database written before Phase 24b"));
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20, None).unwrap();
        w.append(&rec(3, 10)).unwrap();
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
            vec![3]
        );
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], SEGMENT_FORMAT, 0, None).unwrap();
        crate::testing::write_segment(&vfs, &[rec(2, 10)], FORMAT_5, 0, None).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { reason, .. }) if reason.contains("format 5 segment after a format 6")
        ));
    }

    /// Phase 24b (exit 4, review round 1 L1 and round 2 M1): a segment of a newer binary (a
    /// valid header CRC under format 6's layout, format byte 7) and a CRC-valid frame of payload
    /// format 6 are refused with `Unsupported`; a torn last segment whose format byte is high
    /// but whose header CRC is invalid keeps the torn-header handling.
    #[test]
    fn newer_formats_are_refused_and_torn_headers_stay_torn() {
        // Format 7, a valid header: refused, whatever follows it.
        for tail in [vec![0u8; 40], vec![1u8; 40]] {
            let vfs = SimVfs::new(1);
            let mut bytes = SegmentHeader {
                format: 7,
                ..SegmentHeader::new(Timestamp::new(1), 9)
            }
            .encode();
            bytes.extend_from_slice(&tail);
            let mut f = vfs.create(&segment_name(Timestamp::new(1))).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            match read_wal(&vfs, Timestamp::ZERO) {
                Err(Error::Unsupported { message }) => assert!(
                    message.contains("WAL format 7, written by a newer binary"),
                    "{message}"
                ),
                other => panic!("expected Unsupported, got {other:?}"),
            }
            // Review of items 2–3: a directory holding it holds data (no create deletes it).
            assert!(crate::checkpoint::holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        }
        // A newer segment holds data: `Engine::create` (`holds_data`) never deletes it.
        let newer = SegmentHeader {
            format: 7,
            ..SegmentHeader::new(Timestamp::new(1), 9)
        }
        .encode();
        let mut zeros = newer.clone();
        zeros.extend_from_slice(&[0; 40]);
        assert!(segment_holds_data(&newer) && segment_holds_data(&zeros));
        // A high format byte under an invalid header CRC, then zeros: a torn last segment.
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], SEGMENT_FORMAT, 0, None).unwrap();
        let mut torn = SegmentHeader {
            format: 7,
            ..SegmentHeader::new(Timestamp::new(2), 9)
        }
        .encode();
        torn[24] ^= 1;
        torn.extend_from_slice(&[0; 40]);
        let mut f = vfs.create(&segment_name(Timestamp::new(2))).unwrap();
        f.append(&torn).unwrap();
        f.sync().unwrap();
        assert!(!segment_holds_data(&torn), "a torn header holds no data");
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::ZERO).unwrap()),
            vec![1]
        );
        // Payload format 7 in a valid format 6 frame: refused.
        let vfs = SimVfs::new(3);
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let mut payload = encode_record(&rec(1, 10));
        payload[0] = FORMAT_VERSION + 1;
        let mut bytes = header.encode();
        bytes.extend_from_slice(&header.frame(&payload, Timestamp::ZERO));
        let mut f = vfs.create(&segment_name(Timestamp::new(1))).unwrap();
        f.append(&bytes).unwrap();
        f.sync().unwrap();
        match read_wal(&vfs, Timestamp::ZERO) {
            Err(Error::Unsupported { message }) => assert!(
                message.contains("record payload format 7, written by a newer binary"),
                "{message}"
            ),
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    /// Phase 25b (exit 11): a CRC-valid frame that does not decode is corruption, never a tear,
    /// even as the last frame: a payload format 5 record (Phase 24b's and 25a's, which a v6
    /// manifest refuses first) and a catalog record with change tag 1 or 7 (a column
    /// projection's create or drop) in payload format 6.
    #[test]
    fn crc_valid_frames_that_do_not_decode_are_corruption() {
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let mut older = crate::codec::encode_record_as(&rec(2, 10), crate::codec::PAYLOAD_FORMAT_5);
        assert_eq!(older[0], 5);
        let catalog = |tag: u8| {
            let mut p = vec![FORMAT_VERSION, KIND_CATALOG, KIND_VERSION];
            p.extend_from_slice(&2u64.to_le_bytes());
            p.extend_from_slice(&1u64.to_le_bytes());
            p.push(tag);
            p.extend_from_slice(&0u32.to_le_bytes());
            p
        };
        for (payload, reason) in [
            (
                std::mem::take(&mut older),
                "payload format 5 (before Phase 25b) is no longer read",
            ),
            (catalog(1), "invalid catalog change tag 1"),
            (catalog(7), "invalid catalog change tag 7"),
        ] {
            let vfs = SimVfs::new(4);
            let mut bytes = header.encode();
            bytes.extend_from_slice(&header.frame(&encode_record(&rec(1, 10)), Timestamp::ZERO));
            bytes.extend_from_slice(&header.frame(&payload, Timestamp::ZERO));
            let mut f = vfs.create(&segment_name(Timestamp::new(1))).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            match read_wal(&vfs, Timestamp::ZERO) {
                Err(Error::WalCorrupted { reason: r, .. }) => {
                    assert!(r.contains(reason), "{r}");
                }
                other => panic!("{reason}: expected WalCorrupted, got {other:?}"),
            }
        }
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

    /// The segment iterator yields one segment at a time (covered ones skipped unread) whose
    /// entries concatenate to `read_wal`'s; the loss scan counts the frames of the segments not
    /// yet returned.
    #[test]
    fn segment_iterator_and_frame_count() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let mut reader = WalReader::new(&vfs, Timestamp::new(6)).unwrap();
        let mut seen = Vec::new();
        let mut first = None;
        while let Some(s) = reader.next_segment().unwrap() {
            assert!(!s.torn_tail);
            assert_eq!(segment_name(s.first_commit_ts), s.name);
            first.get_or_insert(s.first_commit_ts);
            seen.extend(s.entries.iter().map(|e| e.record.commit_ts().get()));
        }
        assert_eq!(seen, (7..=10).collect::<Vec<_>>());
        assert!(first.unwrap() > segments[0].0, "covered segments skipped");
        let mut reader = WalReader::new(&vfs, Timestamp::ZERO).unwrap();
        let s = reader.next_segment().unwrap().unwrap();
        let rest = reader.count_remaining_frames().unwrap();
        assert_eq!(
            rest,
            (10 - s.entries.len() as u64, Some(Timestamp::new(10)))
        );
        assert_eq!(
            reader.next_segment().unwrap(),
            None,
            "nothing after the scan"
        );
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
        read_wal(&vfs, after).unwrap();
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
        // The failure is permanent (ADR 0023 decision 2.3): appends (nothing written:
        // `Poisoned`, code review finding 4) and sync points.
        assert_eq!(w.append(&rec(3, 10)), Err(Error::Poisoned));
        assert_eq!(w.append_unsynced(&rec(3, 10)), Err(Error::Poisoned));
        assert_eq!(w.sync_point().unwrap_err(), Error::CommitOutcomeUnknown);
        assert_eq!(w.synced_through(), Timestamp::new(1));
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
        // Phase 20: a zero tail is the end of the log (preallocated segments), not a tear.
        assert_eq!(
            (timestamps(&scan), scan.torn_tail),
            (vec![1, 2, 3], false),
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
        let header = SegmentHeader::parse(&data).unwrap();
        data.extend_from_slice(&header.frame(&encode_record(&rec(3, 10)), Timestamp::ZERO));
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn invalid_frames() {
        let h = SegmentHeader::new(Timestamp::new(1), 42);
        let payload = encode_record(&rec(1, 10));
        let good = h.frame(&payload, Timestamp::ZERO);
        assert!(frame_at(&good, 0, &h).is_some());
        let mut zero_len = good.clone();
        zero_len[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(frame_at(&zero_len, 0, &h).is_none());
        let mut huge = good.clone();
        huge[..4].copy_from_slice(&(MAX_RECORD as u32 + 1).to_le_bytes());
        assert!(frame_at(&huge, 0, &h).is_none());
        let undecodable = h.frame(&[9, 9, 9], Timestamp::ZERO); // valid CRC, unknown format version
        assert!(frame_at(&undecodable, 0, &h).is_none());
        assert!(frame_at(&good[..good.len() - 1], 0, &h).is_none());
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
        f.append(&SegmentHeader::new(Timestamp::ZERO, 1).encode())
            .unwrap();
        f.append(&[1, 2, 3]).unwrap();
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// A torn in-flight frame whose payload embeds a frame for the next timestamp, framed with
    /// `inner`'s salt (the outer frame's header sector was lost).
    fn embed_in_torn_tail(vfs: &SimVfs, inner: impl Fn(u64) -> SegmentHeader) {
        let (name, mut data) = last_segment(vfs);
        let header = SegmentHeader::parse(&data).unwrap();
        let inner = inner(header.salt);
        // Find an inner frame for timestamp 2 made only of ASCII bytes, so it fits in a Text.
        let inner = (0u64..)
            .map(|txn| {
                let mut r = rec(2, 1);
                if let Record::Commit(c) = &mut r {
                    c.txn_id = TxnId::new(txn);
                }
                inner.frame(&encode_record(&r), Timestamp::ZERO)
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
        let mut torn = header.frame(&encode_record(&outer), Timestamp::ZERO);
        torn[..8].fill(0);
        data.extend_from_slice(&torn);
        vfs.overwrite(&name, data);
    }

    /// Phase 9 exit criterion 2 (closes the Phase 1 known limitation): a frame built with
    /// another salt and embedded in user data is not valid in the segment, so the database
    /// recovers.
    #[test]
    fn embedded_frame_in_torn_tail_recovers() {
        let (vfs, _) = setup(1 << 20, 1);
        embed_in_torn_tail(&vfs, |salt| {
            SegmentHeader::new(Timestamp::new(1), salt.wrapping_add(1))
        });
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((timestamps(&scan), scan.torn_tail), (vec![1], true));
        // Only a frame with the segment's own salt (unknown to a writer of user data) is valid
        // there; it is still reported as corruption.
        let (vfs, _) = setup(1 << 20, 1);
        embed_in_torn_tail(&vfs, |salt| SegmentHeader::new(Timestamp::new(1), salt));
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn format_2_header_layout() {
        let h = SegmentHeader::new(Timestamp::new(7), 0x0102_0304_0506_0708);
        let bytes = h.encode();
        // Formats 3 to 6 keep format 2's header layout (only the format byte differs).
        let mut expected = b"NXWAL\0\0\x06".to_vec();
        expected.extend_from_slice(&7u64.to_le_bytes());
        expected.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let crc = crc32c::crc32c(&expected);
        expected.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(bytes, expected);
        assert_eq!((bytes.len(), h.header_len()), (HEADER_LEN, HEADER_LEN));
        assert_eq!(SegmentHeader::parse(&bytes), Some(h));
        for cut in 0..bytes.len() {
            assert_eq!(SegmentHeader::parse(&bytes[..cut]), None, "cut {cut}");
        }
        for i in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[i] ^= 0x10;
            assert_eq!(SegmentHeader::parse(&flipped), None, "byte {i}");
        }
        // Format 1: 16 bytes, no salt, no checksum.
        let mut v1 = b"NXWAL\0\0\x01".to_vec();
        v1.extend_from_slice(&7u64.to_le_bytes());
        let h1 = SegmentHeader::parse(&v1).unwrap();
        assert_eq!(
            (h1.format, h1.first_commit_ts, h1.salt),
            (1, Timestamp::new(7), 0)
        );
        assert_eq!((h1.header_len(), h1.encode()), (HEADER_LEN_V1, v1.clone()));
        v1[7] = 6;
        assert_eq!(SegmentHeader::parse(&v1), None, "unknown format byte");
        // Formats 2 to 4 parse (to be refused by the reader).
        for (format, payload) in [
            (FORMAT_2, PAYLOAD_FORMAT_2),
            (FORMAT_3, PAYLOAD_FORMAT_2),
            (FORMAT_4, PAYLOAD_FORMAT_3),
        ] {
            let mut old = bytes.clone();
            old[7] = format;
            let crc = crc32c::crc32c(&old[..24]);
            old[24..].copy_from_slice(&crc.to_le_bytes());
            let h = SegmentHeader::parse(&old).unwrap();
            assert_eq!(h.format, format);
            assert_eq!(h.record_format(), payload);
        }
        assert_eq!(h.record_format(), FORMAT_VERSION);
    }

    #[test]
    fn frame_crc_mixes_in_the_salt() {
        let payload = encode_record(&rec(1, 10));
        let h = SegmentHeader::new(Timestamp::new(1), 99);
        let framed = h.frame(&payload, Timestamp::new(0x55));
        let len = (payload.len() as u32).to_le_bytes();
        let mut covered = 99u64.to_le_bytes().to_vec();
        covered.extend_from_slice(&len);
        covered.extend_from_slice(&0x55u64.to_le_bytes());
        covered.extend_from_slice(&payload);
        assert_eq!(framed[..4], len);
        assert_eq!(framed[4..8], crc32c::crc32c(&covered).to_le_bytes());
        assert_eq!(framed[8..16], 0x55u64.to_le_bytes(), "synced_through");
        assert_eq!(framed[16..], payload[..]);
        assert_eq!(
            frame_at(&framed, 0, &h).map(|f| f.2),
            Some(Timestamp::new(0x55))
        );
        // A changed `synced_through` fails the CRC.
        let mut changed = framed.clone();
        changed[8] ^= 1;
        assert!(frame_at(&changed, 0, &h).is_none());
        // The same frame in a segment with another salt is invalid.
        assert!(frame_at(&framed, 0, &h).is_some());
        let other = SegmentHeader::new(Timestamp::new(1), 100);
        assert!(frame_at(&framed, 0, &other).is_none());
        // Format 1 frames carry no salt.
        let v1 = SegmentHeader {
            format: FORMAT_1,
            ..h
        };
        let mut unsalted = len.to_vec();
        unsalted.extend_from_slice(&payload);
        assert_eq!(
            v1.frame(&payload, Timestamp::ZERO)[4..8],
            crc32c::crc32c(&unsalted).to_le_bytes()
        );
    }

    #[test]
    fn frame_copied_into_another_segment_is_invalid() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let first = vfs.durable_content(&segments[0].1).unwrap();
        let (name, mut data) = last_segment(&vfs);
        // The next record, framed for the first segment (with its salt) and appended to the
        // last one: not a valid frame there.
        let header = SegmentHeader::parse(&data).unwrap();
        let ts = read_wal(&vfs, Timestamp::ZERO).unwrap().entries.len() as u64 + 1;
        let copied = SegmentHeader::parse(&first)
            .unwrap()
            .frame(&encode_record(&rec(ts, 100)), Timestamp::ZERO);
        assert!(frame_at(&copied, 0, &header).is_none());
        data.extend_from_slice(&copied);
        vfs.overwrite(&name, data);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(scan.entries.len() as u64, ts - 1);
        assert!(scan.torn_tail, "an invalid frame at the end is a torn tail");
    }

    #[test]
    fn flipped_salt_bit_with_frames_after_it_is_corruption() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[20] ^= 0x01; // inside the salt
        vfs.overwrite(&name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { offset: 0, .. })
        ));
    }

    #[test]
    fn torn_format_2_headers() {
        // A header cut anywhere, or zeroed, followed only by zeros: a torn empty segment.
        let header = SegmentHeader::new(Timestamp::new(2), 5).encode();
        for (cut, zeros) in [(0, 0), (5, 0), (20, 0), (27, 0), (20, 700), (0, 28)] {
            let (vfs, _) = setup(1 << 20, 1);
            let mut data = header[..cut].to_vec();
            data.extend(std::iter::repeat_n(0, zeros));
            vfs.create(&segment_name(Timestamp::new(2)))
                .unwrap()
                .append(&data)
                .unwrap();
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (timestamps(&scan), scan.torn_tail),
                (vec![1], true),
                "cut {cut} zeros {zeros}"
            );
        }
        // A header with a bad checksum followed by zeros is torn too; followed by a non-zero
        // byte it is corruption.
        for (tail, corrupt) in [(0u8, false), (1, true)] {
            let (vfs, _) = setup(1 << 20, 1);
            let mut data = header.clone();
            data[25] ^= 0xff;
            data.extend_from_slice(&[0, 0, tail, 0]);
            vfs.create(&segment_name(Timestamp::new(2)))
                .unwrap()
                .append(&data)
                .unwrap();
            assert_eq!(read_wal(&vfs, Timestamp::ZERO).is_err(), corrupt);
        }
    }

    #[test]
    fn invalid_header_of_a_non_last_segment_is_corruption() {
        let (vfs, _) = setup(400, 10);
        let segments = list_segments(&vfs).unwrap();
        let name = &segments[segments.len() - 2].1;
        let mut data = vfs.durable_content(name).unwrap();
        data[24] ^= 1; // header_crc
        vfs.overwrite(name, data);
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { offset: 0, .. })
        ));
    }

    #[test]
    fn segment_holds_data_uses_the_header() {
        let (vfs, _) = setup(1 << 20, 2);
        let (_, data) = last_segment(&vfs);
        assert!(segment_holds_data(&data));
        let header = SegmentHeader::parse(&data).unwrap();
        let mut resalted = SegmentHeader::new(header.first_commit_ts, header.salt ^ 4).encode();
        resalted.extend_from_slice(&data[HEADER_LEN..]);
        assert!(!segment_holds_data(&resalted), "frames of another salt");
        assert!(!segment_holds_data(&data[..HEADER_LEN]), "header only");
        assert!(!segment_holds_data(&data[..20]), "torn header");
        let mut zeros = data[..20].to_vec();
        zeros.resize(600, 0);
        assert!(!segment_holds_data(&zeros), "torn header followed by zeros");
    }

    #[test]
    fn invalid_header_with_bytes_after_it_holds_data() {
        let (vfs, _) = setup(1 << 20, 2);
        let (_, data) = last_segment(&vfs);
        for at in [0, 7, 10, 20, 25] {
            let mut bad = data.clone();
            bad[at] ^= 0x10;
            assert!(SegmentHeader::parse(&bad).is_none(), "byte {at}");
            assert!(segment_holds_data(&bad), "byte {at}");
        }
        assert!(
            segment_holds_data(&data[HEADER_LEN - 1..]),
            "misaligned bytes"
        );
        // A torn header with a single non-zero byte after the header area.
        let mut torn = data[..20].to_vec();
        torn.resize(600, 0);
        torn[300] = 1;
        assert!(segment_holds_data(&torn));
    }

    #[test]
    fn format_byte_corrupted_to_1_is_corruption() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[7] = FORMAT_1;
        assert!(segment_holds_data(&data));
        vfs.overwrite(&name, data.clone());
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { offset: 7, .. })
        ));
        // Header only: still corruption, not a torn empty segment.
        vfs.overwrite(&name, data[..HEADER_LEN].to_vec());
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { offset: 7, .. })
        ));
        // A genuine format 1 segment is not mistaken for one: it is refused as WAL format 1
        // (Phase 19).
        let vfs = SimVfs::new(1);
        write_format_1(&vfs, 1, &[rec(1, 100), rec(2, 100)]);
        let (_, data) = last_segment(&vfs);
        assert!(!disguised_format_2(&data));
        assert!(is_format_1_segment(&data));
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::Unsupported { message }) if message.contains("WAL format 1"))
        );
    }

    #[test]
    fn pre_filter_offsets_per_format() {
        for format in [FORMAT_1, SEGMENT_FORMAT] {
            let h = SegmentHeader {
                format,
                ..SegmentHeader::new(Timestamp::new(1), 3)
            };
            let framed = h.frame(
                &crate::codec::encode_record_as(&rec(5, 1), h.record_format()),
                Timestamp::ZERO,
            );
            let fh = h.frame_header_len();
            let ts_at = fh + if format == FORMAT_1 { 2 } else { 3 };
            assert_eq!(
                framed[ts_at..ts_at + 8],
                5u64.to_le_bytes(),
                "format {format}"
            );
            assert!(plausible_frame(&framed, 0, Timestamp::new(4), &h));
            assert!(
                !plausible_frame(&framed, 0, Timestamp::new(5), &h),
                "not after 5"
            );
            // Phase 19: a format 1 payload is no longer decoded.
            assert_eq!(frame_at(&framed, 0, &h).is_some(), format != FORMAT_1);
            // Every pre-filtered byte matters. In format 6 a payload format byte of 5 (Phases
            // 24b and 25a) or above 6 (a newer binary's) passes (review of B4, M1); 4 does not.
            for (i, value) in [
                (fh, 4),     // payload format
                (fh + 1, 9), // kind
                (fh + 2, 9), // kind_version (record format 2) or commit_ts byte 0
            ] {
                let mut bad = framed.clone();
                bad[i] = value;
                let filtered = !plausible_frame(&bad, 0, Timestamp::new(4), &h);
                let ts_byte = format == FORMAT_1 && i == fh + 2;
                assert_eq!(filtered, !ts_byte, "format {format} byte {i}");
            }
            for value in [PAYLOAD_FORMAT_5, FORMAT_VERSION + 1, 9] {
                let mut other = framed.clone();
                other[fh] = value;
                let passes = plausible_frame(&other, 0, Timestamp::new(4), &h);
                assert_eq!(
                    passes,
                    format == SEGMENT_FORMAT,
                    "format {format} payload {value}"
                );
            }
            let other = SegmentHeader {
                format: if format == FORMAT_1 {
                    SEGMENT_FORMAT
                } else {
                    FORMAT_1
                },
                ..h
            };
            assert!(!plausible_frame(&framed, 0, Timestamp::ZERO, &other));
            let min = if format == FORMAT_1 { 10 } else { 11 };
            assert!(!plausible_frame(
                &framed[..fh + min - 1],
                0,
                Timestamp::ZERO,
                &h
            ));
        }
    }

    /// A `Vfs` whose random source returns scripted values.
    struct ScriptedRandom {
        vfs: SimVfs,
        values: std::sync::Mutex<Vec<u64>>,
    }

    impl Vfs for ScriptedRandom {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.vfs.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.vfs.open(name)
        }
        fn list(&self) -> Result<Vec<String>> {
            self.vfs.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.vfs.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.vfs.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.vfs.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.values.lock().unwrap().remove(0)
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.vfs.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.vfs.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn crate::vfs::Vfs,
            to: &str,
            mode: crate::vfs::ExportMode,
        ) -> nexdb_core::Result<crate::vfs::Exported> {
            self.vfs.export(name, len, dest, to, mode)
        }
        fn local_dir(&self) -> Option<&std::path::Path> {
            self.vfs.local_dir()
        }
    }

    fn salts(vfs: &SimVfs) -> Vec<u64> {
        list_segments(vfs)
            .unwrap()
            .iter()
            .map(|(_, n)| {
                SegmentHeader::parse(&vfs.durable_content(n).unwrap())
                    .unwrap()
                    .salt
            })
            .collect()
    }

    /// Phase 9 exit criterion 3.
    #[test]
    fn salts_are_deterministic_and_never_repeat_the_previous_segment() {
        let (a, _) = setup(400, 10);
        let (b, _) = setup(400, 10);
        assert_eq!(salts(&a), salts(&b), "same seed, same salts");
        assert!(salts(&a).windows(2).all(|w| w[0] != w[1]));
        assert_ne!(
            salts(&a),
            salts(&{
                let vfs = SimVfs::new(2);
                let mut w =
                    WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400, None).unwrap();
                for ts in 1..=10 {
                    w.append(&rec(ts, 100)).unwrap();
                }
                vfs
            })
        );

        // Equal draws are redrawn, on rollover and when a writer starts after an existing
        // segment (as recovery does).
        let sim = SimVfs::new(1);
        let vfs = Arc::new(ScriptedRandom {
            vfs: sim.clone(),
            values: std::sync::Mutex::new(vec![5, 5, 5, 6, 6, 6, 7]),
        });
        let mut w = WalWriter::create(vfs.clone(), Timestamp::new(1), 200, None).unwrap();
        w.append(&rec(1, 100)).unwrap();
        w.append(&rec(2, 100)).unwrap(); // rollover
        assert_eq!(salts(&sim), vec![5, 6]);
        drop(w);
        WalWriter::create(vfs.clone(), Timestamp::new(3), 200, None).unwrap();
        assert_eq!(salts(&sim), vec![5, 6, 7]);
        assert!(vfs.values.lock().unwrap().is_empty());
    }

    /// The P0 (format 1) writer, kept for compatibility tests: a format 1 segment at `first`
    /// holding `records`, synced.
    fn write_format_1(vfs: &SimVfs, first: u64, records: &[Record]) {
        let header = SegmentHeader {
            format: FORMAT_1,
            first_commit_ts: Timestamp::new(first),
            salt: 0,
        };
        let mut f = vfs.create(&segment_name(Timestamp::new(first))).unwrap();
        f.append(&header.encode()).unwrap();
        for r in records {
            f.append(&header.frame(
                &crate::codec::encode_record_as(r, FORMAT_1),
                Timestamp::ZERO,
            ))
            .unwrap();
        }
        f.sync().unwrap();
        vfs.sync_dir().unwrap();
    }

    /// Phase 19 (decision D2): format 1 segments covered by the replay start are skipped
    /// unread, as before; one that must be read is refused (`Unsupported`, naming it), also as
    /// a torn last segment. Each holds data.
    #[test]
    fn format_1_segments_then_format_2_replay() {
        let vfs = SimVfs::new(1);
        write_format_1(&vfs, 1, &[rec(1, 10), rec(2, 10)]);
        write_format_1(&vfs, 3, &[rec(3, 10)]);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20, None).unwrap();
        w.append(&rec(4, 10)).unwrap();
        w.append(&rec(5, 10)).unwrap();
        let formats: Vec<u8> = list_segments(&vfs)
            .unwrap()
            .iter()
            .map(|(_, n)| {
                SegmentHeader::parse(&vfs.durable_content(n).unwrap())
                    .unwrap()
                    .format
            })
            .collect();
        assert_eq!(formats, vec![1, 1, SEGMENT_FORMAT]);
        let first = segment_name(Timestamp::new(1));
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::Unsupported { message }) if message.contains(&first) && message.contains("WAL format 1"))
        );
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(3)).unwrap()),
            vec![4, 5]
        );
        // A torn format 1 last segment is refused too, and holds data.
        let vfs = SimVfs::new(1);
        write_format_1(&vfs, 1, &[rec(1, 10), rec(2, 10)]);
        let (name, data) = last_segment(&vfs);
        assert!(segment_holds_data(&data));
        vfs.overwrite(&name, data[..data.len() - 3].to_vec());
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::Unsupported { .. })
        ));
        // A header-only format 1 segment holds no data.
        assert!(!segment_holds_data(&data[..HEADER_LEN_V1]));
    }

    #[test]
    fn format_1_segment_after_format_2_is_corruption() {
        let (vfs, _) = setup(1 << 20, 2);
        write_format_1(&vfs, 3, &[rec(3, 10)]);
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::WalCorrupted { reason, .. }) if reason.contains("format 1 segment after"))
        );
    }

    #[test]
    fn payload_of_the_other_format_is_not_a_valid_frame() {
        let v2 = SegmentHeader::new(Timestamp::new(1), 3);
        let v1 = SegmentHeader {
            format: FORMAT_1,
            ..v2
        };
        let r = rec(1, 10);
        assert!(frame_at(&v2.frame(&encode_record(&r), Timestamp::ZERO), 0, &v2).is_some());
        // Phase 19: not even a format 1 payload in a format 1 segment decodes.
        assert!(
            frame_at(
                &v1.frame(
                    &crate::codec::encode_record_as(&r, FORMAT_1),
                    Timestamp::ZERO
                ),
                0,
                &v1
            )
            .is_none()
        );
        assert!(
            frame_at(
                &v2.frame(
                    &crate::codec::encode_record_as(&r, FORMAT_1),
                    Timestamp::ZERO
                ),
                0,
                &v2
            )
            .is_none()
        );
        assert!(frame_at(&v1.frame(&encode_record(&r), Timestamp::ZERO), 0, &v1).is_none());
    }
}

/// Phase 25b review of B4: the torn-tail rules (regression tests of the reviewer's cases), a
/// CRC-valid frame after a tear that does not decode (L1), and a Phase 24b/25a WAL (segment
/// format 6, payload format 5) or a newer binary's in a directory without a valid manifest (M1).
#[cfg(test)]
mod review_b4_tests {
    use super::*;
    use crate::codec::encode_record_as;
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use nexdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

    fn rec(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::ZERO,
                row_id: RowId::new(ts),
                op: MutationOp::Put(Row::new(vec![Value::text(&"x".repeat(200))])),
            }],
        })
    }

    fn put(vfs: &SimVfs, name: &str, bytes: &[u8]) {
        let mut f = vfs.create(name).unwrap();
        f.append(bytes).unwrap();
        f.sync().unwrap();
        drop(f);
        vfs.sync_dir().unwrap();
    }

    fn put_segment(vfs: &SimVfs, ts: u64, bytes: &[u8]) -> String {
        let name = segment_name(Timestamp::new(ts));
        put(vfs, &name, bytes);
        name
    }

    /// A format 6 segment with the records `from..=to` in payload format `payload`.
    fn seg_as(h: &SegmentHeader, from: u64, to: u64, payload: u8) -> Vec<u8> {
        let mut b = h.encode();
        for ts in from..=to {
            b.extend_from_slice(
                &h.frame(&encode_record_as(&rec(ts), payload), Timestamp::new(ts - 1)),
            );
        }
        b
    }

    fn seg(h: &SegmentHeader, from: u64, to: u64) -> Vec<u8> {
        seg_as(h, from, to, FORMAT_VERSION)
    }

    fn ts_of(scan: &WalScan) -> Vec<u64> {
        scan.entries
            .iter()
            .map(|e| e.record.commit_ts().get())
            .collect()
    }

    /// A catalog record at `ts` with change tag `tag` in payload format 6.
    fn catalog(ts: u64, tag: u8) -> Vec<u8> {
        let mut p = vec![FORMAT_VERSION, KIND_CATALOG, KIND_VERSION];
        p.extend_from_slice(&ts.to_le_bytes());
        p.extend_from_slice(&1u64.to_le_bytes());
        p.push(tag);
        p.extend_from_slice(&0u32.to_le_bytes());
        p
    }

    /// A commit at `ts` with payload format byte 7 (a newer binary's).
    fn payload_7(ts: u64) -> Vec<u8> {
        let mut p = encode_record(&rec(ts));
        p[0] = FORMAT_VERSION + 1;
        p
    }

    /// A partially written last frame, cut at every byte (len field, CRC, synced field,
    /// payload), with or without a zero tail (preallocation), is a torn tail.
    #[test]
    fn partial_last_frame_at_every_cut_is_a_torn_tail() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        for cut in base + 1..full.len() {
            for zeros in [0usize, 4096] {
                let vfs = SimVfs::new(1);
                let mut b = full[..cut].to_vec();
                b.extend(std::iter::repeat_n(0u8, zeros));
                put_segment(&vfs, 1, &b);
                let scan = read_wal(&vfs, Timestamp::ZERO)
                    .unwrap_or_else(|e| panic!("cut {cut} zeros {zeros}: {e:?}"));
                assert_eq!(ts_of(&scan), vec![1, 2], "cut {cut}");
                let only_zero = b[base..].iter().all(|x| *x == 0);
                assert_eq!(scan.torn_tail, !only_zero, "cut {cut} zeros {zeros}");
            }
        }
    }

    /// A frame with one stale zero byte (sector-torn), followed by a zero tail, is a torn tail;
    /// so is a torn length field.
    #[test]
    fn sector_torn_frames_and_torn_len_are_torn_tails() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        // Every non-zero byte of the length, CRC, `synced_through` and payload (a zero byte
        // left as it is would not tear the frame).
        let holes: Vec<usize> = (base..full.len()).filter(|i| full[*i] != 0).collect();
        assert!(holes.len() > 200, "{}", holes.len());
        for hole in holes {
            let vfs = SimVfs::new(1);
            let mut b = full.clone();
            b[hole] = 0;
            b.extend_from_slice(&[0; 512]);
            put_segment(&vfs, 1, &b);
            let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
            assert_eq!(
                (ts_of(&scan), scan.torn_tail),
                (vec![1, 2], true),
                "hole {hole}"
            );
        }
        let vfs = SimVfs::new(1);
        let mut b = full;
        b[base + 2] = 0xff;
        b[base + 3] = 0xff;
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((ts_of(&scan), scan.torn_tail), (vec![1, 2], true));
    }

    /// The same tear in an earlier segment stays corruption.
    #[test]
    fn tear_in_an_earlier_segment_is_corruption() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let full = seg(&h, 1, 3);
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &full[..full.len() - 5]);
        let h2 = SegmentHeader::new(Timestamp::new(3), 78);
        put_segment(&vfs, 3, &seg(&h2, 3, 4));
        assert!(matches!(
            read_wal(&vfs, Timestamp::ZERO),
            Err(Error::WalCorrupted { .. })
        ));
    }

    /// A stale frame of another salt (another segment's) is not CRC-valid here: a tear.
    #[test]
    fn stale_frame_of_another_salt_is_a_tear() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let other = SegmentHeader::new(Timestamp::new(1), 99);
        let mut b = seg(&h, 1, 2);
        b.extend_from_slice(&other.frame(&encode_record(&rec(3)), Timestamp::ZERO));
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!((ts_of(&scan), scan.torn_tail), (vec![1, 2], true));
    }

    /// A CRC-valid last frame of an unknown kind or kind version is corruption, not a tear.
    #[test]
    fn unknown_kind_last_frame_is_corruption() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        for (kind, kv) in [
            (3u8, 1u8),
            (1, 9),
            (KIND_CATALOG, CATALOG_KIND_VERSION_2 + 1),
        ] {
            let mut b = seg(&h, 1, 2);
            let mut p = vec![FORMAT_VERSION, kind, kv];
            p.extend_from_slice(&3u64.to_le_bytes());
            p.extend_from_slice(&[0; 16]);
            b.extend_from_slice(&h.frame(&p, Timestamp::new(2)));
            let vfs = SimVfs::new(1);
            put_segment(&vfs, 1, &b);
            assert!(
                matches!(
                    read_wal(&vfs, Timestamp::ZERO),
                    Err(Error::WalCorrupted { .. })
                ),
                "kind {kind} kind_version {kv}"
            );
        }
    }

    /// L1: frame 3 torn, then a CRC-valid frame 4 whose `synced_through` (3) covers it. A
    /// decodable one breaks the torn-group rule (corruption, unchanged); so does one that does
    /// not decode (a tag 1 catalog record, a payload format 5 record), which was taken for a
    /// torn group losing nothing; one of payload format 7 is a newer binary's.
    #[test]
    fn crc_valid_frame_after_a_tear_that_does_not_decode() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        for (what, payload, unsupported) in [
            ("decodable", encode_record(&rec(4)), false),
            ("tag 1", catalog(4, 1), false),
            ("tag 7", catalog(4, 7), false),
            (
                "payload 5",
                encode_record_as(&rec(4), PAYLOAD_FORMAT_5),
                false,
            ),
            ("payload 7", payload_7(4), true),
        ] {
            let mut b = seg(&h, 1, 3);
            let base = seg(&h, 1, 2).len();
            b[base + 30] ^= 0xff;
            b.extend_from_slice(&h.frame(&payload, Timestamp::new(3)));
            let vfs = SimVfs::new(1);
            put_segment(&vfs, 1, &b);
            match read_wal(&vfs, Timestamp::ZERO) {
                Err(Error::Unsupported { message }) if unsupported => assert!(
                    message.contains("record payload format 7, written by a newer binary"),
                    "{what}: {message}"
                ),
                Err(Error::WalCorrupted { offset, .. }) if !unsupported => {
                    assert_eq!(offset, base as u64, "{what}: at the torn frame");
                }
                other => panic!("{what}: {other:?}"),
            }
        }
        // A frame 4 not covered by a sync of frame 3 (`synced_through` 2) is still a torn group.
        let mut b = seg(&h, 1, 3);
        let base = seg(&h, 1, 2).len();
        b[base + 30] ^= 0xff;
        b.extend_from_slice(&h.frame(&encode_record(&rec(4)), Timestamp::new(2)));
        let vfs = SimVfs::new(1);
        put_segment(&vfs, 1, &b);
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(
            (ts_of(&scan), scan.torn_tail, scan.lost_after_tear),
            (vec![1, 2], true, 1)
        );
    }

    /// M1: every CRC-valid frame of a format 6 segment holds data, whatever its payload byte;
    /// the first one's payload format tells a Phase 24b/25a database and a newer binary's.
    #[test]
    fn format_6_frames_hold_data_whatever_their_payload() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let current = seg(&h, 1, 3);
        let older = seg_as(&h, 1, 3, PAYLOAD_FORMAT_5);
        let mut newer = h.encode();
        newer.extend_from_slice(&h.frame(&payload_7(1), Timestamp::ZERO));
        let mut undecodable = h.encode();
        undecodable.extend_from_slice(&h.frame(&catalog(1, 1), Timestamp::ZERO));
        for (what, data, payload) in [
            ("payload 6", &current, Some(FORMAT_VERSION)),
            ("payload 5", &older, Some(PAYLOAD_FORMAT_5)),
            ("payload 7", &newer, Some(FORMAT_VERSION + 1)),
            ("tag 1", &undecodable, Some(FORMAT_VERSION)),
        ] {
            assert!(segment_holds_data(data), "{what}");
            assert_eq!(format_6_payload_format(data), payload, "{what}");
        }
        assert!(format_6_unsupported("s", &current).is_none());
        assert!(format_6_unsupported("s", &undecodable).is_none());
        assert!(matches!(
            format_6_unsupported("s", &older),
            Some(Error::Unsupported { message }) if message == format!("s: {PAYLOAD_5_UNSUPPORTED}")
        ));
        // A payload byte below 5 (never written in a format 6 segment) is filtered; so is a
        // frame of another salt.
        let mut four = h.encode();
        four.extend_from_slice(&h.frame(&encode_record_as(&rec(1), 4), Timestamp::ZERO));
        assert!(!segment_holds_data(&four) && format_6_payload_format(&four).is_none());
        let other = SegmentHeader::new(Timestamp::new(1), 78);
        let mut resalted = other.encode();
        resalted.extend_from_slice(&older[HEADER_LEN..]);
        assert!(!segment_holds_data(&resalted));
    }

    /// The directory of a database whose manifests are all invalid: a junk `<1>.sys`, a
    /// CRC-invalid `MANIFEST-1`, and the WAL segment `segment` if given.
    fn manifestless(segment: Option<&[u8]>) -> SimVfs {
        let vfs = SimVfs::new(5);
        put(
            &vfs,
            &crate::files::file_name(crate::files::FileId(1), crate::files::FileKind::System),
            b"junk system file",
        );
        let mut manifest = crate::manifest::MANIFEST_V8_MAGIC.to_vec();
        manifest.extend_from_slice(&[0xab; 40]);
        put(&vfs, &crate::checkpoint::manifest_name(1), &manifest);
        if let Some(bytes) = segment {
            put_segment(&vfs, 1, bytes);
        }
        vfs
    }

    fn snapshot(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
        vfs.list()
            .unwrap()
            .into_iter()
            .map(|n| {
                let data = vfs.open(&n).unwrap().read_all().unwrap();
                (n, data)
            })
            .collect()
    }

    /// `Engine::create` (`bootstrap`) refuses `vfs` as a database and removes or changes no
    /// file; recovery's plan (`Engine::open`) fails with `expected`, and changes nothing.
    fn assert_refused(vfs: &SimVfs, expected: impl Fn(&Error) -> bool) {
        let files = snapshot(vfs);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        assert!(matches!(
            crate::checkpoint::bootstrap(Arc::clone(&shared), None).map(|_| ()),
            Err(Error::DatabaseExists)
        ));
        assert_eq!(snapshot(vfs), files, "create removed nothing");
        match crate::recovery::plan(&shared) {
            Err(e) => assert!(expected(&e), "{e:?}"),
            Ok(_) => panic!("a plan"),
        }
        assert_eq!(snapshot(vfs), files, "open changed nothing");
    }

    /// M1: a Phase 24b/25a WAL (payload format 5 frames in a format 6 segment) without a valid
    /// manifest is a database written before Phase 25b: `create` refuses it (it deleted it),
    /// `open` names it `Unsupported` (it said `NotADatabase`).
    #[test]
    fn a_manifestless_phase_25a_wal_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let vfs = manifestless(Some(&seg_as(&h, 1, 3, PAYLOAD_FORMAT_5)));
        let name = segment_name(Timestamp::new(1));
        assert_refused(&vfs, |e| {
            matches!(e, Error::Unsupported { message }
                if message.contains(&name) && message.contains("a database written before Phase 25b"))
        });
    }

    /// M1: a newer binary's payload in a format 6 segment without a valid manifest is refused
    /// as a newer binary's, and kept.
    #[test]
    fn a_manifestless_newer_payload_wal_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut b = h.encode();
        for ts in 1..=2 {
            b.extend_from_slice(&h.frame(&payload_7(ts), Timestamp::new(ts - 1)));
        }
        let vfs = manifestless(Some(&b));
        assert_refused(&vfs, |e| {
            matches!(e, Error::Unsupported { message }
                if message.contains("record payload format 7, written by a newer binary"))
        });
    }

    /// M1: a current WAL whose frames do not decode (tag 1), or a leftover `.seg` file above
    /// id 1 (an older database's projection file), without a valid manifest: `create` refuses
    /// and keeps it, `open` says `ManifestMissing`. A `.seg` named 1 alone is not data.
    #[test]
    fn manifestless_undecodable_wal_and_seg_files_hold_data() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut b = h.encode();
        b.extend_from_slice(&h.frame(&catalog(1, 1), Timestamp::ZERO));
        let vfs = manifestless(Some(&b));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
        let vfs = manifestless(None);
        put(
            &vfs,
            "00000000000000000005.seg",
            b"an older projection file",
        );
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
        let vfs = manifestless(None);
        put(&vfs, "00000000000000000001.seg", b"x");
        assert!(!crate::checkpoint::holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        assert!(matches!(
            crate::recovery::plan(&(Arc::new(vfs.clone()) as Arc<dyn Vfs>)),
            Err(Error::NotADatabase)
        ));
    }
}
