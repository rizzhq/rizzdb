//! WAL segment header classification, windowed framing scan, torn-tail detection, and segment listing.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use rizzdb_core::{Error, Result, Timestamp, TxnId};

use crate::codec::{
    FORMAT_VERSION, KIND_CATALOG, KIND_CATALOG_AND_COMMIT, KIND_COMMIT, KIND_TXN_ABORT,
    KIND_TXN_CHUNK, KIND_TXN_COMMIT, WalFrame, decode_wal_frame, is_known_kind_version,
};
use crate::sync::{Mutex, MutexGuard};
use crate::vfs::{Vfs, VfsReadFile};

use super::reader::WalReader;
use super::writer::new_segment;
use super::{
    FRAME_HEADER, HEADER_LEN, LEGACY_NX_SEGMENT_MAGIC, MAX_RECORD, SEGMENT_FORMAT, SEGMENT_MAGIC,
    SegmentHeader,
};

/// The class of a segment's first bytes: one classifier, which
/// every reader runs before the name and contiguity checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SegmentClass {
    /// The magic, format byte [`SEGMENT_FORMAT`] and a valid 28-byte header CRC.
    Current(SegmentHeader),
    /// A segment of another format, by its format byte: older (2 to 6, under `RZWAL\0\0` or
    /// legacy `NXWAL\0\0`) or newer (above 7, under `RZWAL\0\0`) with a valid 28-byte header
    /// CRC, or P0 (byte 7 = 1, whose 16-byte header had no CRC).
    Other(u8),
    /// Anything else: no magic, a bad header CRC, format byte 0, too short.
    Invalid,
}

/// Zero-copy, panic-free WAL segment and frame header decoders (`ADR-0018`, `ADR-0053`).
#[deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]
pub mod wire {
    use std::mem::size_of;

    use rizzdb_core::Timestamp;
    use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    use super::{
        FRAME_HEADER, HEADER_LEN, LEGACY_NX_SEGMENT_MAGIC, MAX_RECORD, SEGMENT_FORMAT,
        SEGMENT_MAGIC, SegmentClass, SegmentHeader,
    };

    /// Exact 28-byte WAL segment header (`magic[7] | format | first_commit_ts | salt | header_crc`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct WalSegmentHeaderWire {
        /// 7-byte segment magic (`RZWAL\0\0` or legacy `NXWAL\0\0`).
        pub magic: [u8; 7],
        /// Format version byte (`SEGMENT_FORMAT` for current segments).
        pub format: u8,
        /// Commit timestamp of the segment's first record.
        pub first_commit_ts: LeU64,
        /// Per-segment salt mixed into every frame CRC.
        pub salt: LeU64,
        /// CRC-32C over bytes `0..24`.
        pub header_crc: LeU32,
    }
    const _: () = assert!(size_of::<WalSegmentHeaderWire>() == HEADER_LEN);

    /// Exact 16-byte WAL frame header (`len | crc | synced_through`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct WalFrameHeaderWire {
        /// Payload byte length (`1..=MAX_RECORD`).
        pub len: LeU32,
        /// Frame CRC-32C (`salt || len || synced_through || payload`).
        pub crc: LeU32,
        /// Durable WAL timestamp when the frame was appended.
        pub synced_through: LeU64,
    }
    const _: () = assert!(size_of::<WalFrameHeaderWire>() == FRAME_HEADER);

    /// Zero-copy, panic-free WAL segment header classifier.
    #[inline]
    pub(in crate::wal) fn classify_header(data: &[u8]) -> SegmentClass {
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
        let Ok((hdr, _)) = WalSegmentHeaderWire::ref_from_prefix(data) else {
            return SegmentClass::Invalid;
        };
        let Some(crc_body) = data.get(..24) else {
            return SegmentClass::Invalid;
        };
        if hdr.format == 0 || crate::crc32c(crc_body) != hdr.header_crc.get() {
            return SegmentClass::Invalid;
        }
        if is_legacy_nx {
            return if hdr.format < SEGMENT_FORMAT {
                SegmentClass::Other(hdr.format)
            } else {
                SegmentClass::Invalid
            };
        }
        if hdr.format != SEGMENT_FORMAT {
            return SegmentClass::Other(hdr.format);
        }
        SegmentClass::Current(SegmentHeader {
            format: hdr.format,
            first_commit_ts: Timestamp::new(hdr.first_commit_ts.get()),
            salt: hdr.salt.get(),
        })
    }

    /// Parses a 4-byte LE frame length prefix without panicking.
    #[inline]
    pub fn decode_frame_len(data: &[u8]) -> Option<u32> {
        let (len, _) = LeU32::ref_from_prefix(data).ok()?;
        Some(len.get())
    }

    /// Parses and bounds-checks a 16-byte WAL frame header without panicking.
    #[inline]
    pub fn decode_frame_header(data: &[u8]) -> Option<(&WalFrameHeaderWire, &[u8])> {
        let (hdr, rest) = WalFrameHeaderWire::ref_from_prefix(data).ok()?;
        let len = hdr.len.get() as usize;
        if len == 0 || len > MAX_RECORD {
            return None;
        }
        Some((hdr, rest))
    }

    /// Validates a complete WAL frame (`WalFrameHeaderWire || payload`) against `header`.
    #[inline]
    pub fn validate_frame<'d>(
        frame: &'d [u8],
        header: &SegmentHeader,
    ) -> Option<(&'d [u8], Timestamp)> {
        let (hdr, rest) = decode_frame_header(frame)?;
        let len = hdr.len.get() as usize;
        let payload = rest.get(..len)?;
        let len_le = hdr.len.get().to_le_bytes();
        let synced_raw = hdr.synced_through.get();
        let synced_le = synced_raw.to_le_bytes();
        if header.frame_crc(&len_le, &synced_le, payload) != hdr.crc.get() {
            return None;
        }
        Some((payload, Timestamp::new(synced_raw)))
    }
}

/// Classifies a segment by its first bytes ([`SegmentClass`]).
pub(super) fn classify(data: &[u8]) -> SegmentClass {
    wire::classify_header(data)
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
pub(super) fn payload_format_error(name: &str, payload: &[u8]) -> Option<Error> {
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

    pub(super) fn push(&self, first_commit_ts: Timestamp) {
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
pub(super) fn checked_frame<'d>(
    data: &'d [u8],
    pos: usize,
    header: &SegmentHeader,
) -> Option<(&'d [u8], usize, Timestamp)> {
    let slice = data.get(pos..)?;
    let (payload, synced) = wire::validate_frame(slice, header)?;
    Some((payload, FRAME_HEADER + payload.len(), synced))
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
        let Some(frame) = window.get(at..).and_then(wire::decode_frame_len) else {
            break;
        };
        let frame = frame as usize;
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
        let Some(frame_len_u32) = wire::decode_frame_len(len_bytes) else {
            if win.all_zero_from(pos)? {
                return Ok(pos);
            }
            return Err(corrupted_at(name, pos, "truncated frame header"));
        };
        let frame_len = frame_len_u32 as usize;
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
pub(super) struct SegmentWindow<'f> {
    file: &'f dyn VfsReadFile,
    pub(super) file_len: u64,
    window_size: usize,
    buf_offset: u64,
    buf: Vec<u8>,
}

impl<'f> SegmentWindow<'f> {
    pub(super) fn open(file: &'f dyn VfsReadFile, window_size: usize) -> Result<Self> {
        Ok(Self {
            file,
            file_len: file.len()?,
            window_size: window_size.max(HEADER_LEN),
            buf_offset: 0,
            buf: Vec::new(),
        })
    }

    pub(super) fn slice_at(&mut self, pos: u64, need: usize) -> Result<&[u8]> {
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

    pub(super) fn all_zero_from(&mut self, pos: u64) -> Result<bool> {
        self.all_zero_from_cancellable(pos, &|| Ok(()))
    }

    pub(super) fn all_zero_from_cancellable(
        &mut self,
        mut pos: u64,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<bool> {
        while pos < self.file_len {
            check_cancel()?;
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
    pub(super) fn checked_frame_at(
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
        let Some((hdr, _)) = wire::decode_frame_header(fh) else {
            return Ok(None);
        };
        let len = hdr.len.get() as usize;
        let total = FRAME_HEADER + len;
        if pos
            .checked_add(total as u64)
            .is_none_or(|end| end > self.file_len)
        {
            return Ok(None);
        }
        let frame = self.slice_at(pos, total)?;
        let Some((payload, synced)) = wire::validate_frame(frame, header) else {
            return Ok(None);
        };
        Ok(Some((payload.len(), synced)))
    }

    pub(super) fn frame_payload(&self, pos: u64, payload_len: usize) -> Option<&[u8]> {
        let rel = usize::try_from(pos.checked_sub(self.buf_offset)?).ok()?;
        let start = rel.checked_add(FRAME_HEADER)?;
        let end = start.checked_add(payload_len)?;
        self.buf.get(start..end)
    }
}

/// Owned counterpart of [`SegmentWindow`] so [`WalReader`] can keep one open segment across
/// [`WalReader::next_entry`] calls without self-referential borrows.
pub(super) struct OwnedSegmentWindow {
    file: Box<dyn VfsReadFile>,
    pub(super) file_len: u64,
    window_size: usize,
    buf_offset: u64,
    buf: Vec<u8>,
}

impl OwnedSegmentWindow {
    pub(super) fn open(file: Box<dyn VfsReadFile>, window_size: usize) -> Result<Self> {
        let file_len = file.len()?;
        Ok(Self {
            file,
            file_len,
            window_size: window_size.max(HEADER_LEN),
            buf_offset: 0,
            buf: Vec::new(),
        })
    }

    pub(super) fn with<R>(
        &mut self,
        f: impl FnOnce(&mut SegmentWindow<'_>) -> Result<R>,
    ) -> Result<R> {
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

pub(super) fn file_holds_data_windowed(file: &dyn VfsReadFile, window_size: usize) -> Result<bool> {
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
pub(super) fn plausible_frame(data: &[u8], pos: usize, last_ts: Timestamp) -> bool {
    let Some(h) = data.get(pos..pos + MIN_PLAUSIBLE_FRAME) else {
        return false;
    };
    plausible_frame_head(h, (data.len() - pos) as u64, last_ts)
}

#[cfg(test)]
pub(super) fn valid_frame_after(
    data: &[u8],
    from: usize,
    last_ts: Timestamp,
    header: &SegmentHeader,
) -> bool {
    (from..data.len()).any(|pos| {
        plausible_frame(data, pos, last_ts) && checked_frame(data, pos, header).is_some()
    })
}

/// Streaming torn-group rule (ADR-0023 decision 5) for an invalid frame at `pos` of the last
/// segment, after the valid frames up to `last_ts` (N): returns `(lost_frames, discarded_bytes)`
/// (where `discarded_bytes` excludes any trailing preallocated zeros) if every valid frame after
/// `pos` holds a record above `N + 1` with `synced_through < N + 1`, or `None` on corruption.
pub(super) fn torn_group_window(
    name: &str,
    win: &mut SegmentWindow<'_>,
    pos: u64,
    last_ts: Timestamp,
    header: &SegmentHeader,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<Option<(u64, u64)>> {
    check_cancel()?;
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
    let mut steps = 0u32;
    while at + (MIN_PLAUSIBLE_FRAME as u64) <= file_len {
        steps = steps.wrapping_add(1);
        if steps.is_multiple_of(4096) {
            check_cancel()?;
        }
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
            check_cancel()?;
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
        check_cancel()?;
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
pub(super) fn torn_header(data: &[u8]) -> bool {
    let area = if data.get(7) == Some(&1) {
        16
    } else {
        HEADER_LEN
    };
    data.get(area..)
        .is_none_or(|rest| rest.iter().all(|b| *b == 0))
}

pub(super) fn torn_header_window(
    head: &[u8],
    win: &mut SegmentWindow<'_>,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    let area = if head.get(7) == Some(&1) {
        16
    } else {
        HEADER_LEN as u64
    };
    win.all_zero_from_cancellable(area, check_cancel)
}

pub(super) fn corrupted_at(file: &str, offset: u64, reason: impl Into<String>) -> Error {
    Error::WalCorrupted {
        file: file.to_owned(),
        offset,
        reason: reason.into(),
    }
}

#[cfg(all(test, not(loom)))]
mod wire_tests {
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rizzdb_core::Timestamp;

    use super::wire::{classify_header, decode_frame_header, decode_frame_len, validate_frame};
    use super::{HEADER_LEN, SEGMENT_MAGIC, SegmentHeader};

    #[test]
    fn zerocopy_wal_decoders_survive_100k_random_buffers() {
        let mut rng = ChaCha8Rng::seed_from_u64(0x8282_0003);
        let seg_hdr = SegmentHeader::new(Timestamp::new(1), 0x1234_5678_9ABC_DEF0);
        let mut buf = [0u8; 128];
        for iter in 0..100_000u32 {
            let len = match iter % 5 {
                0 => HEADER_LEN,
                1 => 16,
                2 => (rng.random::<u8>() as usize) % 20,
                3 => 28 + ((rng.random::<u8>() as usize) % 32),
                _ => (rng.random::<u8>() as usize) % buf.len(),
            };
            let slice = &mut buf[..len];
            for b in slice.iter_mut() {
                *b = rng.random();
            }
            if iter % 7 == 0 && slice.len() >= SEGMENT_MAGIC.len() {
                slice[..SEGMENT_MAGIC.len()].copy_from_slice(&SEGMENT_MAGIC);
            }
            let _ = classify_header(slice);
            let _ = decode_frame_len(slice);
            let _ = decode_frame_header(slice);
            let _ = validate_frame(slice, &seg_hdr);
        }
    }
}
