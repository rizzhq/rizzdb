//! WAL segments: writer and reader (ADR-0002, docs/internals/storage-and-wal.md).

mod reader;
mod segment;
#[cfg(test)]
mod tests;
mod writer;

use rizzdb_core::Timestamp;
use segment::{SegmentClass, classify};

pub use reader::{
    ChunkLoc, WalEntry, WalReader, WalScan, WalSegment, read_chunk, read_wal,
    verify_wal_segment_file, verify_wal_segment_file_cancellable, verify_wal_segments,
    verify_wal_segments_cancellable,
};
pub use segment::{
    SegmentList, WAL_READ_WINDOW, frames_end, list_segments, parse_segment_name, segment_name,
    verified_frames_end, verify_backup_wal, wire, write_empty_segment,
};
pub(crate) use segment::{file_holds_data, segment_format_error};
pub use writer::{
    LastWrite, MAX_SPARE_FAILURES, SPARE_PREFIX, SpareMaker, SyncPoint, SyncStats, WalWriter,
    is_spare_name,
};

/// Maximum encoded record size.
pub const MAX_RECORD: usize = 16 * 1024 * 1024;
/// Maximum encoded size of one chunked-transaction mutation chunk (ADR-0081).
pub const MAX_CHUNK: usize = 4 * 1024 * 1024;
/// Segment magic; the format byte follows it (docs/internals/storage-and-wal.md).
pub const SEGMENT_MAGIC: [u8; 7] = *b"RZWAL\0\0";
/// Pre-rename segment magic prefix (formats 1–6; docs/internals/storage-and-wal.md): refused as `UnsupportedFormat`
/// so older `NX*` WAL segments are never treated as empty or deleted by `bootstrap`.
const LEGACY_NX_SEGMENT_MAGIC: [u8; 7] = *b"NXWAL\0\0";
/// Segment format this binary writes and reads (docs/internals/storage-and-wal.md; frames carry `synced_through`,
/// ADR-0023 decision 5; docs/internals/indexes-and-segments.md; docs/internals/storage-and-wal.md; ADR-0081 chunked transactions). A segment of any other
/// format is refused with `Error::UnsupportedFormat`, never read (via one classifier,
/// `segment_format_error`).
/// Segment format version written by this binary (`docs/internals/storage-and-wal.md`, `ADR-0090`).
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
