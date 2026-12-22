//! WAL segments: writer and reader (ADR-0002, ADR-0018).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use rizzdb_core::{Error, Result, Timestamp, TxnId};

#[cfg(test)]
use crate::codec::{CATALOG_KIND_VERSION_11, KIND_VERSION, decode_record};
use crate::codec::{
    FORMAT_VERSION, KIND_CATALOG, KIND_CATALOG_AND_COMMIT, KIND_COMMIT, KIND_TXN_ABORT,
    KIND_TXN_CHUNK, KIND_TXN_COMMIT, WalFrame, accumulate_chunks_crc, decode_txn_chunk,
    decode_wal_frame, encode_catalog_and_commit, encode_record, encode_txn_abort, encode_txn_chunk,
    encode_txn_commit, is_known_kind_version,
};
#[cfg(feature = "testing")]
use crate::probe::{Phase, PhaseProbe, mark};
use crate::record::{
    CatalogRecord, CommitRecord, Record, TxnAbortRecord, TxnChunkRecord, TxnCommitRecord,
};
use crate::sync::{AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering};
use crate::vfs::{SyncHandle, Vfs, VfsFile, VfsReadFile};

/// Maximum encoded record size.
pub const MAX_RECORD: usize = 16 * 1024 * 1024;
/// Maximum encoded size of one chunked-transaction mutation chunk (ADR-0081).
pub const MAX_CHUNK: usize = 4 * 1024 * 1024;
/// Segment magic; the format byte follows it (ADR-0053).
pub const SEGMENT_MAGIC: [u8; 7] = *b"RZWAL\0\0";
/// Pre-rename segment magic prefix (formats 1–6; ADR-0053): refused as `UnsupportedFormat`
/// so older `NX*` WAL segments are never treated as empty or deleted by `bootstrap`.
const LEGACY_NX_SEGMENT_MAGIC: [u8; 7] = *b"NXWAL\0\0";
/// Segment format this binary writes and reads (ADR-0018; frames carry `synced_through`, ADR
/// 0023 decision 5; ADR-0033; ADR-0053; ADR-0081 chunked transactions). A segment of any other
/// format is refused with `Error::UnsupportedFormat`, never read (via one classifier,
/// `segment_format_error`).
/// Segment format version written by this binary (`ADR-0053`, `ADR-0090`).
pub const SEGMENT_FORMAT: u8 = 9;
/// Header length: magic, format byte, `first_commit_ts`, `salt` and `header_crc`.
pub const HEADER_LEN: usize = 28;
/// Frame header: `len`, `crc`, `synced_through`.
const FRAME_HEADER: usize = 16;

/// A valid segment header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    /// Segment format: [`SEGMENT_FORMAT`] in every header this binary writes or parses.
    pub format: u8,
    /// Commit timestamp of the segment's first record (also in the file name).
    pub first_commit_ts: Timestamp,
    /// Mixed into every frame CRC, so a frame is valid only in its own segment.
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

    /// The header bytes, ending with `crc32c` of the bytes before it.
    pub fn encode(&self) -> Vec<u8> {
        let mut h = Vec::with_capacity(HEADER_LEN);
        h.extend_from_slice(&SEGMENT_MAGIC);
        h.push(self.format);
        h.extend_from_slice(&self.first_commit_ts.get().to_le_bytes());
        h.extend_from_slice(&self.salt.to_le_bytes());
        let crc = crate::crc32c(&h);
        h.extend_from_slice(&crc.to_le_bytes());
        h
    }

    /// Parses the header at the start of a segment's bytes: `Some` only for a header of this
    /// binary's format with a valid `header_crc` (the current class of the segment classifier,
    /// `classify`).
    pub fn parse(data: &[u8]) -> Option<Self> {
        match classify(data) {
            SegmentClass::Current(h) => Some(h),
            SegmentClass::Other(_) | SegmentClass::Invalid => None,
        }
    }

    /// Frame CRC: `crc32c(salt_le ‖ len_le ‖ synced_through_le ‖ payload)`.
    fn frame_crc(&self, len_le: &[u8], synced_le: &[u8], payload: &[u8]) -> u32 {
        let seed = crate::crc32c(&self.salt.to_le_bytes());
        let seed = crate::crc32c_append(crate::crc32c_append(seed, len_le), synced_le);
        crate::crc32c_append(seed, payload)
    }

    /// Frames a payload for this segment: `len | crc | synced_through | payload` (ADR-0023
    /// decision 5: `synced_through` is the WAL's durable timestamp when the frame was
    /// appended).
    pub fn frame(&self, payload: &[u8], synced_through: Timestamp) -> Vec<u8> {
        let len = u32::try_from(payload.len())
            .expect("payload bounded by MAX_RECORD")
            .to_le_bytes();
        let synced = synced_through.get().to_le_bytes();
        let crc = self.frame_crc(&len, &synced, payload);
        let mut out = Vec::with_capacity(FRAME_HEADER + payload.len());
        out.extend_from_slice(&len);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&synced);
        out.extend_from_slice(payload);
        out
    }
}

/// The class of a segment's first bytes: one classifier, which
/// every reader runs before the name and contiguity checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentClass {
    /// The magic, format byte [`SEGMENT_FORMAT`] and a valid 28-byte header CRC.
    Current(SegmentHeader),
    /// A segment of another format, by its format byte: older (2 to 6, under `RZWAL\0\0` or
    /// legacy `NXWAL\0\0`) or newer (above 7, under `RZWAL\0\0`) with a valid 28-byte header
    /// CRC, or P0 (byte 7 = 1, whose 16-byte header had no CRC).
    Other(u8),
    /// Anything else: no magic, a bad header CRC, format byte 0, too short.
    Invalid,
}

/// Classifies a segment by its first bytes ([`SegmentClass`]).
fn classify(data: &[u8]) -> SegmentClass {
    let prefix = data.get(..7);
    let is_current = prefix == Some(SEGMENT_MAGIC.as_slice());
    let is_legacy_nx = prefix == Some(LEGACY_NX_SEGMENT_MAGIC.as_slice());
    if !is_current && !is_legacy_nx {
        return SegmentClass::Invalid;
    }
    let Some(&format) = data.get(7) else {
        return SegmentClass::Invalid;
    };
    if format == 1 {
        return SegmentClass::Other(format);
    }
    let Some(head) = data.get(..HEADER_LEN) else {
        return SegmentClass::Invalid;
    };
    let crc = u32::from_le_bytes([head[24], head[25], head[26], head[27]]);
    if format == 0 || crate::crc32c(&head[..24]) != crc {
        return SegmentClass::Invalid;
    }
    if is_legacy_nx {
        return if format < SEGMENT_FORMAT {
            SegmentClass::Other(format)
        } else {
            SegmentClass::Invalid
        };
    }
    if format != SEGMENT_FORMAT {
        return SegmentClass::Other(format);
    }
    let u64_at = |i: usize| {
        u64::from_le_bytes([
            head[i],
            head[i + 1],
            head[i + 2],
            head[i + 3],
            head[i + 4],
            head[i + 5],
            head[i + 6],
            head[i + 7],
        ])
    };
    SegmentClass::Current(SegmentHeader {
        format,
        first_commit_ts: Timestamp::new(u64_at(8)),
        salt: u64_at(16),
    })
}

/// The `UnsupportedFormat` error of segment `name` if its first bytes (`data`, at least the
/// header's 28 when the segment has them) are of another format: an older (2 to
/// 6, including legacy `NXWAL`), newer (above 7) or P0 (1) format byte. `None` for a current
/// or an invalid header.
pub(crate) fn segment_format_error(name: &str, data: &[u8]) -> Option<Error> {
    match classify(data) {
        SegmentClass::Other(found) => Some(Error::UnsupportedFormat {
            file: name.to_owned(),
            kind: rizzdb_core::FormatKind::WalSegment,
            found: u32::from(found),
            expected: u32::from(SEGMENT_FORMAT),
        }),
        SegmentClass::Current(_) | SegmentClass::Invalid => None,
    }
}

/// The `UnsupportedFormat` error of a CRC-valid frame of segment `name` whose payload format
/// byte (its first) is not [`FORMAT_VERSION`], checked after the frame's CRC.
fn payload_format_error(name: &str, payload: &[u8]) -> Option<Error> {
    let found = *payload.first()?;
    (found != FORMAT_VERSION).then(|| Error::UnsupportedFormat {
        file: name.to_owned(),
        kind: rizzdb_core::FormatKind::RecordPayload,
        found: u32::from(found),
        expected: u32::from(FORMAT_VERSION),
    })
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

/// The WAL segments of a database in memory (ADR-0036 decision 6), sorted by
#[derive(Debug, Default)]
struct SegmentListState {
    /// `(first_commit_ts, name, max_chunk_commit_ts)` sorted by `first_commit_ts`.
    /// `max_chunk_commit_ts` is the highest `commit_ts` of any committed chunked transaction
    /// (`ADR-0081`) that wrote a `KIND_TXN_CHUNK` into this segment (`Timestamp::ZERO` if none).
    segments: Vec<(Timestamp, String, Timestamp)>,
    /// In-flight chunked transactions mapped to the earliest segment's `first_commit_ts` holding
    /// one of their chunks (removed on commit or abort).
    in_flight_chunks: HashMap<TxnId, Timestamp>,
}

/// `first_commit_ts`: seeded by the writer's listing at create or recovery, appended at each
/// rollover, and pruned by [`crate::Checkpointer::cleanup`], which deletes covered segments
/// from it instead of listing the directory. A leaf lock: every hold is O(segments) at most,
/// and nothing is locked under it.
#[derive(Clone, Debug)]
pub struct SegmentList(Arc<Mutex<SegmentListState>>);

impl Default for SegmentList {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl SegmentList {
    fn lock(&self) -> MutexGuard<'_, SegmentListState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A list holding `segments` (sorted here).
    pub fn new(mut segments: Vec<(Timestamp, String)>) -> Self {
        segments.sort();
        let entries = segments
            .into_iter()
            .map(|(ts, name)| (ts, name, Timestamp::ZERO))
            .collect();
        // lock: leaf (WAL segment reader cache)
        Self(Arc::new(Mutex::new(SegmentListState {
            segments: entries,
            in_flight_chunks: HashMap::new(),
        })))
    }

    /// The segments, in order.
    pub fn segments(&self) -> Vec<(Timestamp, String)> {
        self.lock()
            .segments
            .iter()
            .map(|(ts, name, _)| (*ts, name.clone()))
            .collect()
    }

    /// How many segments the list holds (WAL retained, measurement).
    pub fn count(&self) -> usize {
        self.lock().segments.len()
    }

    fn push(&self, first_commit_ts: Timestamp) {
        let mut st = self.lock();
        let name = segment_name(first_commit_ts);
        if !st.segments.iter().any(|(_, n, _)| *n == name) {
            st.segments.push((first_commit_ts, name, Timestamp::ZERO));
            st.segments.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        }
    }

    /// Records that in-flight chunked transaction `txn_id` wrote a `KIND_TXN_CHUNK` into the
    /// segment starting at `seg_first_ts`, pinning that segment and all later ones until commit
    /// or abort (`ADR-0081`).
    pub(crate) fn note_chunk_appended(&self, txn_id: TxnId, seg_first_ts: Timestamp) {
        let mut st = self.lock();
        st.in_flight_chunks
            .entry(txn_id)
            .and_modify(|prev| *prev = (*prev).min(seg_first_ts))
            .or_insert(seg_first_ts);
    }

    /// Releases the in-flight chunk pin for aborted transaction `txn_id`.
    pub(crate) fn note_chunk_aborted(&self, txn_id: TxnId) {
        self.lock().in_flight_chunks.remove(&txn_id);
    }

    /// Transfers the in-flight chunk pin of `txn_id` to a per-segment dependency watermark at
    /// `commit_ts` so every segment holding its chunks stays retained until `replayed_after > commit_ts`.
    pub(crate) fn note_chunk_committed(&self, txn_id: TxnId, commit_ts: Timestamp) {
        let mut st = self.lock();
        let Some(first_seg_ts) = st.in_flight_chunks.remove(&txn_id) else {
            return;
        };
        for (seg_ts, _, max_dep) in &mut st.segments {
            if *seg_ts >= first_seg_ts && *seg_ts <= commit_ts {
                *max_dep = (*max_dep).max(commit_ts);
            }
        }
    }

    /// Pins every segment in `[first_seg_ts, commit_ts]` against reclamation until
    /// `replayed_after > commit_ts` (used during recovery for replayed chunked commits).
    pub fn pin_chunk_span(&self, first_seg_ts: Timestamp, commit_ts: Timestamp) {
        let mut st = self.lock();
        for (seg_ts, _, max_dep) in &mut st.segments {
            if *seg_ts >= first_seg_ts && *seg_ts <= commit_ts {
                *max_dep = (*max_dep).max(commit_ts);
            }
        }
    }

    /// The `first_commit_ts` of the newest (currently active) segment in the list, if any.
    pub fn current_segment_first_ts(&self) -> Option<Timestamp> {
        self.lock().segments.last().map(|(ts, _, _)| *ts)
    }

    /// Returns the earliest segment `first_commit_ts` required to replay from `replayed_after`
    /// onward, accounting for:
    /// 1. the segment currently covering `replayed_after` (protecting an active segment that may
    ///    still receive chunks before a subsequent rollover),
    /// 2. every in-flight chunked transaction's earliest chunk segment, and
    /// 3. every segment holding chunks of a committed transaction with `commit_ts >= replayed_after`
    ///    (`ADR-0040`, `ADR-0081`).
    pub fn earliest_required_segment(&self, replayed_after: Timestamp) -> Option<Timestamp> {
        let st = self.lock();
        let covering = st
            .segments
            .iter()
            .rposition(|(ts, _, _)| *ts <= replayed_after)
            .map(|idx| st.segments[idx].0);
        let min_in_flight = st.in_flight_chunks.values().copied().min();
        let min_committed = st
            .segments
            .iter()
            .filter(|(_, _, max_dep)| *max_dep >= replayed_after)
            .map(|(seg_ts, _, _)| *seg_ts)
            .min();
        [covering, min_in_flight, min_committed]
            .into_iter()
            .flatten()
            .min()
    }

    /// The segments whose successor starts at or below `replayed_after`, whose chunked-commit
    /// dependencies are strictly below `replayed_after`, and that hold no in-flight chunked
    /// transaction (`ADR-0018`, `ADR-0081`).
    pub fn covered(&self, replayed_after: Timestamp) -> Vec<String> {
        let st = self.lock();
        let min_in_flight = st.in_flight_chunks.values().copied().min();
        st.segments
            .windows(2)
            .filter(|w| {
                w[1].0 <= replayed_after
                    && w[0].2 < replayed_after
                    && min_in_flight.is_none_or(|f| w[0].0 < f)
            })
            .map(|w| w[0].1.clone())
            .collect()
    }

    /// Forgets `names` (deleted).
    pub fn remove(&self, names: &[String]) {
        self.lock().segments.retain(|(_, n, _)| !names.contains(n));
    }
}

/// A CRC-valid frame's payload, total length and `synced_through`.
#[cfg(test)]
fn checked_frame<'d>(
    data: &'d [u8],
    pos: usize,
    header: &SegmentHeader,
) -> Option<(&'d [u8], usize, Timestamp)> {
    let frame_header = data.get(pos..pos.checked_add(FRAME_HEADER)?)?;
    let len = u32::from_le_bytes(frame_header[..4].try_into().ok()?) as usize;
    if len == 0 || len > MAX_RECORD {
        return None;
    }
    let payload = data.get(pos + FRAME_HEADER..pos + FRAME_HEADER + len)?;
    let crc = u32::from_le_bytes(frame_header[4..8].try_into().ok()?);
    if header.frame_crc(&frame_header[..4], &frame_header[8..], payload) != crc {
        return None;
    }
    let synced = u64::from_le_bytes(frame_header[8..16].try_into().ok()?);
    Some((payload, FRAME_HEADER + len, Timestamp::new(synced)))
}

/// Where segment `name`'s frames end, by their `len` fields alone (no CRC
/// or decode; recovery checks them): the offset after the last frame that fits in the file,
/// before a zero `len` (a preallocated segment's zero tail) or a frame running past the end.
/// The whole length for a segment without a current header, which the caller keeps whole. An
/// online backup exports a sealed segment up to here instead of its preallocated zeros;
/// recovery reads the shorter file the same (zeros end the log as the end of the file does).
///
/// # Errors
///
/// I/O errors.
pub fn frames_end(vfs: &dyn Vfs, name: &str) -> Result<u64> {
    const WINDOW: u64 = 1 << 20;
    let file = vfs.open_read(name)?;
    let len = file.len()?;
    let head = file.read_at(0, HEADER_LEN)?;
    if !matches!(classify(&head), SegmentClass::Current(_)) {
        return Ok(len);
    }
    let (mut window, mut window_at) = (Vec::new(), 0u64);
    let mut pos = HEADER_LEN as u64;
    while pos + FRAME_HEADER as u64 <= len {
        if pos < window_at || pos + 4 > window_at + window.len() as u64 {
            window_at = pos;
            window = file.read_at(pos, usize::try_from(WINDOW.min(len - pos)).unwrap_or(0))?;
        }
        let at = usize::try_from(pos - window_at).unwrap_or(usize::MAX);
        let Some(b) = window.get(at..at + 4) else {
            break;
        };
        let frame = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if frame == 0 || frame > MAX_RECORD {
            break;
        }
        let next = pos + (FRAME_HEADER + frame) as u64;
        if next > len {
            break;
        }
        pos = next;
    }
    Ok(pos)
}

/// Validates a sealed WAL segment `name` end-to-end (header format/CRC, every frame's length and
/// CRC32C, and an all-zero preallocated tail) and returns the offset after the last valid frame.
///
/// Online backups call this before exporting sealed WAL segments so corrupt frame lengths or
/// payloads cannot silently produce truncated exports that restore would accept as a torn tail.
///
/// # Errors
///
/// `WalCorrupted` on invalid header, corrupt frame length, CRC mismatch, or non-zero trailing
/// bytes; `UnsupportedFormat` on a segment header of another format; I/O errors.
pub fn verified_frames_end(vfs: &dyn Vfs, name: &str) -> Result<u64> {
    let file = vfs.open_read(name)?;
    let mut win = SegmentWindow::open(file.as_ref(), WAL_READ_WINDOW)?;
    let head = win.slice_at(0, HEADER_LEN)?.to_vec();
    if let Some(e) = segment_format_error(name, &head) {
        return Err(e);
    }
    let Some(header) = SegmentHeader::parse(&head) else {
        return Err(corrupted_at(name, 0, "invalid segment header"));
    };
    if header.first_commit_ts == Timestamp::ZERO {
        return Err(corrupted_at(name, 0, "segments start at timestamp 1"));
    }
    if let Some(name_ts) = parse_segment_name(name)
        && header.first_commit_ts != name_ts
    {
        return Err(corrupted_at(
            name,
            0,
            format!(
                "segment header first_commit_ts {} does not match name {name_ts}",
                header.first_commit_ts
            ),
        ));
    }
    let mut pos = HEADER_LEN as u64;
    while pos < win.file_len {
        let len_bytes = win.slice_at(pos, 4)?;
        if len_bytes.len() < 4 {
            if win.all_zero_from(pos)? {
                return Ok(pos);
            }
            return Err(corrupted_at(name, pos, "truncated frame header"));
        }
        let frame_len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        if frame_len == 0 {
            if win.all_zero_from(pos)? {
                return Ok(pos);
            }
            return Err(corrupted_at(
                name,
                pos,
                "zero frame length followed by non-zero bytes",
            ));
        }
        let Some((checked_len, _)) = win.checked_frame_at(pos, &header)? else {
            return Err(corrupted_at(
                name,
                pos,
                "corrupt WAL frame length or CRC mismatch",
            ));
        };
        pos += (FRAME_HEADER + checked_len) as u64;
    }
    Ok(pos)
}

/// Writes and syncs a fresh empty WAL segment starting at `first_commit_ts`, returning its file
/// name and byte length (`HEADER_LEN`). Used by online backups when no sealed segment starts at
/// or below `backup_ts` so restored directories always contain an active WAL tail segment.
///
/// # Errors
///
/// I/O errors from creating or syncing the segment or directory.
pub fn write_empty_segment(vfs: &dyn Vfs, first_commit_ts: Timestamp) -> Result<(String, u64)> {
    let (_file, _header) = new_segment(vfs, first_commit_ts, None, None)?;
    Ok((segment_name(first_commit_ts), HEADER_LEN as u64))
}

/// Verifies (read-only) that the exported WAL segments in `vfs` form a complete, uncorrupted,
/// non-torn replay stream covering `(min_replay_from, backup_ts]`, including every preceding
/// `KIND_TXN_CHUNK` and `chunks_crc` of every chunked commit (`ADR-0040`, `ADR-0081`).
///
/// # Errors
///
/// `WalCorrupted` if any segment header/frame/CRC is invalid, a chunked commit is missing chunks
/// or fails its `chunks_crc`, a torn tail is present, any commit exceeds `backup_ts`, or the WAL
/// does not reach `backup_ts`; I/O errors from reading `vfs`.
pub fn verify_backup_wal(
    vfs: &dyn Vfs,
    min_replay_from: Timestamp,
    backup_ts: Timestamp,
) -> Result<()> {
    let segs = list_segments(vfs)?;
    if segs.is_empty() {
        return Err(corrupted_at("", 0, "backup contains no WAL segments"));
    }
    for (_, name) in &segs {
        verified_frames_end(vfs, name)?;
    }
    let mut reader = WalReader::new(vfs, min_replay_from)?;
    let mut last_ts = min_replay_from;
    while let Some(entry) = reader.next_entry()? {
        let ts = entry.record.commit_ts();
        if ts > backup_ts {
            return Err(corrupted_at(
                &entry.file,
                entry.offset,
                format!("backup WAL contains commit_ts {ts} above backup_ts {backup_ts}"),
            ));
        }
        last_ts = ts;
    }
    if reader.torn_tail() {
        let file = reader.last_segment_name().unwrap_or("");
        return Err(corrupted_at(file, 0, "backup WAL ends with a torn tail"));
    }
    if last_ts != backup_ts {
        let file = reader.last_segment_name().unwrap_or("");
        return Err(corrupted_at(
            file,
            0,
            format!("backup WAL ends at commit_ts {last_ts}, expected backup_ts {backup_ts}"),
        ));
    }
    Ok(())
}

/// Default streaming read window for WAL segment readers and probes (`1 MiB`).
pub const WAL_READ_WINDOW: usize = 1 << 20;

const MIN_PLAUSIBLE_PAYLOAD: usize = 11;
const MIN_PLAUSIBLE_FRAME: usize = FRAME_HEADER + MIN_PLAUSIBLE_PAYLOAD;

/// Sliding read-only window over a WAL segment file so replay, truncation loss scans, and
/// directory probes never materialize an entire preallocated segment in memory at once.
struct SegmentWindow<'f> {
    file: &'f dyn VfsReadFile,
    file_len: u64,
    window_size: usize,
    buf_offset: u64,
    buf: Vec<u8>,
}

impl<'f> SegmentWindow<'f> {
    fn open(file: &'f dyn VfsReadFile, window_size: usize) -> Result<Self> {
        Ok(Self {
            file,
            file_len: file.len()?,
            window_size: window_size.max(HEADER_LEN),
            buf_offset: 0,
            buf: Vec::new(),
        })
    }

    fn slice_at(&mut self, pos: u64, need: usize) -> Result<&[u8]> {
        if pos >= self.file_len || need == 0 {
            return Ok(&[]);
        }
        let avail = usize::try_from(self.file_len - pos).unwrap_or(usize::MAX);
        let want = need.min(avail);
        if let Some(rel) = pos
            .checked_sub(self.buf_offset)
            .and_then(|d| usize::try_from(d).ok())
            && rel
                .checked_add(want)
                .is_some_and(|end| end <= self.buf.len())
        {
            return Ok(&self.buf[rel..rel + want]);
        }
        let read_len = want.max(self.window_size).min(avail);
        self.buf = self.file.read_at(pos, read_len)?;
        self.buf_offset = pos;
        let got = want.min(self.buf.len());
        Ok(&self.buf[..got])
    }

    fn all_zero_from(&mut self, mut pos: u64) -> Result<bool> {
        while pos < self.file_len {
            if let Some(rel) = pos
                .checked_sub(self.buf_offset)
                .and_then(|d| usize::try_from(d).ok())
                && rel < self.buf.len()
            {
                if self.buf[rel..].iter().any(|b| *b != 0) {
                    return Ok(false);
                }
                pos = self.buf_offset + self.buf.len() as u64;
                continue;
            }
            let avail = usize::try_from(self.file_len - pos).unwrap_or(self.window_size);
            let step = self.window_size.min(avail);
            let chunk = self.slice_at(pos, step)?;
            if chunk.is_empty() {
                break;
            }
            if chunk.iter().any(|b| *b != 0) {
                return Ok(false);
            }
            pos += chunk.len() as u64;
        }
        Ok(true)
    }

    /// Validates the frame starting at `pos` against `header`. On `Ok(Some((payload_len, synced)))`,
    /// the frame's payload remains resident in `self.buf` and can be borrowed via
    /// [`Self::frame_payload`].
    fn checked_frame_at(
        &mut self,
        pos: u64,
        header: &SegmentHeader,
    ) -> Result<Option<(usize, Timestamp)>> {
        if pos
            .checked_add(FRAME_HEADER as u64)
            .is_none_or(|end| end > self.file_len)
        {
            return Ok(None);
        }
        let fh = self.slice_at(pos, FRAME_HEADER)?;
        if fh.len() < FRAME_HEADER {
            return Ok(None);
        }
        let len = u32::from_le_bytes([fh[0], fh[1], fh[2], fh[3]]) as usize;
        if len == 0 || len > MAX_RECORD {
            return Ok(None);
        }
        let total = FRAME_HEADER + len;
        if pos
            .checked_add(total as u64)
            .is_none_or(|end| end > self.file_len)
        {
            return Ok(None);
        }
        let frame = self.slice_at(pos, total)?;
        if frame.len() < total {
            return Ok(None);
        }
        let crc = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
        let payload = &frame[FRAME_HEADER..total];
        if header.frame_crc(&frame[..4], &frame[8..16], payload) != crc {
            return Ok(None);
        }
        let synced = u64::from_le_bytes([
            frame[8], frame[9], frame[10], frame[11], frame[12], frame[13], frame[14], frame[15],
        ]);
        Ok(Some((len, Timestamp::new(synced))))
    }

    fn frame_payload(&self, pos: u64, payload_len: usize) -> Option<&[u8]> {
        let rel = usize::try_from(pos.checked_sub(self.buf_offset)?).ok()?;
        let start = rel.checked_add(FRAME_HEADER)?;
        let end = start.checked_add(payload_len)?;
        self.buf.get(start..end)
    }
}

/// Owned counterpart of [`SegmentWindow`] so [`WalReader`] can keep one open segment across
/// [`WalReader::next_entry`] calls without self-referential borrows.
struct OwnedSegmentWindow {
    file: Box<dyn VfsReadFile>,
    file_len: u64,
    window_size: usize,
    buf_offset: u64,
    buf: Vec<u8>,
}

impl OwnedSegmentWindow {
    fn open(file: Box<dyn VfsReadFile>, window_size: usize) -> Result<Self> {
        let file_len = file.len()?;
        Ok(Self {
            file,
            file_len,
            window_size: window_size.max(HEADER_LEN),
            buf_offset: 0,
            buf: Vec::new(),
        })
    }

    fn with<R>(&mut self, f: impl FnOnce(&mut SegmentWindow<'_>) -> Result<R>) -> Result<R> {
        let buf_offset = std::mem::take(&mut self.buf_offset);
        let buf = std::mem::take(&mut self.buf);
        let mut win = SegmentWindow {
            file: &*self.file,
            file_len: self.file_len,
            window_size: self.window_size,
            buf_offset,
            buf,
        };
        let res = f(&mut win);
        self.buf_offset = win.buf_offset;
        self.buf = win.buf;
        res
    }
}

fn plausible_frame_head(h: &[u8], remaining_from_pos: u64, last_ts: Timestamp) -> bool {
    if h.len() < MIN_PLAUSIBLE_FRAME {
        return false;
    }
    let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
    let p = &h[FRAME_HEADER..];
    if !(MIN_PLAUSIBLE_PAYLOAD..=MAX_RECORD).contains(&len)
        || (FRAME_HEADER + len) as u64 > remaining_from_pos
        || !is_known_kind_version(p[1], p[2])
    {
        return false;
    }
    match p[1] {
        KIND_COMMIT | KIND_CATALOG | KIND_CATALOG_AND_COMMIT | KIND_TXN_COMMIT => {
            let mut ts = [0; 8];
            ts.copy_from_slice(&p[3..11]);
            u64::from_le_bytes(ts) > last_ts.get()
        }
        KIND_TXN_CHUNK | KIND_TXN_ABORT => true,
        _ => false,
    }
}

/// Streaming check of whether `file` may hold acknowledged WAL data (`ADR-0018`), bounded to
/// [`WAL_READ_WINDOW`] bytes of buffer regardless of preallocated segment size.
pub(crate) fn file_holds_data(file: &dyn VfsReadFile) -> Result<bool> {
    file_holds_data_windowed(file, WAL_READ_WINDOW)
}

fn file_holds_data_windowed(file: &dyn VfsReadFile, window_size: usize) -> Result<bool> {
    let mut win = SegmentWindow::open(file, window_size)?;
    let head = win.slice_at(0, HEADER_LEN)?.to_vec();
    match classify(&head) {
        SegmentClass::Current(h) => {
            valid_frame_after_window(&mut win, HEADER_LEN as u64, Timestamp::ZERO, &h)
        }
        SegmentClass::Other(1) => Ok(!win.all_zero_from(16)?),
        SegmentClass::Other(_) => Ok(true),
        SegmentClass::Invalid => {
            let area = if head.get(7) == Some(&1) {
                16
            } else {
                HEADER_LEN as u64
            };
            Ok(!win.all_zero_from(area)?)
        }
    }
}

fn valid_frame_after_window(
    win: &mut SegmentWindow<'_>,
    from: u64,
    last_ts: Timestamp,
    header: &SegmentHeader,
) -> Result<bool> {
    let file_len = win.file_len;
    let mut pos = from;
    while pos + (MIN_PLAUSIBLE_FRAME as u64) <= file_len {
        let mut head = [0u8; MIN_PLAUSIBLE_FRAME];
        {
            let slice = win.slice_at(pos, MIN_PLAUSIBLE_FRAME)?;
            if slice.len() < MIN_PLAUSIBLE_FRAME {
                break;
            }
            head.copy_from_slice(slice);
        }
        if head[..4] == [0, 0, 0, 0]
            && let Some(rel) = pos
                .checked_sub(win.buf_offset)
                .and_then(|d| usize::try_from(d).ok())
        {
            // Fast-skip zero runs inside the already-buffered window (`len == 0` can never start a
            // plausible frame).
            let zeros = win.buf[rel..].iter().take_while(|&&b| b == 0).count();
            pos += zeros.saturating_sub(3).max(1) as u64;
            continue;
        }
        if plausible_frame_head(&head, file_len - pos, last_ts)
            && win.checked_frame_at(pos, header)?.is_some()
        {
            return Ok(true);
        }
        pos += 1;
    }
    Ok(false)
}

/// Whether a segment's bytes may hold acknowledged data, by its class ([`classify`]): a current
/// header followed by a CRC-valid frame (not decoded: any payload format,
/// [`valid_frame_after`]); an older or newer segment, whatever follows (a header-only or
/// preallocated one too); a P0 segment (byte 7 = 1) with a non-zero byte after its 16-byte
/// header; an invalid header that is not a torn empty segment (non-zero bytes after the header
/// area).
#[cfg(test)]
pub(crate) fn segment_holds_data(data: &[u8]) -> bool {
    match classify(data) {
        SegmentClass::Current(h) => valid_frame_after(data, HEADER_LEN, Timestamp::ZERO, &h),
        // A P0 header was 16 bytes: magic, format byte, `first_commit_ts`.
        SegmentClass::Other(1) => data.get(16..).is_some_and(|r| r.iter().any(|b| *b != 0)),
        SegmentClass::Other(_) => true,
        SegmentClass::Invalid => !torn_header(data),
    }
}

/// Cheap pre-filter before the CRC: whether a frame starting at `pos` could hold a record after
/// `last_ts`.
#[cfg(test)]
fn plausible_frame(data: &[u8], pos: usize, last_ts: Timestamp) -> bool {
    let Some(h) = data.get(pos..pos + MIN_PLAUSIBLE_FRAME) else {
        return false;
    };
    plausible_frame_head(h, (data.len() - pos) as u64, last_ts)
}

#[cfg(test)]
fn valid_frame_after(data: &[u8], from: usize, last_ts: Timestamp, header: &SegmentHeader) -> bool {
    (from..data.len()).any(|pos| {
        plausible_frame(data, pos, last_ts) && checked_frame(data, pos, header).is_some()
    })
}

/// Streaming torn-group rule (ADR-0023 decision 5) for an invalid frame at `pos` of the last
/// segment, after the valid frames up to `last_ts` (N): returns `(lost_frames, discarded_bytes)`
/// (where `discarded_bytes` excludes any trailing preallocated zeros) if every valid frame after
/// `pos` holds a record above `N + 1` with `synced_through < N + 1`, or `None` on corruption.
fn torn_group_window(
    name: &str,
    win: &mut SegmentWindow<'_>,
    pos: u64,
    last_ts: Timestamp,
    header: &SegmentHeader,
) -> Result<Option<(u64, u64)>> {
    let file_len = win.file_len;
    let torn = last_ts.next();
    let torn_is_chunk_or_abort = if pos + (FRAME_HEADER as u64) + 2 <= file_len {
        let head = win.slice_at(pos + FRAME_HEADER as u64, 2)?;
        head.len() == 2
            && head[0] == crate::codec::FORMAT_VERSION
            && matches!(head[1], KIND_TXN_CHUNK | KIND_TXN_ABORT)
    } else {
        false
    };
    let mut last_nonzero_end = if win.slice_at(pos, 1)?.first().is_some_and(|&b| b != 0) {
        pos.saturating_add(1)
    } else {
        pos
    };
    let mut lost = 0u64;
    let mut at = pos + 1;
    while at + (MIN_PLAUSIBLE_FRAME as u64) <= file_len {
        let mut h = [0u8; MIN_PLAUSIBLE_FRAME];
        {
            let slice = win.slice_at(at, MIN_PLAUSIBLE_FRAME)?;
            if slice.len() < MIN_PLAUSIBLE_FRAME {
                break;
            }
            h.copy_from_slice(slice);
        }
        if h[..4] == [0, 0, 0, 0]
            && let Some(rel) = at
                .checked_sub(win.buf_offset)
                .and_then(|d| usize::try_from(d).ok())
        {
            let zeros = win.buf[rel..].iter().take_while(|&&b| b == 0).count();
            at += zeros.saturating_sub(3).max(1) as u64;
            continue;
        }
        if !plausible_frame_head(&h, file_len - at, last_ts) {
            if h[0] != 0 {
                last_nonzero_end = last_nonzero_end.max(at.saturating_add(1));
            }
            at += 1;
            continue;
        }
        let Some((plen, synced)) = win.checked_frame_at(at, header)? else {
            if h[0] != 0 {
                last_nonzero_end = last_nonzero_end.max(at.saturating_add(1));
            }
            at += 1;
            continue;
        };
        let Some(payload) = win.frame_payload(at, plen) else {
            return Ok(None);
        };
        if let Some(e) = payload_format_error(name, payload) {
            return Err(e);
        }
        let Ok(frame) = decode_wal_frame(payload) else {
            return Ok(None);
        };
        // A valid frame after a tear proves corruption if its `synced` watermark already covered
        // `torn`, or if its timestamp is not newer than `torn`. Equality `ts == torn` with
        // `synced < torn` is valid when the torn frame was a non-timestamped `KIND_TXN_CHUNK` or
        // `KIND_TXN_ABORT` in the same unsynced group (or when the following frame is a
        // `TxnCommit` whose preceding chunk tore, `ADR-0081`).
        let bad_ts = match &frame {
            WalFrame::TxnCommit(tc) => tc.commit_ts < torn,
            _ if torn_is_chunk_or_abort => frame.first_ts().is_some_and(|ts| ts < torn),
            _ => frame.first_ts().is_some_and(|ts| ts <= torn),
        };
        if synced >= torn || bad_ts {
            return Ok(None);
        }
        lost += 1;
        let frame_end = at.saturating_add((FRAME_HEADER + plen) as u64);
        last_nonzero_end = last_nonzero_end.max(frame_end);
        at = frame_end;
    }
    if at < file_len {
        let rem = usize::try_from(file_len - at).unwrap_or(MIN_PLAUSIBLE_FRAME);
        let tail = win.slice_at(at, rem)?;
        if let Some(idx) = tail.iter().rposition(|&b| b != 0) {
            last_nonzero_end = last_nonzero_end.max(at.saturating_add(idx as u64 + 1));
        }
    }
    Ok(Some((lost, last_nonzero_end.saturating_sub(pos))))
}

#[cfg(test)]
fn torn_header(data: &[u8]) -> bool {
    let area = if data.get(7) == Some(&1) {
        16
    } else {
        HEADER_LEN
    };
    data.get(area..)
        .is_none_or(|rest| rest.iter().all(|b| *b == 0))
}

fn torn_header_window(head: &[u8], win: &mut SegmentWindow<'_>) -> Result<bool> {
    let area = if head.get(7) == Some(&1) {
        16
    } else {
        HEADER_LEN as u64
    };
    win.all_zero_from(area)
}

fn corrupted_at(file: &str, offset: u64, reason: impl Into<String>) -> Error {
    Error::WalCorrupted {
        file: file.to_owned(),
        offset,
        reason: reason.into(),
    }
}

/// On-disk location of one verified `KIND_TXN_CHUNK` payload (ADR-0081), stored in [`WalEntry`]
/// so recovery can stream chunk mutations on demand with O(1) RAM per chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkLoc {
    /// Segment file holding the chunk.
    pub file: String,
    /// Byte offset of the chunk's payload (after the 16-byte frame header).
    pub payload_offset: u64,
    /// Byte length of the chunk payload (`<= MAX_CHUNK`).
    pub payload_len: u32,
    /// CRC32C of the chunk payload.
    pub payload_crc: u32,
}

/// Reads and decodes one chunk previously indexed by [`WalReader`], verifying its payload CRC.
pub fn read_chunk(vfs: &dyn Vfs, loc: &ChunkLoc) -> Result<TxnChunkRecord> {
    let rf = vfs.open_read(&loc.file)?;
    let buf = rf.read_at(loc.payload_offset, loc.payload_len as usize)?;
    if buf.len() != loc.payload_len as usize {
        return Err(corrupted_at(
            &loc.file,
            loc.payload_offset,
            format!(
                "short read of txn chunk: got {}, expected {}",
                buf.len(),
                loc.payload_len
            ),
        ));
    }
    let crc = crate::crc32c(&buf);
    if crc != loc.payload_crc {
        return Err(corrupted_at(
            &loc.file,
            loc.payload_offset,
            format!(
                "txn chunk payload CRC mismatch: got {crc:#x}, expected {:#x}",
                loc.payload_crc
            ),
        ));
    }
    decode_txn_chunk(&buf)
        .map_err(|reason| corrupted_at(&loc.file, loc.payload_offset, format!("chunk: {reason}")))
}

/// A record read from the WAL and where it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalEntry {
    /// The record (for a chunked commit, `Record::Commit` with any trailing mutations; the
    /// preceding chunk mutations are referenced by `chunks`).
    pub record: Record,
    /// Segment file.
    pub file: String,
    /// Offset of the frame.
    pub offset: u64,
    /// Verified preceding `KIND_TXN_CHUNK` locations in `chunk_no` order (empty for normal records).
    pub chunks: Vec<ChunkLoc>,
}

/// Result of [`read_wal`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalScan {
    /// Records with `commit_ts > after`, dense and in order.
    pub entries: Vec<WalEntry>,
    /// The last segment ended in a torn frame or a torn header.
    pub torn_tail: bool,
    /// Valid frames after an accepted tear (a torn group, ADR-0023 decision 5), dropped.
    pub lost_after_tear: u64,
}

/// Reads all records with `commit_ts > after`: every entry of a [`WalReader`], collected.
pub fn read_wal(vfs: &dyn Vfs, after: Timestamp) -> Result<WalScan> {
    let mut reader = WalReader::new(vfs, after)?;
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry()? {
        entries.push(entry);
    }
    Ok(WalScan {
        entries,
        torn_tail: reader.torn_tail(),
        lost_after_tear: reader.lost_after_tear(),
    })
}

/// Streams and checksum-verifies every WAL segment needed after `after` in bounded memory
/// (`WAL_READ_WINDOW`), returning `(segments_checked, bytes_checked)`.
///
/// When `require_clean_tail` is `true`, a torn tail on the final segment is reported as
/// [`Error::WalCorrupted`].
pub fn verify_wal_segments(
    vfs: &dyn Vfs,
    after: Timestamp,
    require_clean_tail: bool,
) -> Result<(u64, u64)> {
    let all = list_segments(vfs)?;
    let mut reader = WalReader::new(vfs, after)?;
    let mut seen_segments: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    while reader.next_entry()?.is_some() {
        if let Some(name) = reader.last_segment_name() {
            seen_segments.insert(name.to_owned());
        }
    }
    if let Some(name) = reader.last_segment_name() {
        seen_segments.insert(name.to_owned());
    }
    if require_clean_tail && reader.torn_tail() {
        let file = reader.last_segment_name().unwrap_or("wal").to_owned();
        return Err(Error::WalCorrupted {
            file,
            offset: 0,
            reason: "WAL segment ended with a torn tail".to_owned(),
        });
    }
    // Also verify header & length of any segment after `after` that contained zero post-`after`
    // records (e.g. a freshly sealed empty tail segment).
    let mut bytes_checked = 0u64;
    let mut segments_checked = 0u64;
    for (_, name) in all {
        if seen_segments.contains(&name) {
            segments_checked += 1;
            if let Ok(rf) = vfs.open_read(&name) {
                bytes_checked = bytes_checked.saturating_add(rf.len().unwrap_or(0));
            }
        }
    }
    Ok((segments_checked, bytes_checked))
}

/// Verifies a single WAL segment file's header and frame checksums in bounded memory
/// (`WAL_READ_WINDOW`), returning the segment's byte length.
pub fn verify_wal_segment_file(vfs: &dyn Vfs, name: &str, allow_torn_tail: bool) -> Result<u64> {
    let Some(name_ts) = parse_segment_name(name) else {
        return Err(Error::WalCorrupted {
            file: name.to_owned(),
            offset: 0,
            reason: "invalid WAL segment filename".to_owned(),
        });
    };
    let rf = vfs.open_read(name)?;
    let mut win = OwnedSegmentWindow::open(rf, WAL_READ_WINDOW.max(HEADER_LEN))?;
    let file_len = win.file_len;
    if file_len < HEADER_LEN as u64 {
        if allow_torn_tail {
            return Ok(file_len);
        }
        return Err(Error::WalCorrupted {
            file: name.to_owned(),
            offset: 0,
            reason: "WAL segment header truncated".to_owned(),
        });
    }
    let head = win.with(|w| Ok(w.slice_at(0, HEADER_LEN)?.to_vec()))?;
    let header = match classify(&head) {
        SegmentClass::Current(h) => {
            if h.first_commit_ts != name_ts {
                return Err(Error::WalCorrupted {
                    file: name.to_owned(),
                    offset: 0,
                    reason: format!(
                        "WAL segment header first_commit_ts {} != filename {}",
                        h.first_commit_ts.get(),
                        name_ts.get()
                    ),
                });
            }
            h
        }
        SegmentClass::Invalid if allow_torn_tail => return Ok(file_len),
        SegmentClass::Invalid => {
            return Err(Error::WalCorrupted {
                file: name.to_owned(),
                offset: 0,
                reason: "WAL segment header invalid or CRC mismatch".to_owned(),
            });
        }
        SegmentClass::Other(v) => {
            return Err(Error::UnsupportedFormat {
                kind: rizzdb_core::FormatKind::WalSegment,
                file: name.to_owned(),
                found: u32::from(v),
                expected: u32::from(SEGMENT_FORMAT),
            });
        }
    };
    let mut pos = HEADER_LEN as u64;
    while pos < file_len {
        let starts_zero = win.with(|w| Ok(w.slice_at(pos, 1)?.first() == Some(&0)))?;
        if starts_zero && win.with(|w| w.all_zero_from(pos))? {
            break;
        }
        let next_pos = win.with(|w| {
            let Some((plen, _)) = w.checked_frame_at(pos, &header)? else {
                return Ok(None);
            };
            Ok(Some(pos + (FRAME_HEADER + plen) as u64))
        })?;
        match next_pos {
            Some(np) => pos = np,
            None if allow_torn_tail => break,
            None => {
                return Err(Error::WalCorrupted {
                    file: name.to_owned(),
                    offset: pos,
                    reason: "WAL frame CRC mismatch or truncated frame".to_owned(),
                });
            }
        }
    }
    Ok(file_len)
}

/// One segment as read by [`WalReader::next_segment`].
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
    /// Trailing bytes discarded due to a torn header or torn frame (`ADR-0101`).
    pub discarded_tail_bytes: u64,
    /// Valid frames after the tear of an accepted torn group (ADR-0023 decision 5): never
    /// known durable, dropped with the torn frame. Zero for a plain torn tail.
    pub lost_after_tear: u64,
}

struct ActiveSegment {
    name: String,
    name_ts: Timestamp,
    last: bool,
    header: SegmentHeader,
    seg_next: Timestamp,
    pos: u64,
    win: OwnedSegmentWindow,
}

enum OpenSegmentOutcome {
    Opened(ActiveSegment),
    TornHeader {
        name: String,
        first_commit_ts: Timestamp,
        discarded_tail_bytes: u64,
    },
    End,
}

enum FrameStep {
    Entry(Box<WalEntry>),
    SegmentDone {
        torn_tail: bool,
        discarded_tail_bytes: u64,
        lost_after_tear: u64,
    },
}

/// Streaming WAL reader: applies the header, frame, density, torn-tail, and format rules of
/// [`read_wal`] using a bounded [`WAL_READ_WINDOW`] sliding window, yielding either one record at
/// a time ([`WalReader::next_entry`]) or one segment at a time ([`WalReader::next_segment`]).
/// Segments whose every record is at or below `after` are skipped unread.
pub struct WalReader<'a> {
    vfs: &'a dyn Vfs,
    after: Timestamp,
    segments: Vec<(Timestamp, String)>,
    /// Index of the next segment to open.
    next: usize,
    /// The next record timestamp a read segment must reach.
    expected: Timestamp,
    first_read: bool,
    done: bool,
    window_size: usize,
    active: Option<ActiveSegment>,
    pending: Option<Box<WalEntry>>,
    torn_tail: bool,
    discarded_tail_bytes: u64,
    lost_after_tear: u64,
    last_segment: Option<(Timestamp, String)>,
    /// Indexed `KIND_TXN_CHUNK` locations by `(txn_id, chunk_no)` for in-flight chunked txns.
    chunk_index: HashMap<TxnId, BTreeMap<u32, ChunkLoc>>,
    /// Highest `TxnId` observed in any valid WAL frame (including uncommitted chunks and aborts,
    /// `ADR-0081`), so recovery never reuses a transaction id whose orphan chunks remain on disk.
    max_seen_txn_id: Option<TxnId>,
}

impl<'a> WalReader<'a> {
    /// A reader of the records after `after` over the segments listed now.
    ///
    /// # Errors
    ///
    /// The listing's I/O error.
    pub fn new(vfs: &'a dyn Vfs, after: Timestamp) -> Result<Self> {
        Self::with_window_size(vfs, after, WAL_READ_WINDOW)
    }

    /// [`WalReader::new`] with a custom read window size (tests use small windows to exercise
    /// multi-window boundary crossings).
    pub fn with_window_size(
        vfs: &'a dyn Vfs,
        after: Timestamp,
        window_size: usize,
    ) -> Result<Self> {
        if after.get() == u64::MAX {
            return Err(Error::WalCorrupted {
                file: "wal".to_owned(),
                offset: 0,
                reason: "WAL replay point at u64::MAX cannot advance".to_owned(),
            });
        }
        Ok(Self {
            vfs,
            after,
            segments: list_segments(vfs)?,
            next: 0,
            expected: after.next(),
            first_read: true,
            done: false,
            window_size: window_size.max(HEADER_LEN),
            active: None,
            pending: None,
            torn_tail: false,
            discarded_tail_bytes: 0,
            lost_after_tear: 0,
            last_segment: None,
            chunk_index: HashMap::new(),
            max_seen_txn_id: None,
        })
    }

    fn record_txn_id(slot: &mut Option<TxnId>, txn_id: TxnId) {
        *slot = Some(slot.map_or(txn_id, |prev| prev.max(txn_id)));
    }

    fn note_txn_id(&mut self, txn_id: TxnId) {
        Self::record_txn_id(&mut self.max_seen_txn_id, txn_id);
    }

    /// Highest `TxnId` seen across every valid WAL frame scanned so far (including uncommitted
    /// `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` frames in covered and active segments, `ADR-0081`).
    pub fn max_seen_txn_id(&self) -> Option<TxnId> {
        self.max_seen_txn_id
    }

    /// Whether at least one WAL segment exists in the directory.
    pub fn has_segments(&self) -> bool {
        !self.segments.is_empty()
    }

    /// Whether the last segment ended in a torn frame or a torn header.
    pub fn torn_tail(&self) -> bool {
        self.torn_tail
    }

    /// Trailing bytes discarded from the last WAL segment due to a torn header or torn frame.
    pub fn discarded_tail_bytes(&self) -> u64 {
        self.discarded_tail_bytes
    }

    /// Valid frames dropped after an accepted tear (`ADR-0023` decision 5).
    pub fn lost_after_tear(&self) -> u64 {
        self.lost_after_tear
    }

    /// Name of the most recently opened segment, if any.
    pub fn last_segment_name(&self) -> Option<&str> {
        self.last_segment.as_ref().map(|(_, n)| n.as_str())
    }

    /// `first_commit_ts` of the most recently opened segment, if any.
    pub fn current_segment_first_ts(&self) -> Option<Timestamp> {
        self.last_segment.as_ref().map(|(ts, _)| *ts)
    }

    /// Streams the next record with `commit_ts > after` one frame at a time without buffering a
    /// whole segment's bytes or decoded records in memory. Returns `Ok(None)` at the end of the
    /// WAL or after an accepted torn tail.
    ///
    /// # Errors
    ///
    /// Same validation, format, and I/O errors as [`WalReader::next_segment`]. After an error the
    /// reader yields nothing more.
    pub fn next_entry(&mut self) -> Result<Option<WalEntry>> {
        if self.done {
            return Ok(None);
        }
        let res = self.read_next_entry();
        if res.is_err() || matches!(res, Ok(None)) {
            self.done = true;
            self.active = None;
        }
        res
    }

    /// Streams the next record from the **currently open** segment only (`None` once the current
    /// segment ends or hits an accepted torn tail), checking frame and format rules without
    /// opening subsequent segments (`StopBefore` loss accounting in `recovery::replay`).
    pub(crate) fn next_entry_in_current_segment(&mut self) -> Result<Option<WalEntry>> {
        if self.done || self.active.is_none() {
            return Ok(None);
        }
        match self.step_active_frame() {
            Ok(FrameStep::Entry(entry)) => Ok(Some(*entry)),
            Ok(FrameStep::SegmentDone {
                torn_tail,
                discarded_tail_bytes,
                lost_after_tear,
            }) => {
                self.active = None;
                self.torn_tail |= torn_tail;
                self.discarded_tail_bytes = self
                    .discarded_tail_bytes
                    .saturating_add(discarded_tail_bytes);
                self.lost_after_tear += lost_after_tear;
                if torn_tail {
                    self.done = true;
                }
                Ok(None)
            }
            Err(e) => {
                self.done = true;
                self.active = None;
                Err(e)
            }
        }
    }

    fn read_next_entry(&mut self) -> Result<Option<WalEntry>> {
        loop {
            if self.active.is_none() {
                match self.open_next_segment()? {
                    OpenSegmentOutcome::Opened(seg) => {
                        self.last_segment = Some((seg.name_ts, seg.name.clone()));
                        self.active = Some(seg);
                    }
                    OpenSegmentOutcome::TornHeader {
                        name,
                        first_commit_ts,
                        discarded_tail_bytes,
                    } => {
                        self.last_segment = Some((first_commit_ts, name));
                        self.torn_tail = true;
                        self.discarded_tail_bytes = self
                            .discarded_tail_bytes
                            .saturating_add(discarded_tail_bytes);
                        self.done = true;
                        return Ok(None);
                    }
                    OpenSegmentOutcome::End => {
                        self.done = true;
                        return Ok(None);
                    }
                }
            }
            match self.step_active_frame()? {
                FrameStep::Entry(entry) => return Ok(Some(*entry)),
                FrameStep::SegmentDone {
                    torn_tail,
                    discarded_tail_bytes,
                    lost_after_tear,
                } => {
                    self.active = None;
                    self.torn_tail |= torn_tail;
                    self.discarded_tail_bytes = self
                        .discarded_tail_bytes
                        .saturating_add(discarded_tail_bytes);
                    self.lost_after_tear += lost_after_tear;
                    if torn_tail {
                        self.done = true;
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// The next segment holding (or able to hold) records after `after`; `None` after the last
    /// one or a torn tail.
    ///
    /// # Errors
    ///
    /// `WalCorrupted` for a rule violation (missing or misnamed segment, invalid header that is
    /// not a torn tail, invalid frame before a valid one that is not an accepted torn group, a
    /// gap, a CRC-valid frame that does not decode); `UnsupportedFormat` naming the segment for a
    /// segment of another format it must read (covered ones are skipped unread) or a CRC-valid
    /// frame of another payload format; I/O errors. After an error the reader yields
    /// nothing more.
    pub fn next_segment(&mut self) -> Result<Option<WalSegment>> {
        if self.done {
            return Ok(None);
        }
        let result = self.read_next_segment();
        if !matches!(&result, Ok(Some(s)) if !s.torn_tail) {
            self.done = true;
            self.active = None;
        }
        result
    }

    fn read_next_segment(&mut self) -> Result<Option<WalSegment>> {
        if self.active.is_none() {
            match self.open_next_segment()? {
                OpenSegmentOutcome::Opened(seg) => {
                    self.last_segment = Some((seg.name_ts, seg.name.clone()));
                    self.active = Some(seg);
                }
                OpenSegmentOutcome::TornHeader {
                    name,
                    first_commit_ts,
                    discarded_tail_bytes,
                } => {
                    self.last_segment = Some((first_commit_ts, name.clone()));
                    self.torn_tail = true;
                    self.discarded_tail_bytes = self
                        .discarded_tail_bytes
                        .saturating_add(discarded_tail_bytes);
                    return Ok(Some(WalSegment {
                        name,
                        first_commit_ts,
                        entries: Vec::new(),
                        torn_tail: true,
                        discarded_tail_bytes,
                        lost_after_tear: 0,
                    }));
                }
                OpenSegmentOutcome::End => return Ok(None),
            }
        }
        let (name, first_commit_ts) = {
            let Some(seg) = self.active.as_ref() else {
                return Err(corrupted_at("", 0, "missing active WAL segment"));
            };
            (seg.name.clone(), seg.name_ts)
        };
        let mut entries = Vec::new();
        loop {
            match self.step_active_frame()? {
                FrameStep::Entry(entry) => entries.push(*entry),
                FrameStep::SegmentDone {
                    torn_tail,
                    discarded_tail_bytes,
                    lost_after_tear,
                } => {
                    self.active = None;
                    self.torn_tail |= torn_tail;
                    self.discarded_tail_bytes = self
                        .discarded_tail_bytes
                        .saturating_add(discarded_tail_bytes);
                    self.lost_after_tear += lost_after_tear;
                    return Ok(Some(WalSegment {
                        name,
                        first_commit_ts,
                        entries,
                        torn_tail,
                        discarded_tail_bytes,
                        lost_after_tear,
                    }));
                }
            }
        }
    }

    fn scan_covered_segment_for_chunks(&mut self, name: &str) -> Result<()> {
        let Ok(file) = self.vfs.open_read(name) else {
            return Ok(());
        };
        let mut win = OwnedSegmentWindow::open(file, self.window_size)?;
        let head = win.with(|w| Ok(w.slice_at(0, HEADER_LEN)?.to_vec()))?;
        let SegmentClass::Current(header) = classify(&head) else {
            // Covered segments of other formats cannot carry format-8 chunks and stay unread.
            return Ok(());
        };
        let mut pos = HEADER_LEN as u64;
        while pos < win.file_len {
            let starts_zero = win.with(|w| Ok(w.slice_at(pos, 1)?.first() == Some(&0)))?;
            if starts_zero && win.with(|w| w.all_zero_from(pos))? {
                break;
            }
            enum CoveredFrame {
                Chunk {
                    txn_id: TxnId,
                    chunk_no: u32,
                    loc: ChunkLoc,
                    frame_len: u64,
                },
                Abort {
                    txn_id: TxnId,
                    frame_len: u64,
                },
                CommitDone {
                    txn_id: TxnId,
                    frame_len: u64,
                },
                Skip {
                    frame_len: u64,
                },
                Stop,
            }
            let step = win.with(|w| {
                let Some((plen, _)) = w.checked_frame_at(pos, &header)? else {
                    return Ok(CoveredFrame::Stop);
                };
                let frame_len = (FRAME_HEADER + plen) as u64;
                let Some(payload) = w.frame_payload(pos, plen) else {
                    return Ok(CoveredFrame::Stop);
                };
                if payload.first() != Some(&FORMAT_VERSION) {
                    return Ok(CoveredFrame::Skip { frame_len });
                }
                match payload.get(1).copied() {
                    Some(KIND_TXN_CHUNK) => {
                        if let Ok(WalFrame::TxnChunk(c)) = decode_wal_frame(payload) {
                            let payload_crc = crate::crc32c(payload);
                            return Ok(CoveredFrame::Chunk {
                                txn_id: c.txn_id,
                                chunk_no: c.chunk_no,
                                loc: ChunkLoc {
                                    file: name.to_owned(),
                                    payload_offset: pos + FRAME_HEADER as u64,
                                    payload_len: plen as u32,
                                    payload_crc,
                                },
                                frame_len,
                            });
                        }
                        Ok(CoveredFrame::Skip { frame_len })
                    }
                    Some(KIND_TXN_ABORT) => {
                        if let Ok(WalFrame::TxnAbort(a)) = decode_wal_frame(payload) {
                            return Ok(CoveredFrame::Abort {
                                txn_id: a.txn_id,
                                frame_len,
                            });
                        }
                        Ok(CoveredFrame::Skip { frame_len })
                    }
                    Some(KIND_TXN_COMMIT) => {
                        if let Ok(WalFrame::TxnCommit(tc)) = decode_wal_frame(payload) {
                            return Ok(CoveredFrame::CommitDone {
                                txn_id: tc.txn_id,
                                frame_len,
                            });
                        }
                        Ok(CoveredFrame::Skip { frame_len })
                    }
                    _ => Ok(CoveredFrame::Skip { frame_len }),
                }
            })?;
            match step {
                CoveredFrame::Chunk {
                    txn_id,
                    chunk_no,
                    loc,
                    frame_len,
                } => {
                    self.note_txn_id(txn_id);
                    self.chunk_index
                        .entry(txn_id)
                        .or_default()
                        .insert(chunk_no, loc);
                    pos += frame_len;
                }
                CoveredFrame::Abort { txn_id, frame_len }
                | CoveredFrame::CommitDone { txn_id, frame_len } => {
                    self.note_txn_id(txn_id);
                    self.chunk_index.remove(&txn_id);
                    pos += frame_len;
                }
                CoveredFrame::Skip { frame_len } => pos += frame_len,
                CoveredFrame::Stop => break,
            }
        }
        Ok(())
    }

    fn open_next_segment(&mut self) -> Result<OpenSegmentOutcome> {
        let after = self.after;
        while self.next < self.segments.len() {
            let i = self.next;
            self.next += 1;
            let last = i + 1 == self.segments.len();
            if !last && self.segments[i + 1].0 <= after.next() {
                let name = self.segments[i].1.clone();
                self.scan_covered_segment_for_chunks(&name)?;
                continue; // every timestamped record here is <= after
            }
            let (name_ts, name) = self.segments[i].clone();
            let file = self.vfs.open_read(&name)?;
            let mut win = OwnedSegmentWindow::open(file, self.window_size)?;
            let head = win.with(|w| Ok(w.slice_at(0, HEADER_LEN)?.to_vec()))?;
            // Run the format classifier first, before the name and contiguity checks.
            if let Some(e) = segment_format_error(&name, &head) {
                return Err(e);
            }
            let header = SegmentHeader::parse(&head).filter(|h| h.first_commit_ts == name_ts);
            if name_ts == Timestamp::ZERO {
                return Err(corrupted_at(&name, 0, "segments start at timestamp 1"));
            }
            // Contiguity by name is checked before a torn header is accepted, so a missing
            // segment cannot hide behind a torn last segment.
            let expected = self.expected;
            if self.first_read {
                if name_ts > expected {
                    return Err(corrupted_at(
                        &name,
                        0,
                        format!("segment starts at {name_ts}, expected <= {expected}"),
                    ));
                }
            } else if name_ts != expected {
                return Err(corrupted_at(
                    &name,
                    0,
                    format!("segment starts at {name_ts}, expected {expected}"),
                ));
            }
            let Some(header) = header else {
                if last && win.with(|w| torn_header_window(&head, w))? {
                    let discarded_tail_bytes = head
                        .iter()
                        .rposition(|&b| b != 0)
                        .map_or(0, |idx| (idx + 1) as u64);
                    return Ok(OpenSegmentOutcome::TornHeader {
                        name,
                        first_commit_ts: name_ts,
                        discarded_tail_bytes,
                    });
                }
                return Err(corrupted_at(&name, 0, "invalid segment header"));
            };
            self.first_read = false;
            return Ok(OpenSegmentOutcome::Opened(ActiveSegment {
                name,
                name_ts,
                last,
                header,
                seg_next: name_ts,
                pos: HEADER_LEN as u64,
                win,
            }));
        }
        Ok(OpenSegmentOutcome::End)
    }

    fn step_active_frame(&mut self) -> Result<FrameStep> {
        if let Some(entry) = self.pending.take() {
            self.expected = entry.record.commit_ts().next();
            return Ok(FrameStep::Entry(entry));
        }
        let after = self.after;
        let Some(seg) = self.active.as_mut() else {
            return Err(corrupted_at("", 0, "missing active WAL segment"));
        };
        loop {
            if seg.pos >= seg.win.file_len {
                if !seg.last && seg.seg_next <= after {
                    return Err(corrupted_at(
                        &seg.name,
                        seg.win.file_len,
                        "segment ends before the checkpoint",
                    ));
                }
                return Ok(FrameStep::SegmentDone {
                    torn_tail: false,
                    discarded_tail_bytes: 0,
                    lost_after_tear: 0,
                });
            }
            let pos = seg.pos;
            let header = seg.header;
            let name = seg.name.clone();
            let last = seg.last;

            // A preallocated segment's zero tail (or zeros a crash left past the written frames)
            // is the end of the log in any segment. Check lazily when the next byte is zero.
            let starts_with_zero = seg.win.with(|w| {
                let first = w.slice_at(pos, 1)?;
                Ok(first.first() == Some(&0))
            })?;
            if starts_with_zero && seg.win.with(|w| w.all_zero_from(pos))? {
                if !last && seg.seg_next <= after {
                    return Err(corrupted_at(
                        &name,
                        seg.win.file_len,
                        "segment ends before the checkpoint",
                    ));
                }
                return Ok(FrameStep::SegmentDone {
                    torn_tail: false,
                    discarded_tail_bytes: 0,
                    lost_after_tear: 0,
                });
            }

            enum DecodedFrame {
                Valid {
                    frame: Box<WalFrame>,
                    frame_len: u64,
                    payload_len: u32,
                    payload_crc: u32,
                },
                Invalid,
            }

            let decoded = seg.win.with(|w| {
                let Some((plen, _)) = w.checked_frame_at(pos, &header)? else {
                    return Ok(DecodedFrame::Invalid);
                };
                let Some(payload) = w.frame_payload(pos, plen) else {
                    return Ok(DecodedFrame::Invalid);
                };
                if let Some(e) = payload_format_error(&name, payload) {
                    return Err(e);
                }
                let payload_crc = if payload.get(1) == Some(&KIND_TXN_CHUNK) {
                    crate::crc32c(payload)
                } else {
                    0
                };
                let frame = decode_wal_frame(payload)
                    .map_err(|reason| corrupted_at(&name, pos, format!("record: {reason}")))?;
                Ok(DecodedFrame::Valid {
                    frame: Box::new(frame),
                    frame_len: (FRAME_HEADER + plen) as u64,
                    payload_len: plen as u32,
                    payload_crc,
                })
            })?;

            match decoded {
                DecodedFrame::Valid {
                    frame,
                    frame_len,
                    payload_len,
                    payload_crc,
                } => match *frame {
                    WalFrame::Single(record) => {
                        let ts = record.commit_ts();
                        if ts != seg.seg_next {
                            return Err(corrupted_at(
                                &name,
                                pos,
                                format!("record {ts}, expected {}", seg.seg_next),
                            ));
                        }
                        let next_ts = ts.checked_next().ok_or_else(|| {
                            corrupted_at(&name, pos, format!("record ts {ts} overflows u64::MAX"))
                        })?;
                        seg.seg_next = next_ts;
                        seg.pos = pos + frame_len;
                        if ts > after {
                            self.expected = next_ts;
                            return Ok(FrameStep::Entry(Box::new(WalEntry {
                                record,
                                file: name,
                                offset: pos,
                                chunks: Vec::new(),
                            })));
                        }
                    }
                    WalFrame::Pair(cat, commit) => {
                        let cat_ts = cat.commit_ts;
                        let commit_ts = commit.commit_ts;
                        if cat_ts != seg.seg_next {
                            return Err(corrupted_at(
                                &name,
                                pos,
                                format!("record {cat_ts}, expected {}", seg.seg_next),
                            ));
                        }
                        let next_commit_ts = commit_ts.checked_next().ok_or_else(|| {
                            corrupted_at(
                                &name,
                                pos,
                                format!("mixed frame commit ts {commit_ts} overflows u64::MAX"),
                            )
                        })?;
                        seg.seg_next = next_commit_ts;
                        seg.pos = pos + frame_len;
                        let commit_entry = Box::new(WalEntry {
                            record: Record::Commit(commit),
                            file: name.clone(),
                            offset: pos,
                            chunks: Vec::new(),
                        });
                        if cat_ts > after {
                            self.expected = commit_ts;
                            self.pending = Some(commit_entry);
                            return Ok(FrameStep::Entry(Box::new(WalEntry {
                                record: Record::Catalog(cat),
                                file: name,
                                offset: pos,
                                chunks: Vec::new(),
                            })));
                        }
                        if commit_ts > after {
                            self.expected = next_commit_ts;
                            return Ok(FrameStep::Entry(commit_entry));
                        }
                    }
                    WalFrame::TxnChunk(chunk) => {
                        // Outside the dense-timestamp rule (ADR-0081): index by `(txn_id, chunk_no)`
                        // and advance file position without advancing `seg.seg_next`.
                        Self::record_txn_id(&mut self.max_seen_txn_id, chunk.txn_id);
                        let loc = ChunkLoc {
                            file: name,
                            payload_offset: pos + FRAME_HEADER as u64,
                            payload_len,
                            payload_crc,
                        };
                        self.chunk_index
                            .entry(chunk.txn_id)
                            .or_default()
                            .insert(chunk.chunk_no, loc);
                        seg.pos = pos + frame_len;
                    }
                    WalFrame::TxnAbort(abort) => {
                        // Outside the dense-timestamp rule (ADR-0081): discard buffered chunks.
                        Self::record_txn_id(&mut self.max_seen_txn_id, abort.txn_id);
                        self.chunk_index.remove(&abort.txn_id);
                        seg.pos = pos + frame_len;
                    }
                    WalFrame::TxnCommit(tc) => {
                        Self::record_txn_id(&mut self.max_seen_txn_id, tc.txn_id);
                        let ts = tc.commit_ts;
                        if ts != seg.seg_next {
                            return Err(corrupted_at(
                                &name,
                                pos,
                                format!("record {ts}, expected {}", seg.seg_next),
                            ));
                        }
                        let next_ts = ts.checked_next().ok_or_else(|| {
                            corrupted_at(&name, pos, format!("record ts {ts} overflows u64::MAX"))
                        })?;
                        seg.seg_next = next_ts;
                        seg.pos = pos + frame_len;
                        let indexed = self.chunk_index.remove(&tc.txn_id).unwrap_or_default();
                        if ts > after {
                            // Verify exact chunk count `0..chunk_count` and running CRC (ADR-0081).
                            if indexed.len() != tc.chunk_count as usize {
                                return Err(corrupted_at(
                                    &name,
                                    pos,
                                    format!(
                                        "chunked commit {} (txn {}) expected {} chunks, found {}",
                                        ts,
                                        tc.txn_id,
                                        tc.chunk_count,
                                        indexed.len()
                                    ),
                                ));
                            }
                            let mut chunks = Vec::with_capacity(tc.chunk_count as usize);
                            let mut running_crc = 0u32;
                            for expected_no in 0..tc.chunk_count {
                                let Some(loc) = indexed.get(&expected_no) else {
                                    return Err(corrupted_at(
                                        &name,
                                        pos,
                                        format!(
                                            "chunked commit {} (txn {}) missing chunk {}",
                                            ts, tc.txn_id, expected_no
                                        ),
                                    ));
                                };
                                running_crc = accumulate_chunks_crc(running_crc, loc.payload_crc);
                                chunks.push(loc.clone());
                            }
                            if running_crc != tc.chunks_crc {
                                return Err(corrupted_at(
                                    &name,
                                    pos,
                                    format!(
                                        "chunked commit {} (txn {}) chunks CRC mismatch: got {running_crc:#x}, expected {:#x}",
                                        ts, tc.txn_id, tc.chunks_crc
                                    ),
                                ));
                            }
                            self.expected = next_ts;
                            return Ok(FrameStep::Entry(Box::new(WalEntry {
                                record: Record::Commit(CommitRecord {
                                    commit_ts: tc.commit_ts,
                                    txn_id: tc.txn_id,
                                    catalog_version: tc.catalog_version,
                                    mutations: tc.mutations,
                                }),
                                file: name,
                                offset: pos,
                                chunks,
                            })));
                        }
                    }
                },
                DecodedFrame::Invalid => {
                    let last_ts = Timestamp::new(seg.seg_next.get().saturating_sub(1));
                    if last
                        && let Some((lost, discarded_tail_bytes)) = seg
                            .win
                            .with(|w| torn_group_window(&name, w, pos, last_ts, &header))?
                    {
                        return Ok(FrameStep::SegmentDone {
                            torn_tail: true,
                            discarded_tail_bytes,
                            lost_after_tear: lost,
                        });
                    }
                    return Err(corrupted_at(&name, pos, "invalid frame"));
                }
            }
        }
    }

    /// The operator option's loss scan: over any unread frames of the current open segment and
    /// all segments not yet opened, counts the CRC-valid frames (no decode beyond the timestamp)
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
        if let Some(p) = self.pending.take() {
            count += 1;
            last = last.max(Some(p.record.commit_ts()));
        }
        if let Some(mut seg) = self.active.take() {
            let header = seg.header;
            let mut pos = seg.pos;
            seg.win.with(|w| {
                while let Some((n, ts, len)) = frame_ts_at_window(w, pos, &header)? {
                    count += n;
                    if let Some(ts) = ts {
                        last = last.max(Some(ts));
                    }
                    pos += len;
                }
                Ok(())
            })?;
        }
        while self.next < self.segments.len() {
            let name = self.segments[self.next].1.clone();
            self.next += 1;
            let file = self.vfs.open_read(&name)?;
            let mut win = SegmentWindow::open(&*file, self.window_size)?;
            let head = win.slice_at(0, HEADER_LEN)?.to_vec();
            let Some(header) = SegmentHeader::parse(&head) else {
                continue;
            };
            let mut pos = HEADER_LEN as u64;
            while let Some((n, ts, len)) = frame_ts_at_window(&mut win, pos, &header)? {
                count += n;
                if let Some(ts) = ts {
                    last = last.max(Some(ts));
                }
                pos += len;
            }
        }
        Ok((count, last))
    }
}

/// The record count, last record timestamp (if timestamped), and total length of a CRC-valid frame
/// at `pos`, without decoding the record beyond its kind byte (offset 1) and timestamp (offset 3).
fn frame_ts_at_window(
    win: &mut SegmentWindow<'_>,
    pos: u64,
    header: &SegmentHeader,
) -> Result<Option<(u64, Option<Timestamp>, u64)>> {
    let Some((plen, _)) = win.checked_frame_at(pos, header)? else {
        return Ok(None);
    };
    let Some(payload) = win.frame_payload(pos, plen) else {
        return Ok(None);
    };
    let frame_len = (FRAME_HEADER + plen) as u64;
    if matches!(
        payload.get(1).copied(),
        Some(KIND_TXN_CHUNK | KIND_TXN_ABORT)
    ) {
        // Non-timestamped chunk/abort frames (ADR-0081) carry `txn_id`, not a commit timestamp,
        // and are not committed records.
        return Ok(Some((0, None, frame_len)));
    }
    let Some(ts_bytes) = payload.get(3..11) else {
        return Ok(None);
    };
    let Ok(ts_arr): std::result::Result<[u8; 8], _> = ts_bytes.try_into() else {
        return Ok(None);
    };
    let ts = Timestamp::new(u64::from_le_bytes(ts_arr));
    if payload.get(1) == Some(&crate::codec::KIND_CATALOG_AND_COMMIT) {
        let Some(next_ts) = ts.checked_next() else {
            return Ok(None);
        };
        return Ok(Some((2, Some(next_ts), frame_len)));
    }
    Ok(Some((1, Some(ts), frame_len)))
}

/// Sub-buckets per power of two of [`SyncStats`]'s histogram.
const SYNC_SUB: usize = 16;
/// Powers of two of [`SyncStats`]'s histogram (nanoseconds up to about 69 s).
const SYNC_OCTAVES: usize = 36;

/// Durations of the WAL's `sync_data` calls:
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

/// What a writer shares with its sync points (ADR-0023 decision 2.3): the permanent failure
/// flag, the synced-through timestamp and the sync statistics.
#[derive(Debug)]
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
    /// Serializes every `sync_data` of the WAL with the failure flag's update: the handles
    /// share one open file description, and a concurrent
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
    /// The database's segments, for cleanup without listing.
    segments: SegmentList,
    /// Consecutive failed spare creations.
    spare_failures: AtomicU64,
    /// Calls of `SpareMaker::make` to skip before the next attempt (backoff).
    spare_skip: AtomicU64,
    /// Target size (bytes) for the next preallocated segment / spare, doubling on rollover up
    /// to `WalWriter::segment_size`.
    next_segment_size: AtomicU64,
}

impl Default for WalShared {
    fn default() -> Self {
        Self {
            failed: AtomicBool::new(false),
            durable: AtomicU64::new(0),
            stats: Mutex::new(SyncStats::default()),
            sync_lock: Mutex::new(()),
            spare: Mutex::new(None),
            spare_seq: AtomicU64::new(0),
            spares_used: AtomicU64::new(0),
            segments: SegmentList::default(),
            spare_failures: AtomicU64::new(0),
            spare_skip: AtomicU64::new(0),
            next_segment_size: AtomicU64::new(0),
        }
    }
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
        self.sync_inner(file, through, false)
    }

    /// Syncs `file` unconditionally (even when `durable >= through`), required before rolling over
    /// a segment that received untracked frames (`KIND_TXN_CHUNK` / `KIND_TXN_ABORT`, ADR-0081)
    /// after `appended_through` was already synced.
    fn sync_force(&self, file: &dyn SyncHandle, through: Timestamp) -> Result<Duration> {
        self.sync_inner(file, through, true)
    }

    fn sync_inner(
        &self,
        file: &dyn SyncHandle,
        through: Timestamp,
        force: bool,
    ) -> Result<Duration> {
        let _serial = self
            .sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.failed() {
            return Err(Error::CommitOutcomeUnknown);
        }
        if !force && self.durable.load(Ordering::Acquire) >= through.get() {
            return Ok(Duration::ZERO);
        }
        #[allow(clippy::disallowed_methods)] // WAL sync timing only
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

/// A sync point (`WalWriter::sync_point`): the appended-through timestamp and a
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

/// Starting segment size for adaptive WAL preallocation (1 MiB). When `preallocate` is enabled
/// and the configured `segment_size` exceeds this floor, the initial segment and first spare
/// start at `1 MiB` and subsequent rollovers double monotonically (`1 → 1 → 2 → 4 → 8 → ... →
/// segment_size`), keeping small databases at `≤ 2 MiB` WAL while sustained writers ramp smoothly
/// to full `segment_size`.
const ADAPTIVE_MIN_SEGMENT_SIZE: u64 = 1024 * 1024;

/// Appends records to segments this writer created (ADR-0002; group commit, ADR-0023: frames are
/// appended unsynced and synced through [`SyncPoint`]s).
pub struct WalWriter {
    vfs: Arc<dyn Vfs>,
    /// Maximum configured segment size.
    segment_size: u64,
    /// Size of the currently open segment (`<= segment_size`); equals the preallocated file length
    /// when `preallocate` is enabled so `sync_data` never records a size change before rollover.
    current_segment_size: u64,
    file: Box<dyn VfsFile>,
    /// The current segment's sync handle.
    handle: Arc<dyn SyncHandle>,
    header: SegmentHeader,
    len: u64,
    frames: u64,
    /// The highest timestamp appended (the timestamp before the first segment's at create).
    appended_through: Timestamp,
    /// Whether the current segment holds untracked frames (`KIND_TXN_CHUNK` / `KIND_TXN_ABORT`,
    /// ADR-0081) that did not advance `appended_through` and must still be synced before rollover.
    untracked_dirty: bool,
    /// Whether newly created segments are preallocated to their target size.
    preallocate: bool,
    #[cfg(feature = "testing")]
    probe: Option<PhaseProbe>,
    shared: Arc<WalShared>,
    /// Encoded frame bytes appended since this writer was created (used by the checkpoint
    /// task's WAL-volume rule); shared so it can be read without the commit section.
    appended: Arc<std::sync::atomic::AtomicU64>,
    /// The last successful append's rollover and its sync of the old segment (the
    /// commit-section anatomy splits the WAL write into append and sync without another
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
    ) -> Result<Self> {
        Self::create_with(vfs, first_commit_ts, segment_size, false)
    }

    /// [`WalWriter::create`]; with `preallocate` every segment it creates is
    /// first written zero-filled to its target size ([`Vfs::create_preallocated`]) and synced
    /// with its header, so a commit's `sync_data` does not record a size change. When
    /// `segment_size` exceeds 1 MiB, preallocation starts at 1 MiB and doubles on each rollover
    /// up to `segment_size`. The reader treats the zero tail as the end of the log.
    pub fn create_with(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        preallocate: bool,
    ) -> Result<Self> {
        Self::create_with_initial_preallocate(
            vfs,
            first_commit_ts,
            segment_size,
            preallocate,
            preallocate,
        )
    }

    pub(crate) fn create_with_initial_preallocate(
        vfs: Arc<dyn Vfs>,
        first_commit_ts: Timestamp,
        segment_size: u64,
        preallocate_initial: bool,
        preallocate_future: bool,
    ) -> Result<Self> {
        let initial_size = if preallocate_future {
            segment_size.min(ADAPTIVE_MIN_SEGMENT_SIZE)
        } else {
            segment_size
        };
        let prealloc_len = preallocate_initial.then_some(initial_size);
        // Leftover spares of an earlier writer are never log data; a name of another shape
        // is not the engine's and stays.
        let spares: Vec<String> = vfs
            .list()?
            .into_iter()
            .filter(|n| is_spare_name(n))
            .collect();
        // Tolerantly: a junk spare never fails open or recovery (finding 4).
        for name in &spares {
            let _ = vfs.remove(name);
        }
        if !spares.is_empty() {
            let _ = vfs.sync_dir();
        }
        let previous = previous_salt(vfs.as_ref(), first_commit_ts)?;
        let (file, header) = new_segment(vfs.as_ref(), first_commit_ts, previous, prealloc_len)?;
        let handle: Arc<dyn SyncHandle> = file.sync_handle()?.into();
        let before = Timestamp::new(first_commit_ts.get().saturating_sub(1));
        let shared = Arc::new(WalShared {
            segments: SegmentList::new(list_segments(vfs.as_ref())?),
            next_segment_size: AtomicU64::new(initial_size),
            ..WalShared::default()
        });
        shared.durable.store(before.get(), Ordering::Release);
        Ok(Self {
            vfs,
            segment_size,
            current_segment_size: initial_size,
            file,
            handle,
            header,
            len: HEADER_LEN as u64,
            frames: 0,
            appended_through: before,
            untracked_dirty: false,
            preallocate: preallocate_future,
            #[cfg(feature = "testing")]
            probe: None,
            shared,
            appended: Arc::default(),
            last: LastWrite::default(),
        })
    }

    /// The database's segments in memory: seeded by this writer's listing at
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
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_probe(mut self, probe: Option<PhaseProbe>) -> Self {
        self.probe = probe;
        self
    }

    /// Records `phase` in the phase probe, if one is set (with the `testing` feature).
    #[cfg(feature = "testing")]
    fn mark(&self, phase: Phase) {
        mark(self.probe.as_ref(), phase);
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

    /// Ends the current segment cleanly: if it holds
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
        // If no committed record has been appended to the current segment yet (only untracked
        // `KIND_TXN_CHUNK` / `KIND_TXN_ABORT` frames from aborted or in-flight chunked txns),
        // every committed record `<= appended_through` is already in an earlier sealed segment.
        // Sync any untracked frames in place rather than replacing the active segment (which
        // shares `first_commit_ts == next` and may hold an in-flight chunked txn's chunks).
        if next <= self.header.first_commit_ts {
            if self.untracked_dirty {
                self.sync_for_rollover().map_err(|_: Error| {
                    self.shared.fail();
                    Error::CommitOutcomeUnknown
                })?;
            }
            return Ok(());
        }
        let sealed = (|| {
            self.sync_for_rollover()?;
            self.next_segment(next)
        })();
        sealed.map_err(|_: Error| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// The current sync point: the appended-through timestamp and the current segment's handle.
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

    /// Appends a record without syncing it (ADR-0023 decision 2.2). A rollover first syncs the
    /// old segment (raising the synced-through timestamp to its last frame), then creates the
    /// new segment. The frame carries the synced-through timestamp (ADR-0023 decision 5).
    ///
    /// # Errors
    ///
    /// `TransactionTooLarge` (nothing written, the writer stays usable); `Poisoned` after an
    /// earlier failure (nothing written);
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
        let ts = record.commit_ts();
        self.write(&payload, ts, ts).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// Appends an atomic `(CatalogRecord, CommitRecord)` pair in a single CRC32C-protected WAL
    /// frame (`KIND_CATALOG_AND_COMMIT`, `ADR-0060`) and syncs it durably.
    ///
    /// # Errors
    ///
    /// As [`WalWriter::append`].
    pub fn append_pair(&mut self, cat: &CatalogRecord, commit: &CommitRecord) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_catalog_and_commit(cat, commit);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        self.write(&payload, cat.commit_ts, commit.commit_ts)
            .map_err(|_| {
                self.shared.fail();
                Error::CommitOutcomeUnknown
            })?;
        let took = self
            .shared
            .sync(self.handle.as_ref(), self.appended_through)?;
        self.last.sync += took;
        Ok(())
    }

    /// Appends one chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081) without
    /// syncing or advancing `appended_through`. Returns `(payload_crc, segment_first_commit_ts)`
    /// so the caller can fold `payload_crc` into `chunks_crc` and retain the segment until commit
    /// or abort.
    ///
    /// # Errors
    ///
    /// `TransactionTooLarge` if the encoded chunk exceeds [`MAX_CHUNK`]; `Poisoned` after an
    /// earlier WAL failure; `CommitOutcomeUnknown` if the write fails (poisons the writer).
    pub fn append_chunk(&mut self, chunk: &TxnChunkRecord) -> Result<(u32, Timestamp)> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_chunk(chunk);
        if payload.len() > MAX_CHUNK {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let crc = crate::crc32c(&payload);
        let seg_ts = self.write_untracked(&payload).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared
            .segments
            .note_chunk_appended(chunk.txn_id, seg_ts);
        Ok((crc, seg_ts))
    }

    /// Appends an optional abort marker (`KIND_TXN_ABORT`, ADR-0081) without syncing or advancing
    /// `appended_through`.
    pub fn append_abort(&mut self, txn_id: TxnId) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_abort(&TxnAbortRecord { txn_id });
        self.write_untracked(&payload).map(|_| ()).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared.segments.note_chunk_aborted(txn_id);
        Ok(())
    }

    /// Appends the final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`,
    /// ADR-0081) without syncing it (group commit syncs it via [`WalWriter::sync_point`]).
    pub fn append_txn_commit_unsynced(&mut self, commit: &TxnCommitRecord) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        let payload = encode_txn_commit(commit);
        if payload.len() > MAX_RECORD {
            return Err(Error::TransactionTooLarge {
                size: payload.len(),
            });
        }
        let ts = commit.commit_ts;
        self.write(&payload, ts, ts).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })?;
        self.shared.segments.note_chunk_committed(commit.txn_id, ts);
        Ok(())
    }

    fn sync_for_rollover(&mut self) -> Result<Duration> {
        let dur = if self.untracked_dirty {
            self.shared
                .sync_force(self.handle.as_ref(), self.appended_through)?
        } else {
            self.shared
                .sync(self.handle.as_ref(), self.appended_through)?
        };
        self.untracked_dirty = false;
        Ok(dur)
    }

    fn write_untracked(&mut self, payload: &[u8]) -> Result<Timestamp> {
        let framed_len = (FRAME_HEADER + payload.len()) as u64;
        let next_ts = self.appended_through.next();
        let rollover = self.frames > 0
            && next_ts > self.header.first_commit_ts
            && self.len + framed_len > self.current_segment_size;
        let mut synced = Duration::ZERO;
        if rollover {
            #[cfg(feature = "testing")]
            self.mark(Phase::Rollover);
            synced = self.sync_for_rollover()?;
            self.next_segment(next_ts)?;
        }
        let framed = self.header.frame(payload, self.synced_through());
        #[cfg(feature = "testing")]
        self.mark(Phase::Append);
        self.file.append(&framed)?;
        self.untracked_dirty = true;
        self.last = LastWrite {
            sync: synced,
            rollover,
        };
        self.len += framed.len() as u64;
        self.frames += 1;
        self.appended
            .fetch_add(framed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(self.header.first_commit_ts)
    }

    /// Advances the WAL past `synced_ts` (made durable directly in the manifest, e.g. by a bulk
    /// load): syncs the current segment if non-empty, opens a fresh segment starting at
    /// `synced_ts + 1`, and raises `appended_through` and `durable` to `synced_ts`.
    ///
    /// # Errors
    ///
    /// `Poisoned` if the writer failed earlier; `CommitOutcomeUnknown` if the sync or segment
    /// creation fails (which poisons the writer).
    pub fn advance_to(&mut self, synced_ts: Timestamp) -> Result<()> {
        if self.shared.failed() {
            return Err(Error::Poisoned);
        }
        if self.frames > 0 {
            self.sync_for_rollover()?;
        }
        self.appended_through = synced_ts;
        self.shared
            .durable
            .fetch_max(synced_ts.get(), Ordering::Release);
        self.next_segment(synced_ts.next()).map_err(|_| {
            self.shared.fail();
            Error::CommitOutcomeUnknown
        })
    }

    /// Starts the segment at `first_commit_ts` (the old one is synced): a preallocated spare
    /// prepared outside the commit section ([`SpareMaker`]) is renamed to the segment's name and
    /// given its header (header sync, directory sync), so no zero-fill runs on the commit path;
    /// without a spare the segment is created (and preallocated) here.
    fn next_segment(&mut self, first_commit_ts: Timestamp) -> Result<()> {
        let (spare, planned_size) = {
            let mut slot = self
                .shared
                .spare
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let spare = slot.take();
            let planned_size = self.shared.next_segment_size.load(Ordering::Acquire);
            // Advance monotonically while holding `spare` so a concurrently waking `SpareMaker`
            // preallocates the doubled size and a late stale spare never regresses it.
            if self.preallocate {
                let next_after = planned_size.saturating_mul(2).min(self.segment_size);
                self.shared
                    .next_segment_size
                    .store(next_after, Ordering::Release);
            }
            (spare, planned_size)
        };
        let (file, header, actual_size) = match spare {
            // A failed rename (atomic: nothing renamed) drops the spare and falls back to the
            // inline creation (code review of 8b33d43, finding 3).
            Some(Spare {
                mut file,
                name,
                size,
            }) if self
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
                (file, header, size)
            }
            spare => {
                if let Some(Spare { file, name, .. }) = spare {
                    drop(file);
                    let _ = self.vfs.remove(&name);
                }
                let (file, header) = new_segment(
                    self.vfs.as_ref(),
                    first_commit_ts,
                    Some(self.header.salt),
                    self.preallocate.then_some(planned_size),
                )?;
                (file, header, planned_size)
            }
        };
        self.handle = file.sync_handle()?.into();
        self.file = file;
        self.header = header;
        self.current_segment_size = actual_size;
        self.len = HEADER_LEN as u64;
        self.frames = 0;
        self.untracked_dirty = false;
        self.shared.segments.push(first_commit_ts);
        Ok(())
    }

    /// The maker of preallocated spare segments (`None` without preallocation).
    pub fn spare_maker(&self) -> Option<SpareMaker> {
        self.preallocate.then(|| SpareMaker {
            vfs: self.vfs.clone(),
            shared: self.shared.clone(),
        })
    }

    /// Rollovers that used a spare segment (measurement).
    pub fn spares_used(&self) -> u64 {
        self.shared.spares_used.load(Ordering::Relaxed)
    }

    fn write(&mut self, payload: &[u8], first_ts: Timestamp, last_ts: Timestamp) -> Result<()> {
        let framed_len = (FRAME_HEADER + payload.len()) as u64;
        let rollover = self.frames > 0
            && self.len + framed_len > self.current_segment_size
            && first_ts > self.header.first_commit_ts;
        let mut synced = Duration::ZERO;
        if rollover {
            #[cfg(feature = "testing")]
            self.mark(Phase::Rollover);
            // The old segment is synced before the new one exists (decision 5: a tear can then
            // only be in the last segment).
            synced = self.sync_for_rollover()?;
            self.next_segment(first_ts)?;
        }
        // Framed after a rollover: the CRC carries the salt of the segment it goes into.
        let framed = self.header.frame(payload, self.synced_through());
        #[cfg(feature = "testing")]
        self.mark(Phase::Append);
        self.file.append(&framed)?;
        self.last = LastWrite {
            sync: synced,
            rollover,
        };
        self.appended_through = last_ts;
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
/// see them; a writer's creation removes leftovers (names of a spare's exact shape,
/// `wal-spare-<n:020>.spare`, only).
pub const SPARE_PREFIX: &str = "wal-spare-";

/// Whether `name` has the shape of a [`SpareMaker`] spare's name, `wal-spare-<n:020>.spare`.
pub fn is_spare_name(name: &str) -> bool {
    name.strip_prefix(SPARE_PREFIX)
        .and_then(|rest| rest.strip_suffix(".spare"))
        .is_some_and(|digits| digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// A preallocated, synced, unused file waiting to become the next segment.
struct Spare {
    file: Box<dyn VfsFile>,
    name: String,
    /// Exact preallocated byte length of `file` so rollover sets `current_segment_size` to match.
    size: u64,
}

impl std::fmt::Debug for Spare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spare")
            .field("name", &self.name)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Prepares the next preallocated segment outside the commit section (moving the zero-fill
/// and its sync off the commit path): a background step calls [`SpareMaker::make`];
/// the writer's next rollover renames the spare to the segment's name and writes its header.
/// A spare is never log data: it is named `wal-spare-<n>.spare` (no segment name, so recovery's
/// reader never lists it), holds only zeros, and the next writer's creation (open, recovery)
/// removes leftovers. A crash after the rename leaves a segment whose header is torn or valid,
/// followed by zeros: a torn empty last segment or an empty one.
#[derive(Clone)]
pub struct SpareMaker {
    vfs: Arc<dyn Vfs>,
    shared: Arc<WalShared>,
}

impl std::fmt::Debug for SpareMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpareMaker")
            .field(
                "next_size",
                &self.shared.next_segment_size.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl SpareMaker {
    /// Rollovers that used a spare segment (an atomic load: a change tells that the spare
    /// was taken and the next one is to be made).
    pub fn spares_used(&self) -> u64 {
        self.shared.spares_used.load(Ordering::Relaxed)
    }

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

    /// Creates the spare if none is ready: a preallocated file of the current adaptive target
    /// size, synced, the directory synced. Returns whether it made one. Takes no lock while
    /// writing.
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
        if take_skip(&self.shared.spare_skip) {
            return Ok(false);
        }
        let size = self.shared.next_segment_size.load(Ordering::Acquire);
        let n = self.shared.spare_seq.fetch_add(1, Ordering::Relaxed);
        // Not `.tmp`: checkpoint cleanup deletes temporary files.
        let name = format!("{SPARE_PREFIX}{n:020}.spare");
        let made = (|| {
            let mut file = self.vfs.create_preallocated(&name, size)?;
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
            *slot = Some(Spare { file, name, size });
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

/// Takes one skipped call off `skip` if any is left; returns whether one was taken. One
/// atomic update: two callers that both saw one skip left would otherwise wrap a
/// separate load and decrement to `u64::MAX`, which stopped preallocation for good.
fn take_skip(skip: &AtomicU64) -> bool {
    let mut cur = skip.load(Ordering::Relaxed);
    let taken = loop {
        let Some(next) = cur.checked_sub(1) else {
            break false;
        };
        match skip.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break true,
            Err(actual) => cur = actual,
        }
    };
    #[cfg(test)]
    SKIPS_TAKEN.with(|n| n.set(n.get() + u64::from(taken)));
    taken
}

#[cfg(test)]
thread_local! {
    /// Skips this thread took through [`take_skip`] (batch C review, finding 7: a test pins
    /// that `SpareMaker::make` skips through its one atomic update).
    static SKIPS_TAKEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
    if vfs.exists(&name)? {
        let tmp = format!("{SPARE_PREFIX}{:020}.spare", first_commit_ts.get());
        let mut file = match preallocate {
            Some(len) => vfs.create_preallocated(&tmp, len)?,
            None => vfs.create(&tmp)?,
        };
        file.append(&header.encode())?;
        file.sync()?;
        vfs.rename(&tmp, &name)?;
        vfs.sync_dir()?;
        return Ok((file, header));
    }
    let mut file = match preallocate {
        Some(len) => vfs.create_preallocated(&name, len)?,
        None => vfs.create(&name)?,
    };
    file.append(&header.encode())?;
    file.sync()?;
    vfs.sync_dir()?;
    Ok((file, header))
}

/// The salt of the newest segment before `first_commit_ts` with a valid header (current or of
/// another format), if it is a current one: the segment a new one at `first_commit_ts` follows.
fn previous_salt(vfs: &dyn Vfs, first_commit_ts: Timestamp) -> Result<Option<u64>> {
    for (ts, name) in list_segments(vfs)?.into_iter().rev() {
        if ts >= first_commit_ts {
            continue;
        }
        match classify(&vfs.open_read(&name)?.read_at(0, HEADER_LEN)?) {
            SegmentClass::Current(h) => return Ok(Some(h.salt)),
            SegmentClass::Other(_) => return Ok(None),
            SegmentClass::Invalid => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The valid frame at `pos`: CRC-valid, of payload format [`FORMAT_VERSION`] and decoded,
    /// with its total length and `synced_through`.
    fn frame_at(
        data: &[u8],
        pos: usize,
        header: &SegmentHeader,
    ) -> Option<(Record, usize, Timestamp)> {
        let (payload, len, synced) = checked_frame(data, pos, header)?;
        if payload_format_error("s", payload).is_some() {
            return None;
        }
        decode_record(payload).ok().map(|r| (r, len, synced))
    }

    /// `e` is `UnsupportedFormat` of `kind` naming `file`, with format byte `found`.
    fn unsupported(e: &Error, file: &str, kind: rizzdb_core::FormatKind, found: u8) -> bool {
        let exp = match kind {
            rizzdb_core::FormatKind::WalSegment => u32::from(SEGMENT_FORMAT),
            rizzdb_core::FormatKind::RecordPayload => u32::from(FORMAT_VERSION),
            rizzdb_core::FormatKind::Manifest => u32::from(crate::manifest::MANIFEST_V10_MAGIC[7]),
        };
        matches!(e, Error::UnsupportedFormat { file: f, kind: k, found: n, expected }
            if f == file && *k == kind && *n == u32::from(found) && *expected == exp)
    }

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
    use rizzdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

    /// `appended_bytes` counts every encoded frame (rollovers included), not segment headers.
    #[test]
    fn appended_bytes_count_encoded_frames() {
        let vfs = SimVfs::new(3);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut w = WalWriter::create(shared, Timestamp::new(1), 300).unwrap();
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
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), segment_size).unwrap();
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
        let mut pos = HEADER_LEN;
        let mut out = Vec::new();
        while let Some((_, len, _)) = frame_at(data, pos, &h) {
            out.push(pos);
            pos += len;
        }
        out
    }

    /// Unsynced appends carry the synced-through timestamp (ADR-0023 decision 2);
    /// a sync point syncs from another handle and raises it; `append` still syncs each frame.
    #[test]
    fn unsynced_appends_and_sync_points() {
        let vfs = SimVfs::new(2);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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
        #[allow(clippy::disallowed_methods)] // ADR-0011: a real thread syncs the shared handle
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400).unwrap();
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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

    /// ADR-0023 decision 5: frame N + 1 torn and N + 2 valid in the last segment is a torn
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

    /// The residual window (ADR-0023 amendment): the final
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the handle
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

    /// Syncs of one WAL never overlap (a concurrent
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
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the handle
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

    /// Preallocated segments are full-size zero-filled files from creation;
    /// frames overwrite the zeros; the zero tail reads as the end of the log in the last and in
    /// earlier segments; a torn group inside the zeros is still a torn group; unsynced frames
    /// may tear across a crash, synced ones survive.
    #[test]
    fn preallocated_segments_read_their_zero_tail_as_the_end() {
        let vfs = SimVfs::new(17);
        let size = 800;
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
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

    /// A spare preallocated segment made outside the writer becomes the next
    /// segment at rollover (renamed, header written); spares are never read as log data, and a
    /// new writer removes leftovers. A halt at any operation of a rollover from a spare,
    /// followed by a crash, leaves a WAL that reads as a dense prefix.
    #[test]
    fn spare_segments_become_the_next_segment() {
        let size = 800;
        let vfs = SimVfs::new(23);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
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
        let w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(ts), size, true).unwrap();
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
                WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true)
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

    /// Adaptive preallocation (`segment_size > 1 MiB`) starts at `1 MiB` active + `1 MiB` spare,
    /// ramps monotonically (`1 → 1 → 2 → 4 → 8 → 8 MiB`) across rollovers even if a stale spare
    /// arrives late, keeps every active segment's `current_segment_size` equal to its file size,
    /// and recovers every committed record cleanly across mixed-size segments and crash halts.
    #[test]
    fn adaptive_preallocation_ramps_up_and_recovers() {
        let mib = ADAPTIVE_MIN_SEGMENT_SIZE;
        let max_seg = 4 * mib;
        let vfs = SimVfs::new(41);
        let mut w = WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), max_seg, true)
            .unwrap();
        let maker = w.spare_maker().unwrap();

        // Fresh DB: 1 MiB active + 1 MiB spare = 2 MiB total (not 2 * max_seg).
        assert_eq!(w.current_segment_size, mib);
        assert_eq!(
            vfs.durable_content(&segment_name(Timestamp::new(1)))
                .unwrap()
                .len() as u64,
            mib
        );
        assert!(maker.make().unwrap());
        let spare_names: Vec<String> = vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| is_spare_name(n))
            .collect();
        assert_eq!(spare_names.len(), 1);
        assert_eq!(
            vfs.durable_content(&spare_names[0]).unwrap().len() as u64,
            mib
        );

        // Append large payloads (~600 KiB each) so every 2nd append triggers a rollover:
        //   seg 1: 1 MiB (initial)
        //   rollover 1 -> seg 2: 1 MiB (from initial spare), next_segment_size -> 2 MiB
        //   rollover 2 -> seg 3: 2 MiB (from spare), next_segment_size -> 4 MiB
        //   rollover 3 -> seg 4: 4 MiB (from spare), next_segment_size -> 4 MiB (capped)
        let payload_len = 600 * 1024;
        let mut ts = 1u64;
        let mut observed_sizes = vec![w.current_segment_size];
        while observed_sizes.len() < 4 {
            w.append(&rec(ts, payload_len)).unwrap();
            if w.last_write().rollover {
                observed_sizes.push(w.current_segment_size);
                // Verify file on disk matches `current_segment_size`.
                let seg_bytes = vfs
                    .durable_content(&segment_name(Timestamp::new(ts)))
                    .unwrap();
                assert_eq!(seg_bytes.len() as u64, w.current_segment_size);
                assert!(maker.make().unwrap());
            }
            ts += 1;
        }
        assert_eq!(observed_sizes, vec![mib, mib, 2 * mib, 4 * mib]);
        assert_eq!(w.spares_used(), 3);

        // Stale-spare monotonicity check: even if a late `1 MiB` spare lands in the slot after
        // `next_segment_size` already reached `4 MiB`, consuming it sets `current_segment_size`
        // to `1 MiB` (matching the file!) without regressing `next_segment_size` below `4 MiB`.
        {
            let mut slot = w.shared.spare.lock().unwrap();
            if let Some(old) = slot.take() {
                drop(old.file);
                let _ = vfs.remove(&old.name);
            }
            let stale_name = format!("{SPARE_PREFIX}99999999999999999999.spare");
            let mut f = vfs.create_preallocated(&stale_name, mib).unwrap();
            f.sync().unwrap();
            vfs.sync_dir().unwrap();
            *slot = Some(Spare {
                file: f,
                name: stale_name,
                size: mib,
            });
        }
        // Fill the 4 MiB segment until rollover consumes the stale 1 MiB spare.
        loop {
            w.append(&rec(ts, payload_len)).unwrap();
            ts += 1;
            if w.last_write().rollover {
                break;
            }
        }
        assert_eq!(w.current_segment_size, mib);
        assert_eq!(w.shared.next_segment_size.load(Ordering::Acquire), 4 * mib);

        // Recovery reads every single committed record across all heterogeneous segment sizes.
        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), (1..ts).collect::<Vec<_>>());
    }

    /// Code review of 8b33d43, findings 1 and 3: a failing spare creation leaves no file and
    /// backs off (a bounded number of attempts, then none); a spare whose rename fails is
    /// dropped and the rollover creates its segment inline without failing the WAL.
    #[test]
    fn failed_spares_leave_no_files_and_back_off() {
        let size = 800;
        let vfs = SimVfs::new(37);
        let mut w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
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
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20).unwrap();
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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

    /// A segment of another format (P0 1, older 2–6, newer 8 and 255, plus legacy `NXWAL` 1–6;
    /// the header CRC recomputed) that must be read is `UnsupportedFormat`, whatever follows its
    /// header, as the first segment or after a current one; covered by the replay start it is
    /// skipped unread.
    #[test]
    fn segments_of_another_format_are_refused() {
        let first = segment_name(Timestamp::new(1));
        for (legacy_nx, found) in [
            (false, 1u8),
            (false, 2),
            (false, 3),
            (false, 4),
            (false, 5),
            (false, 6),
            (false, 7),
            (false, 8),
            (false, 10),
            (false, 255),
            (true, 1),
            (true, 2),
            (true, 6),
        ] {
            let patch = |vfs: &SimVfs, name: &str, header_only: bool| {
                let mut data = vfs.durable_content(name).unwrap();
                if header_only {
                    data.truncate(HEADER_LEN);
                }
                if legacy_nx {
                    crate::testing::patch_segment_legacy_nx(&mut data, found);
                } else {
                    crate::testing::patch_segment_format(&mut data, found);
                }
                vfs.overwrite(name, data);
            };
            for header_only in [false, true] {
                let vfs = SimVfs::new(1);
                crate::testing::write_segment(&vfs, &[rec(1, 10), rec(2, 10)], 0, None).unwrap();
                patch(&vfs, &first, header_only);
                let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
                assert!(
                    unsupported(&e, &first, rizzdb_core::FormatKind::WalSegment, found),
                    "legacy={legacy_nx} {found} {header_only}: {e:?}"
                );
                // Covered by the replay start, it is skipped unread.
                let mut w =
                    WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(3), 1 << 20).unwrap();
                w.append(&rec(3, 10)).unwrap();
                assert_eq!(
                    timestamps(&read_wal(&vfs, Timestamp::new(2)).unwrap()),
                    vec![3]
                );
            }
            // After a current segment.
            let vfs = SimVfs::new(2);
            crate::testing::write_segment(&vfs, &[rec(1, 10)], 0, None).unwrap();
            let (second, _) = crate::testing::write_segment(&vfs, &[rec(2, 10)], 0, None).unwrap();
            patch(&vfs, &second, false);
            let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(&e, &second, rizzdb_core::FormatKind::WalSegment, found),
                "legacy={legacy_nx} {found}: {e:?}"
            );
        }
    }

    /// A segment of a newer
    /// binary (a valid header CRC, format byte 10) and a CRC-valid frame of payload format 9 are
    /// `UnsupportedFormat`; a newer segment holds data, whatever follows; a torn last segment
    /// whose format byte is high but whose header CRC is invalid keeps the torn-header handling.
    #[test]
    fn newer_formats_are_refused_and_torn_headers_stay_torn() {
        let first = segment_name(Timestamp::new(1));
        let mut newer = SegmentHeader::new(Timestamp::new(1), 9).encode();
        crate::testing::patch_segment_format(&mut newer, SEGMENT_FORMAT + 1);
        for tail in [vec![0u8; 40], vec![1u8; 40]] {
            let vfs = SimVfs::new(1);
            let mut bytes = newer.clone();
            bytes.extend_from_slice(&tail);
            let mut f = vfs.create(&first).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(
                    &e,
                    &first,
                    rizzdb_core::FormatKind::WalSegment,
                    SEGMENT_FORMAT + 1
                ),
                "{e:?}"
            );
            // Review of items 2–3: a directory holding it holds data (no create deletes it).
            assert!(crate::checkpoint::holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        }
        let mut zeros = newer.clone();
        zeros.extend_from_slice(&[0; 40]);
        assert!(segment_holds_data(&newer) && segment_holds_data(&zeros));
        // A high format byte under an invalid header CRC, then zeros: a torn last segment.
        let vfs = SimVfs::new(2);
        crate::testing::write_segment(&vfs, &[rec(1, 10)], 0, None).unwrap();
        let mut torn = SegmentHeader::new(Timestamp::new(2), 9).encode();
        crate::testing::patch_segment_format(&mut torn, SEGMENT_FORMAT + 1);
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
        // Payload format 9 in a valid current segment frame: refused.
        let vfs = SimVfs::new(3);
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let mut payload = encode_record(&rec(1, 10));
        payload[0] = FORMAT_VERSION + 1;
        let mut bytes = header.encode();
        bytes.extend_from_slice(&header.frame(&payload, Timestamp::ZERO));
        let mut f = vfs.create(&first).unwrap();
        f.append(&bytes).unwrap();
        f.sync().unwrap();
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(
                &e,
                &first,
                rizzdb_core::FormatKind::RecordPayload,
                FORMAT_VERSION + 1
            ),
            "{e:?}"
        );
    }

    /// A CRC-valid frame that does not decode is corruption, never a tear, even as the last
    /// frame: a catalog record with change tag 1 or 7 (a removed column projection's create or
    /// drop) in payload format 6; a CRC-valid frame of another payload format (0–5, 255) is
    /// `UnsupportedFormat`.
    #[test]
    fn crc_valid_frames_that_do_not_decode_are_corruption() {
        let header = SegmentHeader::new(Timestamp::new(1), 5);
        let first = segment_name(Timestamp::new(1));
        let catalog = |tag: u8| {
            let mut p = vec![FORMAT_VERSION, KIND_CATALOG, KIND_VERSION];
            p.extend_from_slice(&2u64.to_le_bytes());
            p.extend_from_slice(&1u64.to_le_bytes());
            p.push(tag);
            p.extend_from_slice(&0u32.to_le_bytes());
            p
        };
        let segment = |payload: &[u8]| {
            let vfs = SimVfs::new(4);
            let mut bytes = header.encode();
            bytes.extend_from_slice(&header.frame(&encode_record(&rec(1, 10)), Timestamp::ZERO));
            bytes.extend_from_slice(&header.frame(payload, Timestamp::ZERO));
            let mut f = vfs.create(&first).unwrap();
            f.append(&bytes).unwrap();
            f.sync().unwrap();
            vfs
        };
        for (payload, reason) in [
            (catalog(1), "invalid catalog change tag 1"),
            (catalog(7), "invalid catalog change tag 7"),
        ] {
            match read_wal(&segment(&payload), Timestamp::ZERO) {
                Err(Error::WalCorrupted { reason: r, .. }) => {
                    assert!(r.contains(reason), "{r}");
                }
                other => panic!("{reason}: expected WalCorrupted, got {other:?}"),
            }
        }
        for found in [0u8, 1, 2, 3, 4, 5, 255] {
            let mut payload = encode_record(&rec(2, 10));
            payload[0] = found;
            let e = read_wal(&segment(&payload), Timestamp::ZERO).unwrap_err();
            assert!(
                unsupported(&e, &first, rizzdb_core::FormatKind::RecordPayload, found),
                "{found}: {e:?}"
            );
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 256).unwrap();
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
        // The failure is permanent (ADR-0023 decision 2.3): appends (nothing written:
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
        // A zero tail is the end of the log (preallocated segments), not a tear.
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
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append(&rec(1, 10)).unwrap(); // duplicate timestamp
        assert!(
            matches!(read_wal(&vfs, Timestamp::ZERO), Err(Error::WalCorrupted { reason, .. }) if reason.contains("expected"))
        );
        let vfs = SimVfs::new(1);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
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

    /// A frame built with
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
    fn segment_header_layout() {
        let h = SegmentHeader::new(Timestamp::new(7), 0x0102_0304_0506_0708);
        let bytes = h.encode();
        let mut expected = b"RZWAL\0\0\x09".to_vec();
        expected.extend_from_slice(&7u64.to_le_bytes());
        expected.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let crc = crate::crc32c(&expected);
        expected.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(bytes, expected);
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(SegmentHeader::parse(&bytes), Some(h));
        for cut in 0..bytes.len() {
            assert_eq!(SegmentHeader::parse(&bytes[..cut]), None, "cut {cut}");
        }
        for i in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[i] ^= 0x10;
            assert_eq!(SegmentHeader::parse(&flipped), None, "byte {i}");
        }
        // A header of another format byte parses to nothing, its CRC valid or not
        // (the reader refuses it, `segments_of_another_format_are_refused`).
        for format in [0u8, 1, 2, 7, 8, 10, 255] {
            let mut other = bytes.clone();
            crate::testing::patch_segment_format(&mut other, format);
            assert_eq!(SegmentHeader::parse(&other), None, "format {format}");
        }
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
        assert_eq!(framed[4..8], crate::crc32c(&covered).to_le_bytes());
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
    fn torn_segment_headers() {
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

    /// A current header whose format byte is 1 (rotted, or a P0 segment) is
    /// `UnsupportedFormat { found: 1 }` (before, `WalCorrupted` at offset 7), with frames or
    /// header only (never a torn tail), and holds data.
    #[test]
    fn format_byte_corrupted_to_1_is_refused() {
        let (vfs, _) = setup(1 << 20, 3);
        let (name, mut data) = last_segment(&vfs);
        data[7] = 1;
        assert!(segment_holds_data(&data));
        assert!(segment_holds_data(&data[..HEADER_LEN]), "header only");
        vfs.overwrite(&name, data.clone());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        vfs.overwrite(&name, data[..HEADER_LEN].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        // Shorter than a P0 header: still refused, not torn.
        vfs.overwrite(&name, data[..10].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
    }

    /// The pre-filter's offsets: `commit_ts` at payload offset 3; every filtered byte (kind,
    /// `kind_version`) matters; the payload format byte is not filtered; a payload
    /// shorter than 11 bytes is filtered.
    #[test]
    fn pre_filter_offsets() {
        let h = SegmentHeader::new(Timestamp::new(1), 3);
        let framed = h.frame(&encode_record(&rec(5, 1)), Timestamp::ZERO);
        let ts_at = FRAME_HEADER + 3;
        assert_eq!(framed[ts_at..ts_at + 8], 5u64.to_le_bytes());
        assert!(plausible_frame(&framed, 0, Timestamp::new(4)));
        assert!(
            !plausible_frame(&framed, 0, Timestamp::new(5)),
            "not after 5"
        );
        assert!(frame_at(&framed, 0, &h).is_some());
        for (i, value) in [(FRAME_HEADER + 1, 9), (FRAME_HEADER + 2, 9)] {
            let mut bad = framed.clone();
            bad[i] = value;
            assert!(!plausible_frame(&bad, 0, Timestamp::new(4)), "byte {i}");
        }
        for value in [0u8, 1, 4, 5, FORMAT_VERSION + 1, 255] {
            let mut other = framed.clone();
            other[FRAME_HEADER] = value;
            assert!(
                plausible_frame(&other, 0, Timestamp::new(4)),
                "payload {value}"
            );
        }
        assert!(!plausible_frame(
            &framed[..FRAME_HEADER + 10],
            0,
            Timestamp::ZERO
        ));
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
        ) -> rizzdb_core::Result<u64> {
            self.vfs.export(name, len, dest, to)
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

    /// Segment salts are deterministic and never repeat the previous segment.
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
                    WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 400).unwrap();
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
        let mut w = WalWriter::create(vfs.clone(), Timestamp::new(1), 200).unwrap();
        w.append(&rec(1, 100)).unwrap();
        w.append(&rec(2, 100)).unwrap(); // rollover
        assert_eq!(salts(&sim), vec![5, 6]);
        drop(w);
        WalWriter::create(vfs.clone(), Timestamp::new(3), 200).unwrap();
        assert_eq!(salts(&sim), vec![5, 6, 7]);
        assert!(vfs.values.lock().unwrap().is_empty());
    }

    /// Segments whose format byte is 1 covered by
    /// the replay start are skipped unread; one that must be read is refused, also torn; it
    /// holds data if a byte after its 16-byte header is non-zero.
    #[test]
    fn p0_segments_covered_or_read() {
        let p0 = |vfs: &SimVfs, records: &[Record]| {
            let (name, _) = crate::testing::write_segment(vfs, records, 0, None).unwrap();
            let mut data = vfs.durable_content(&name).unwrap();
            data[7] = 1;
            vfs.overwrite(&name, data);
            name
        };
        let vfs = SimVfs::new(1);
        let first = p0(&vfs, &[rec(1, 10), rec(2, 10)]);
        p0(&vfs, &[rec(3, 10)]);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(4), 1 << 20).unwrap();
        w.append(&rec(4, 10)).unwrap();
        w.append(&rec(5, 10)).unwrap();
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &first, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        assert_eq!(
            timestamps(&read_wal(&vfs, Timestamp::new(3)).unwrap()),
            vec![4, 5]
        );
        // A torn one as the last segment is refused too, and holds data.
        let vfs = SimVfs::new(1);
        let name = p0(&vfs, &[rec(1, 10), rec(2, 10)]);
        let (_, data) = last_segment(&vfs);
        assert!(segment_holds_data(&data));
        vfs.overwrite(&name, data[..data.len() - 3].to_vec());
        let e = read_wal(&vfs, Timestamp::ZERO).unwrap_err();
        assert!(
            unsupported(&e, &name, rizzdb_core::FormatKind::WalSegment, 1),
            "{e:?}"
        );
        // Its first 16 bytes alone hold no data; one non-zero byte after them does.
        assert!(!segment_holds_data(&data[..16]));
        let mut zeros = data[..16].to_vec();
        zeros.resize(100, 0);
        assert!(!segment_holds_data(&zeros));
        zeros[50] = 1;
        assert!(segment_holds_data(&zeros));
    }

    /// `take_skip` takes a skip only while one is left.
    #[test]
    fn take_skip_takes_only_what_is_left() {
        let skip = AtomicU64::new(0);
        assert!(!take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
        skip.store(1, Ordering::Relaxed);
        assert!(take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
        assert!(!take_skip(&skip));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
    }

    /// After a failed creation `make` skips
    /// `2^k − 1` calls, each through `take_skip`'s one atomic update (not a separate load and
    /// decrement), and then makes the spare.
    #[test]
    fn make_skips_its_backoff_calls_through_take_skip() {
        let size = 800;
        let vfs = SimVfs::new(37);
        let w =
            WalWriter::create_with(Arc::new(vfs.clone()), Timestamp::new(1), size, true).unwrap();
        let maker = w.spare_maker().unwrap();
        let taken = || SKIPS_TAKEN.with(std::cell::Cell::get);
        let attempts = |vfs: &SimVfs| vfs.appended_bytes(SPARE_PREFIX) / size;
        let first = attempts(&vfs);
        vfs.fail_syncs(1.0);
        let before = taken();
        assert!(maker.make().is_err());
        assert!(
            !maker.make().unwrap(),
            "one call skipped after the first failure"
        );
        assert_eq!(taken() - before, 1, "the skip taken by take_skip");
        assert!(maker.make().is_err());
        assert_eq!(attempts(&vfs) - first, 2);
        assert_eq!(maker.failures(), 2);
        vfs.clear_faults();
        let before = taken();
        for call in 0..3 {
            assert!(
                !maker.make().unwrap(),
                "call {call} skipped after the second failure"
            );
        }
        assert_eq!(taken() - before, 3, "each skip taken by take_skip");
        assert_eq!(attempts(&vfs) - first, 2, "no creation while skipping");
        assert!(maker.make().unwrap(), "the spare after the skips");
        assert_eq!(taken() - before, 3);
    }

    /// Two callers that both see one skip left take it once; the counter
    /// never wraps (a wrap to `u64::MAX` stopped preallocation for good).
    #[test]
    fn take_skip_never_underflows_under_two_callers() {
        const START: u64 = 1;
        let skip = Arc::new(AtomicU64::new(START));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let other = {
            let (skip, barrier) = (Arc::clone(&skip), Arc::clone(&barrier));
            #[allow(clippy::disallowed_methods)] // ADR-0011: real threads race on the counter
            std::thread::spawn(move || {
                let mut taken = 0u64;
                for _ in 0..10_000 {
                    barrier.wait();
                    taken += u64::from(take_skip(&skip));
                    barrier.wait();
                    barrier.wait();
                }
                taken
            })
        };
        let mut taken = 0u64;
        for round in 0..10_000 {
            barrier.wait();
            taken += u64::from(take_skip(&skip));
            barrier.wait();
            let left = skip.load(Ordering::Relaxed);
            assert!(left <= START, "round {round}: {left} skips left");
            skip.store(START, Ordering::Relaxed);
            barrier.wait();
        }
        let taken = taken + other.join().expect("the other caller");
        assert_eq!(taken, 10_000 * START, "one skip taken per round");
    }

    #[test]
    fn segment_list_covered_pins_chunked_segments_until_commit_covered() {
        let segs = SegmentList::new(vec![
            (Timestamp::new(1), segment_name(Timestamp::new(1))),
            (Timestamp::new(7), segment_name(Timestamp::new(7))),
            (Timestamp::new(10), segment_name(Timestamp::new(10))),
        ]);
        // Before any chunked txn, replayed_after = 7 covers segment 1 (successor starts at 7).
        assert_eq!(
            segs.covered(Timestamp::new(7)),
            vec![segment_name(Timestamp::new(1))]
        );

        // An in-flight chunk written to segment 1 pins segment 1 and later segments.
        segs.note_chunk_appended(TxnId::new(42), Timestamp::new(1));
        assert!(segs.covered(Timestamp::new(7)).is_empty());
        assert!(segs.covered(Timestamp::new(10)).is_empty());

        // Committing the chunked txn at ts=7 (in segment 7) pins segment 1 until
        // `replayed_after > 7` (i.e. `replay_from >= 7` so `replayed_after >= 8`).
        segs.note_chunk_committed(TxnId::new(42), Timestamp::new(7));
        assert!(segs.covered(Timestamp::new(7)).is_empty());
        assert_eq!(
            segs.covered(Timestamp::new(8)),
            vec![segment_name(Timestamp::new(1))]
        );

        // Recovery re-seeds pins via `pin_chunk_span`, and aborting an in-flight chunk releases it.
        segs.pin_chunk_span(Timestamp::new(1), Timestamp::new(9));
        assert!(segs.covered(Timestamp::new(9)).is_empty());
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![
                segment_name(Timestamp::new(1)),
                segment_name(Timestamp::new(7)),
            ]
        );

        segs.note_chunk_appended(TxnId::new(99), Timestamp::new(7));
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![segment_name(Timestamp::new(1))]
        );
        segs.note_chunk_aborted(TxnId::new(99));
        assert_eq!(
            segs.covered(Timestamp::new(10)),
            vec![
                segment_name(Timestamp::new(1)),
                segment_name(Timestamp::new(7)),
            ]
        );
    }

    #[test]
    fn segment_list_earliest_required_segment_covers_active_in_flight_and_committed_spans() {
        let segs = SegmentList::new(vec![
            (Timestamp::new(1), segment_name(Timestamp::new(1))),
            (Timestamp::new(5), segment_name(Timestamp::new(5))),
            (Timestamp::new(10), segment_name(Timestamp::new(10))),
        ]);
        assert_eq!(segs.current_segment_first_ts(), Some(Timestamp::new(10)));
        // Active covering segment for replayed_after=13 is segment 10.
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );
        // Active covering segment for replayed_after=7 is segment 5.
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(7)),
            Some(Timestamp::new(5))
        );

        // Committed chunk span starting at segment 1 with commit_ts=12 pulls replayed_after=12
        // back to segment 1, while replayed_after=13 ignores it.
        segs.pin_chunk_span(Timestamp::new(1), Timestamp::new(12));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(12)),
            Some(Timestamp::new(1))
        );
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );

        // An in-flight chunk in segment 5 pulls any higher replayed_after back to segment 5.
        segs.note_chunk_appended(TxnId::new(77), Timestamp::new(5));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(5))
        );
        segs.note_chunk_aborted(TxnId::new(77));
        assert_eq!(
            segs.earliest_required_segment(Timestamp::new(13)),
            Some(Timestamp::new(10))
        );
    }

    #[test]
    fn verify_backup_wal_checks_chunk_completeness_and_bounds() {
        let vfs = SimVfs::new(8401);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 450).unwrap();
        let mut r = rec(1, 1);
        w.append(&r).unwrap();
        let (crc0, seg0_ts) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(50),
                chunk_no: 0,
                mutations: vec![crate::RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(1),
                    op: crate::MutationOp::Put(Row::new(vec![Value::text(&"a".repeat(250))])),
                }],
            })
            .unwrap();
        assert_eq!(seg0_ts, Timestamp::new(1));
        r = rec(2, 2);
        w.append(&r).unwrap();
        let (crc1, seg1_ts) = w
            .append_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(50),
                chunk_no: 1,
                mutations: vec![crate::RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(2),
                    op: crate::MutationOp::Put(Row::new(vec![Value::text(&"b".repeat(250))])),
                }],
            })
            .unwrap();
        assert!(seg1_ts > seg0_ts);
        let chunks_crc = accumulate_chunks_crc(accumulate_chunks_crc(0, crc0), crc1);
        w.append_txn_commit_unsynced(&crate::record::TxnCommitRecord {
            commit_ts: Timestamp::new(3),
            txn_id: TxnId::new(50),
            catalog_version: CatalogVersion::ZERO,
            chunk_count: 2,
            chunks_crc,
            mutations: Vec::new(),
        })
        .unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        // Complete WAL passes for min_replay_from=2, backup_ts=3 (chunk 0 is in covered seg 1).
        verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(3)).unwrap();
        // Mismatched backup_ts (too high or too low) fails with WalCorrupted.
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(4)),
            Err(Error::WalCorrupted { .. })
        ));
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(1), Timestamp::new(2)),
            Err(Error::WalCorrupted { .. })
        ));

        // Dropping segment 1 (holding chunk 0) fails pre-ack verification.
        let segs = list_segments(&vfs).unwrap();
        assert!(segs.len() >= 2, "chunked txn must span >= 2 WAL segments");
        assert_eq!(segs[0].0, Timestamp::new(1));
        vfs.remove(&segs[0].1).unwrap();
        assert!(matches!(
            verify_backup_wal(&vfs, Timestamp::new(2), Timestamp::new(3)),
            Err(Error::WalCorrupted { .. })
        ));
    }

    #[test]
    fn orphan_chunk_advances_max_seen_txn_id_and_frame_ts_skips_chunks() {
        let vfs = SimVfs::new(8111);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.append_chunk(&crate::record::TxnChunkRecord {
            txn_id: TxnId::new(42),
            chunk_no: 0,
            mutations: vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
            }],
        })
        .unwrap();
        w.append_abort(TxnId::new(55)).unwrap();
        w.append(&rec(2, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        let mut reader = WalReader::new(&vfs, Timestamp::ZERO).unwrap();
        let mut seen_ts = Vec::new();
        while let Some(entry) = reader.next_entry().unwrap() {
            seen_ts.push(entry.record.commit_ts().get());
        }
        assert_eq!(seen_ts, vec![1, 2]);
        assert_eq!(reader.max_seen_txn_id(), Some(TxnId::new(55)));

        // Even when `after >= 2` skips all commits, covered/active chunk/abort frames still
        // report `max_seen_txn_id` and `count_remaining_frames` does not misread `txn_id` as a ts.
        let mut reader2 = WalReader::new(&vfs, Timestamp::new(2)).unwrap();
        assert!(reader2.next_entry().unwrap().is_none());
        assert_eq!(reader2.max_seen_txn_id(), Some(TxnId::new(55)));
    }

    #[test]
    fn torn_chunk_preceding_unsynced_txn_commit_recovers_as_torn_tail() {
        let vfs = SimVfs::new(8112);
        let mut w = WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w.append(&rec(1, 10)).unwrap();
        w.sync_point().unwrap().sync().unwrap();
        drop(w);

        let (name, mut data) = last_segment(&vfs);
        let h = SegmentHeader::parse(&data).unwrap();
        // Append a torn (corrupted) TxnChunk followed by a valid unsynced TxnCommit at ts=2
        // (synced_through = 1 < 2) in the same unsynced group.
        let mut torn_chunk = h.frame(
            &encode_txn_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(7),
                chunk_no: 0,
                mutations: vec![],
            }),
            Timestamp::new(1),
        );
        let last = torn_chunk.len() - 1;
        torn_chunk[last] ^= 0xff;
        data.extend_from_slice(&torn_chunk);
        data.extend_from_slice(&h.frame(
            &encode_txn_commit(&crate::record::TxnCommitRecord {
                commit_ts: Timestamp::new(2),
                txn_id: TxnId::new(7),
                catalog_version: CatalogVersion::ZERO,
                chunk_count: 1,
                chunks_crc: 0,
                mutations: vec![],
            }),
            Timestamp::new(1),
        ));
        vfs.overwrite(&name, data);

        let scan = read_wal(&vfs, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan), vec![1]);
        assert!(scan.torn_tail);
        assert_eq!(scan.lost_after_tear, 1);

        // Also verify a torn KIND_TXN_CHUNK followed by an unsynced Single(Commit) at ts == torn
        // (concurrent normal commit interleaved with chunked commit before sync).
        let vfs2 = SimVfs::new(8113);
        let mut w2 = WalWriter::create(Arc::new(vfs2.clone()), Timestamp::new(1), 1 << 20).unwrap();
        w2.append(&rec(1, 10)).unwrap();
        w2.sync_point().unwrap().sync().unwrap();
        drop(w2);
        let (name2, mut data2) = last_segment(&vfs2);
        let h2 = SegmentHeader::parse(&data2).unwrap();
        let mut torn_chunk2 = h2.frame(
            &encode_txn_chunk(&crate::record::TxnChunkRecord {
                txn_id: TxnId::new(8),
                chunk_no: 0,
                mutations: vec![RowMutation {
                    table: TableId::new(0),
                    row_id: RowId::new(1),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(1)])),
                }],
            }),
            Timestamp::new(1),
        );
        let last2 = torn_chunk2.len() - 1;
        torn_chunk2[last2] ^= 0xff;
        data2.extend_from_slice(&torn_chunk2);
        data2.extend_from_slice(&h2.frame(&encode_record(&rec(2, 10)), Timestamp::new(1)));
        vfs2.overwrite(&name2, data2);
        let scan2 = read_wal(&vfs2, Timestamp::ZERO).unwrap();
        assert_eq!(timestamps(&scan2), vec![1]);
        assert!(scan2.torn_tail);
        assert_eq!(scan2.lost_after_tear, 1);
    }
}

/// Regression tests for the torn-tail rules, a CRC-valid frame after a tear that does not
/// decode, and an older (segment format 6, payload format 5) or newer WAL in a directory
/// without a valid manifest.
#[cfg(test)]
mod review_b4_tests {
    use super::*;
    use crate::record::{CommitRecord, MutationOp, RowMutation};
    use crate::sim::SimVfs;
    use rizzdb_core::{CatalogVersion, Row, RowId, TableId, TxnId, Value};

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

    /// The payload of `rec(ts)` with its format byte set to `format`.
    fn payload_as(ts: u64, format: u8) -> Vec<u8> {
        let mut p = encode_record(&rec(ts));
        p[0] = format;
        p
    }

    /// A format 6 segment with the records `from..=to` in payload format `payload`.
    fn seg_as(h: &SegmentHeader, from: u64, to: u64, payload: u8) -> Vec<u8> {
        let mut b = h.encode();
        for ts in from..=to {
            b.extend_from_slice(&h.frame(&payload_as(ts, payload), Timestamp::new(ts - 1)));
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
        payload_as(ts, FORMAT_VERSION + 1)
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
            (KIND_CATALOG, CATALOG_KIND_VERSION_11 + 1),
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
    /// not decode (a tag 1 or 7 catalog record), which was taken for a torn group losing
    /// nothing; one of another payload format (0–5, 7, 255) is `UnsupportedFormat` (the
    /// second decode site).
    #[test]
    fn crc_valid_frame_after_a_tear_that_does_not_decode() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut cases = vec![
            ("decodable".to_owned(), encode_record(&rec(4)), None),
            ("tag 1".to_owned(), catalog(4, 1), None),
            ("tag 7".to_owned(), catalog(4, 7), None),
        ];
        for found in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 255] {
            cases.push((
                format!("payload {found}"),
                payload_as(4, found),
                Some(found),
            ));
        }
        for (what, payload, unsupported) in cases {
            let mut b = seg(&h, 1, 3);
            let base = seg(&h, 1, 2).len();
            b[base + 30] ^= 0xff;
            b.extend_from_slice(&h.frame(&payload, Timestamp::new(3)));
            let vfs = SimVfs::new(1);
            let name = put_segment(&vfs, 1, &b);
            match (read_wal(&vfs, Timestamp::ZERO), unsupported) {
                (
                    Err(Error::UnsupportedFormat {
                        file,
                        kind: rizzdb_core::FormatKind::RecordPayload,
                        found,
                        expected: 8,
                    }),
                    Some(f),
                ) => assert_eq!((file, found), (name, u32::from(f)), "{what}"),
                (Err(Error::WalCorrupted { offset, .. }), None) => {
                    assert_eq!(offset, base as u64, "{what}: at the torn frame");
                }
                (other, _) => panic!("{what}: {other:?}"),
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

    /// Every CRC-valid frame of a format 6 segment holds data, whatever its payload byte
    /// (no payload filter, so payload 4 and below too); a frame of another salt does
    /// not.
    #[test]
    fn format_6_frames_hold_data_whatever_their_payload() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut undecodable = h.encode();
        undecodable.extend_from_slice(&h.frame(&catalog(1, 1), Timestamp::ZERO));
        assert!(segment_holds_data(&undecodable), "tag 1");
        for payload in [0u8, 1, 4, 5, 6, 7, 255] {
            assert!(
                segment_holds_data(&seg_as(&h, 1, 3, payload)),
                "payload {payload}"
            );
        }
        let older = seg_as(&h, 1, 3, 5);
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
        let mut manifest = crate::manifest::MANIFEST_V10_MAGIC.to_vec();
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
            crate::checkpoint::bootstrap(Arc::clone(&shared)).map(|_| ()),
            Err(Error::DatabaseExists)
        ));
        assert_eq!(snapshot(vfs), files, "create removed nothing");
        match crate::recovery::plan(&shared) {
            Err(e) => assert!(expected(&e), "{e:?}"),
            Ok(_) => panic!("a plan"),
        }
        assert_eq!(snapshot(vfs), files, "open changed nothing");
    }

    /// A WAL with older payload format 5 frames in a format 6 segment without a valid
    /// manifest holds data: `create` refuses it, and `open` returns `ManifestMissing`.
    #[test]
    fn a_manifestless_wal_of_an_older_payload_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let vfs = manifestless(Some(&seg_as(&h, 1, 3, 5)));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
    }

    /// A newer binary's payload in a format 6 segment without a valid manifest holds data
    /// (`ManifestMissing`), and is kept.
    #[test]
    fn a_manifestless_newer_payload_wal_is_refused_and_kept() {
        let h = SegmentHeader::new(Timestamp::new(1), 77);
        let mut b = h.encode();
        for ts in 1..=2 {
            b.extend_from_slice(&h.frame(&payload_7(ts), Timestamp::new(ts - 1)));
        }
        let vfs = manifestless(Some(&b));
        assert_refused(&vfs, |e| matches!(e, Error::ManifestMissing));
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

    /// A `Vfs` wrapper that rejects read-write `open()` calls so read-only WAL inspection
    /// paths are proven to open segments via `open_read()` (`O_RDONLY`).
    struct ReadOnlyOpenVfs(SimVfs);

    impl Vfs for ReadOnlyOpenVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.0.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            Err(Error::Io {
                op: "open",
                file: name.to_owned(),
                message: "read-write open forbidden during read-only WAL inspection".to_owned(),
            })
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn crate::vfs::VfsReadFile>> {
            self.0.open_read(name)
        }
        fn list(&self) -> Result<Vec<String>> {
            self.0.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.0.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.0.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.0.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.0.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.0.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.0.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.0.export(name, len, dest, to)
        }
    }

    #[test]
    fn read_only_wal_inspection_uses_open_read_only() {
        let sim = SimVfs::new(42);
        let shared: Arc<dyn Vfs> = Arc::new(sim.clone());
        let mut wal = WalWriter::create(shared, Timestamp::new(1), 256).unwrap();
        for ts in 1..=4 {
            wal.append(&rec(ts)).unwrap();
        }
        drop(wal);

        let ro_vfs = ReadOnlyOpenVfs(sim);
        assert!(crate::checkpoint::holds_data(&ro_vfs, &ro_vfs.list().unwrap()).unwrap());
        assert!(
            previous_salt(&ro_vfs, Timestamp::new(100))
                .unwrap()
                .is_some()
        );

        let mut reader = WalReader::new(&ro_vfs, Timestamp::ZERO).unwrap();
        let mut count = 0usize;
        while let Some(seg) = reader.next_segment().unwrap() {
            count += seg.entries.len();
        }
        assert_eq!(count, 4);

        let mut reader2 = WalReader::new(&ro_vfs, Timestamp::ZERO).unwrap();
        let (frames, last) = reader2.count_remaining_frames().unwrap();
        assert_eq!(frames, 4);
        assert_eq!(last, Some(Timestamp::new(4)));
    }

    struct BoundedReadFile {
        inner: Box<dyn VfsReadFile>,
        max_read: usize,
    }

    impl VfsReadFile for BoundedReadFile {
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            assert!(
                len <= self.max_read,
                "single WAL read_at({offset}, {len}) exceeded bound {}",
                self.max_read
            );
            self.inner.read_at(offset, len)
        }
        fn read_all(&self) -> Result<Vec<u8>> {
            panic!("whole-segment read_all() is forbidden in streaming WAL replay and probes");
        }
    }

    struct BoundedReadVfs {
        inner: SimVfs,
        max_read: usize,
    }

    impl Vfs for BoundedReadVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
            Ok(Box::new(BoundedReadFile {
                inner: self.inner.open_read(name)?,
                max_read: self.max_read,
            }))
        }
        fn list(&self) -> Result<Vec<String>> {
            self.inner.list()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.inner.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn crate::vfs::VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.inner.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    #[test]
    fn streaming_wal_reader_and_holds_data_bound_single_read_size() {
        // Preallocated empty 2 MiB segment: holds_data must return false without reading > 1 MiB.
        let empty_sim = SimVfs::new(101);
        let empty_shared: Arc<dyn Vfs> = Arc::new(empty_sim.clone());
        let wal_empty =
            WalWriter::create_with(empty_shared, Timestamp::new(1), 2 << 20, true).unwrap();
        drop(wal_empty);
        let bounded_empty = BoundedReadVfs {
            inner: empty_sim,
            max_read: WAL_READ_WINDOW,
        };
        assert!(
            !crate::checkpoint::holds_data(&bounded_empty, &bounded_empty.list().unwrap()).unwrap()
        );

        // Multi-segment WAL with preallocated zero tail + torn-group suffix: stream with a tiny
        // 64-byte window (max single read 256 bytes << 2 MiB file length) and verify exact match.
        let sim = SimVfs::new(102);
        let shared: Arc<dyn Vfs> = Arc::new(sim.clone());
        let mut wal = WalWriter::create_with(shared, Timestamp::new(1), 2 << 20, true).unwrap();
        for ts in 1..=6 {
            wal.append(&rec(ts)).unwrap();
        }
        // Append two unsynced group-commit frames (7 and 8), then corrupt frame 7's CRC so frame 8
        // becomes a valid lost_after_tear frame in the last segment.
        let (_, seg_name) = list_segments(&sim).unwrap().pop().unwrap();
        let end_of_6 = frames_end(&sim, &seg_name).unwrap() as usize;
        wal.append_unsynced(&rec(7)).unwrap();
        wal.append_unsynced(&rec(8)).unwrap();
        wal.sync_point().unwrap().sync().unwrap();
        drop(wal);

        let mut raw = sim.open_read(&seg_name).unwrap().read_all().unwrap();
        raw[end_of_6 + 4] ^= 0x55; // break frame 7's CRC
        sim.remove(&seg_name).unwrap();
        let mut f = sim.create(&seg_name).unwrap();
        f.append(&raw).unwrap();
        f.sync().unwrap();
        sim.sync_dir().unwrap();

        let expected = read_wal(&sim, Timestamp::new(2)).unwrap();
        assert_eq!(expected.entries.len(), 4);
        assert!(expected.torn_tail);
        assert_eq!(expected.lost_after_tear, 1);

        let tiny_bounded = BoundedReadVfs {
            inner: sim,
            max_read: 512,
        };
        assert!(
            file_holds_data_windowed(&*tiny_bounded.open_read(&seg_name).unwrap(), 64).unwrap()
        );
        let mut reader = WalReader::with_window_size(&tiny_bounded, Timestamp::new(2), 64).unwrap();
        let mut streamed = Vec::new();
        while let Some(entry) = reader.next_entry().unwrap() {
            streamed.push(entry);
        }
        assert_eq!(streamed, expected.entries);
        assert!(reader.torn_tail());
        assert_eq!(reader.lost_after_tear(), 1);

        // Mid-segment count_remaining_frames also streams within the 256-byte read bound.
        let mut reader2 = WalReader::with_window_size(&tiny_bounded, Timestamp::ZERO, 64).unwrap();
        let first = reader2.next_entry().unwrap().unwrap();
        assert_eq!(first.record.commit_ts(), Timestamp::new(1));
        let (remaining, last_ts) = reader2.count_remaining_frames().unwrap();
        assert_eq!(remaining, 5); // frames 2..=6 before torn frame 7
        assert_eq!(last_ts, Some(Timestamp::new(6)));
    }

    #[test]
    fn paired_catalog_and_commit_frame_atomic_tear_rollover_and_count_remaining() {
        use crate::record::{CatalogChange, MutationOp, RowMutation};
        use rizzdb_core::{
            CatalogVersion, ColumnDef, DataType, Row, RowId, TableConstraints, TableDef, TableId,
            TableStorage, TxnId, Value,
        };

        let sim: Arc<dyn Vfs> = Arc::new(SimVfs::new(1));
        let def = TableDef {
            id: TableId::new(0),
            name: "paired".to_owned(),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![rizzdb_core::ColumnId::ZERO],
            primary_key_index: Some(rizzdb_core::IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: TableConstraints::default(),
        };
        let cat = CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(def.clone()),
        };
        let commit = CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(1),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(0),
                op: MutationOp::Put(Row::new(vec![Value::Int64(42)])),
            }],
        };

        let mut writer = WalWriter::create(Arc::clone(&sim), Timestamp::new(1), 1).unwrap();
        writer.append_pair(&cat, &commit).unwrap();
        writer.sync_point().unwrap().sync().unwrap();

        // Reading back yields Catalog(1) followed by Commit(2) in order.
        let mut reader = WalReader::new(&*sim, Timestamp::ZERO).unwrap();
        let e1 = reader.next_entry().unwrap().unwrap();
        let e2 = reader.next_entry().unwrap().unwrap();
        assert_eq!(e1.record, Record::Catalog(cat.clone()));
        assert_eq!(e2.record, Record::Commit(commit.clone()));
        assert!(reader.next_entry().unwrap().is_none());

        // `count_remaining_frames` accounts for BOTH records and `last_lost == Timestamp(2)`.
        let mut reader_cnt = WalReader::new(&*sim, Timestamp::ZERO).unwrap();
        let (cnt, last) = reader_cnt.count_remaining_frames().unwrap();
        assert_eq!(cnt, 2);
        assert_eq!(last, Some(Timestamp::new(2)));

        // Truncating ANY byte inside the single paired frame recovers ZERO records (never partial).
        let segs = list_segments(&*sim).unwrap();
        assert_eq!(segs.len(), 1);
        let seg_name = &segs[0].1;
        let full_bytes = {
            let f = sim.open_read(seg_name).unwrap();
            let len = f.len().unwrap() as usize;
            f.read_at(0, len).unwrap()
        };
        assert!(full_bytes.len() > HEADER_LEN + FRAME_HEADER);
        for cut in (HEADER_LEN + 1)..full_bytes.len() {
            let torn = SimVfs::new(cut as u64);
            let mut f = torn.create(seg_name).unwrap();
            f.append(&full_bytes[..cut]).unwrap();
            f.sync_data().unwrap();
            let mut r = WalReader::new(&torn, Timestamp::ZERO).unwrap();
            assert!(
                r.next_entry().unwrap().is_none(),
                "torn paired frame at byte {cut}/{} must yield 0 records",
                full_bytes.len()
            );
            assert!(r.torn_tail());
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::sync::check_model;

    struct ErrseqHandle {
        calls: AtomicU64,
        fail_on_call: Option<u64>,
    }

    impl SyncHandle for ErrseqHandle {
        fn sync_data(&self) -> Result<()> {
            let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            if self.fail_on_call == Some(n) {
                return Err(Error::Io {
                    op: "sync_data",
                    file: "wal-loom.log".to_owned(),
                    message: "injected errseq sync error".to_owned(),
                });
            }
            Ok(())
        }
    }

    /// ADR-0023 decision 2.3: two concurrent `SyncPoint::sync` calls on the same open file
    /// description never allow a post-error `Ok` (`errseq` consumed by the first `fdatasync`) to
    /// raise `durable` past a failed sync, and when all syncs succeed a higher point's completion
    /// lets a concurrent lower point skip redundant I/O while raising `durable` monotonically.
    #[test]
    fn loom_sync_point_errseq_failure_freezes_durable_and_skips_covered() {
        check_model(
            "wal_sync_point_errseq_failure_freezes_durable",
            3,
            4,
            || {
                let shared = Arc::new(WalShared::default());
                let handle: Arc<dyn SyncHandle> = Arc::new(ErrseqHandle {
                    calls: AtomicU64::new(0),
                    fail_on_call: Some(1),
                });
                let p1 = SyncPoint {
                    through: Timestamp::new(5),
                    file: Arc::clone(&handle),
                    shared: Arc::clone(&shared),
                };
                let p2 = SyncPoint {
                    through: Timestamp::new(8),
                    file: Arc::clone(&handle),
                    shared: Arc::clone(&shared),
                };
                let t1 = loom::thread::spawn(move || p1.sync());
                let t2 = loom::thread::spawn(move || p2.sync());
                let r1 = t1.join().unwrap();
                let r2 = t2.join().unwrap();
                assert!(matches!(r1, Err(Error::CommitOutcomeUnknown)));
                assert!(matches!(r2, Err(Error::CommitOutcomeUnknown)));
                assert!(shared.failed());
                assert_eq!(shared.durable.load(Ordering::Acquire), 0);
            },
        );

        check_model("wal_sync_point_higher_covers_lower", 3, 4, || {
            let shared = Arc::new(WalShared::default());
            let raw = Arc::new(ErrseqHandle {
                calls: AtomicU64::new(0),
                fail_on_call: None,
            });
            let handle: Arc<dyn SyncHandle> = raw.clone();
            let p_lo = SyncPoint {
                through: Timestamp::new(3),
                file: Arc::clone(&handle),
                shared: Arc::clone(&shared),
            };
            let p_hi = SyncPoint {
                through: Timestamp::new(7),
                file: handle,
                shared: Arc::clone(&shared),
            };
            let t_lo = loom::thread::spawn(move || p_lo.sync());
            let t_hi = loom::thread::spawn(move || p_hi.sync());
            assert_eq!(t_lo.join().unwrap().unwrap(), Timestamp::new(3));
            assert_eq!(t_hi.join().unwrap().unwrap(), Timestamp::new(7));
            assert_eq!(shared.durable.load(Ordering::Acquire), 7);
            let calls = raw.calls.load(Ordering::Acquire);
            assert!((1..=2).contains(&calls), "calls={calls}");
        });
    }

    /// Concurrent `SpareMaker` backoff callers racing on `take_skip` with `skip = 1` consume the
    /// single skip token at most once and never underflow to `u64::MAX`.
    #[test]
    fn loom_spare_take_skip_never_underflows_or_double_takes() {
        check_model("wal_spare_take_skip_never_underflows", 3, 4, || {
            let skip = Arc::new(AtomicU64::new(1));
            let s1 = Arc::clone(&skip);
            let s2 = Arc::clone(&skip);
            let a = loom::thread::spawn(move || take_skip(&s1));
            let b = loom::thread::spawn(move || take_skip(&s2));
            let taken = u64::from(a.join().unwrap()) + u64::from(b.join().unwrap());
            assert_eq!(taken, 1, "exactly one caller consumes the single skip");
            assert_eq!(skip.load(Ordering::Relaxed), 0);
            assert!(!take_skip(&skip));
        });
    }
}
