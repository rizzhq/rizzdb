//! Streaming WAL segment reader, verification, and chunked-transaction frame reader.

use rizzdb_core::FxMap;
use std::collections::BTreeMap;

use rizzdb_core::{Error, Result, Timestamp, TxnId};

use crate::codec::{
    FORMAT_VERSION, KIND_TXN_ABORT, KIND_TXN_CHUNK, KIND_TXN_COMMIT, WalFrame,
    accumulate_chunks_crc, decode_txn_chunk, decode_wal_frame,
};
use crate::record::{CommitRecord, Record, TxnChunkRecord};
use crate::vfs::Vfs;

use super::segment::{
    OwnedSegmentWindow, SegmentClass, SegmentWindow, classify, corrupted_at, list_segments,
    parse_segment_name, payload_format_error, segment_format_error, torn_group_window,
    torn_header_window,
};
use super::{FRAME_HEADER, HEADER_LEN, SEGMENT_FORMAT, SegmentHeader, WAL_READ_WINDOW};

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
    verify_wal_segments_cancellable(vfs, after, require_clean_tail, &|| Ok(()))
}

/// Like [`verify_wal_segments`], polling `check_cancel` before each WAL segment and frame so
/// engine close or caller cancellation aborts promptly (`docs/internals/storage-and-wal.md`).
///
/// # Errors
///
/// As [`verify_wal_segments`], plus any error returned by `check_cancel`.
pub fn verify_wal_segments_cancellable(
    vfs: &dyn Vfs,
    after: Timestamp,
    require_clean_tail: bool,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<(u64, u64)> {
    check_cancel()?;
    let all = list_segments(vfs)?;
    let mut reader = WalReader::new(vfs, after)?.with_cancel(check_cancel);
    let mut seen_segments: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    while reader.next_entry()?.is_some() {
        check_cancel()?;
        if let Some(name) = reader.last_segment_name() {
            seen_segments.insert(name.to_owned());
        }
    }
    if let Some(name) = reader.last_segment_name() {
        seen_segments.insert(name.to_owned());
    }
    if require_clean_tail && reader.torn_tail() {
        let file = reader.last_segment_name().unwrap_or("wal").to_owned();
        return Err(Error::wal_corrupted(
            file,
            0,
            "WAL segment ended with a torn tail".to_owned(),
        ));
    }
    // Also verify header & length of any segment after `after` that contained zero post-`after`
    // records (e.g. a freshly sealed empty tail segment).
    let mut bytes_checked = 0u64;
    let mut segments_checked = 0u64;
    for (_, name) in all {
        check_cancel()?;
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
    verify_wal_segment_file_cancellable(vfs, name, allow_torn_tail, &|| Ok(()))
}

/// Like [`verify_wal_segment_file`], polling `check_cancel` before each WAL frame so engine
/// close or caller cancellation aborts promptly (`docs/internals/storage-and-wal.md`).
///
/// # Errors
///
/// As [`verify_wal_segment_file`], plus any error returned by `check_cancel`.
pub fn verify_wal_segment_file_cancellable(
    vfs: &dyn Vfs,
    name: &str,
    allow_torn_tail: bool,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<u64> {
    check_cancel()?;
    let Some(name_ts) = parse_segment_name(name) else {
        return Err(Error::wal_corrupted(
            name.to_owned(),
            0,
            "invalid WAL segment filename".to_owned(),
        ));
    };
    let rf = vfs.open_read(name)?;
    let mut win = OwnedSegmentWindow::open(rf, WAL_READ_WINDOW.max(HEADER_LEN))?;
    let file_len = win.file_len;
    if file_len < HEADER_LEN as u64 {
        if allow_torn_tail {
            return Ok(file_len);
        }
        return Err(Error::wal_corrupted(
            name.to_owned(),
            0,
            "WAL segment header truncated".to_owned(),
        ));
    }
    let head = win.with(|w| Ok(w.slice_at(0, HEADER_LEN)?.to_vec()))?;
    let header = match classify(&head) {
        SegmentClass::Current(h) => {
            if h.first_commit_ts != name_ts {
                return Err(Error::wal_corrupted(
                    name.to_owned(),
                    0,
                    format!(
                        "WAL segment header first_commit_ts {} != filename {}",
                        h.first_commit_ts.get(),
                        name_ts.get()
                    ),
                ));
            }
            h
        }
        SegmentClass::Invalid if allow_torn_tail => return Ok(file_len),
        SegmentClass::Invalid => {
            return Err(Error::wal_corrupted(
                name.to_owned(),
                0,
                "WAL segment header invalid or CRC mismatch".to_owned(),
            ));
        }
        SegmentClass::Other(v) => {
            return Err(Error::unsupported_format(
                name.to_owned(),
                rizzdb_core::FormatKind::WalSegment,
                u32::from(v),
                u32::from(SEGMENT_FORMAT),
            ));
        }
    };
    let mut pos = HEADER_LEN as u64;
    while pos < file_len {
        check_cancel()?;
        let starts_zero = win.with(|w| Ok(w.slice_at(pos, 1)?.first() == Some(&0)))?;
        if starts_zero && win.with(|w| w.all_zero_from_cancellable(pos, check_cancel))? {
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
                return Err(Error::wal_corrupted(
                    name.to_owned(),
                    pos,
                    "WAL frame CRC mismatch or truncated frame".to_owned(),
                ));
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
    /// Trailing bytes discarded due to a torn header or torn frame (`docs/internals/storage-and-wal.md`).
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
    chunk_index: FxMap<TxnId, BTreeMap<u32, ChunkLoc>>,
    /// Highest `TxnId` observed in any valid WAL frame (including uncommitted chunks and aborts,
    /// `ADR-0081`), so recovery never reuses a transaction id whose orphan chunks remain on disk.
    max_seen_txn_id: Option<TxnId>,
    /// Optional cooperative cancellation callback polled before each segment and frame (`docs/internals/storage-and-wal.md`).
    check_cancel: Option<&'a dyn Fn() -> Result<()>>,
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
            return Err(Error::wal_corrupted(
                "wal".to_owned(),
                0,
                "WAL replay point at u64::MAX cannot advance".to_owned(),
            ));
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
            chunk_index: FxMap::new(),
            max_seen_txn_id: None,
            check_cancel: None,
        })
    }

    /// Attaches a cooperative cancellation callback polled before every segment and frame
    /// (`docs/internals/storage-and-wal.md`).
    #[must_use]
    pub fn with_cancel(mut self, check_cancel: &'a dyn Fn() -> Result<()>) -> Self {
        self.check_cancel = Some(check_cancel);
        self
    }

    fn poll_cancel(&self) -> Result<()> {
        if let Some(cb) = self.check_cancel {
            cb()?;
        }
        Ok(())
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
        let file = match self.vfs.open_read(name) {
            Ok(file) => file,
            Err(_) if self.vfs.exists(name).is_ok_and(|exists| !exists) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut win = OwnedSegmentWindow::open(file, self.window_size)?;
        let head = win.with(|w| Ok(w.slice_at(0, HEADER_LEN)?.to_vec()))?;
        let SegmentClass::Current(header) = classify(&head) else {
            // Covered segments of other formats cannot carry format-8 chunks and stay unread.
            return Ok(());
        };
        let mut pos = HEADER_LEN as u64;
        while pos < win.file_len {
            self.poll_cancel()?;
            let starts_zero = win.with(|w| Ok(w.slice_at(pos, 1)?.first() == Some(&0)))?;
            let cancel = self.check_cancel.unwrap_or(&|| Ok(()));
            if starts_zero && win.with(|w| w.all_zero_from_cancellable(pos, cancel))? {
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
                    Some(crate::codec::KIND_CATALOG_AND_COMMIT) => {
                        if let Ok(WalFrame::PairChunked(_, tc)) = decode_wal_frame(payload) {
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
            self.poll_cancel()?;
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
                let cancel = self.check_cancel.unwrap_or(&|| Ok(()));
                if last && win.with(|w| torn_header_window(&head, w, cancel))? {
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
        self.poll_cancel()?;
        if let Some(entry) = self.pending.take() {
            self.expected = entry.record.commit_ts().next();
            return Ok(FrameStep::Entry(entry));
        }
        let after = self.after;
        let check_cancel = self.check_cancel;
        let Some(seg) = self.active.as_mut() else {
            return Err(corrupted_at("", 0, "missing active WAL segment"));
        };
        loop {
            if let Some(cb) = check_cancel {
                cb()?;
            }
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
            let cancel = check_cancel.unwrap_or(&|| Ok(()));
            if starts_with_zero && seg.win.with(|w| w.all_zero_from_cancellable(pos, cancel))? {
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
                    WalFrame::PairChunked(cat, tc) => {
                        Self::record_txn_id(&mut self.max_seen_txn_id, tc.txn_id);
                        let cat_ts = cat.commit_ts;
                        let commit_ts = tc.commit_ts;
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
                                format!("mixed v2 frame commit ts {commit_ts} overflows u64::MAX"),
                            )
                        })?;
                        seg.seg_next = next_commit_ts;
                        seg.pos = pos + frame_len;
                        let indexed = self.chunk_index.remove(&tc.txn_id).unwrap_or_default();
                        if commit_ts > after {
                            let chunks = verify_txn_chunks(&name, pos, commit_ts, &tc, indexed)?;
                            let commit_entry = Box::new(WalEntry {
                                record: Record::Commit(CommitRecord {
                                    commit_ts: tc.commit_ts,
                                    txn_id: tc.txn_id,
                                    catalog_version: tc.catalog_version,
                                    mutations: tc.mutations,
                                }),
                                file: name.clone(),
                                offset: pos,
                                chunks,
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
                            let chunks = verify_txn_chunks(&name, pos, ts, &tc, indexed)?;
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
                    let cancel = check_cancel.unwrap_or(&|| Ok(()));
                    if last
                        && let Some((lost, discarded_tail_bytes)) = seg
                            .win
                            .with(|w| torn_group_window(&name, w, pos, last_ts, &header, cancel))?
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

/// Verifies that all chunks `0..tc.chunk_count` were seen for `tc.txn_id` and that their running
/// CRC32C matches `tc.chunks_crc`, returning the ordered `ChunkLoc` list (`ADR-0081`).
fn verify_txn_chunks(
    name: &str,
    pos: u64,
    ts: Timestamp,
    tc: &crate::record::TxnCommitRecord,
    indexed: std::collections::BTreeMap<u32, ChunkLoc>,
) -> Result<Vec<ChunkLoc>> {
    if indexed.len() != tc.chunk_count as usize {
        return Err(corrupted_at(
            name,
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
                name,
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
            name,
            pos,
            format!(
                "chunked commit {} (txn {}) chunks CRC mismatch: got {running_crc:#x}, expected {:#x}",
                ts, tc.txn_id, tc.chunks_crc
            ),
        ));
    }
    Ok(chunks)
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
