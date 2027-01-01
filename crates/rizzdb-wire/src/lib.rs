//! Tier-1 pure `#![no_std]` (zero `alloc`, zero OS I/O) binary wire decoders, zero-copy
//! [`bloom::BloomView`], and MVCC retention kernels for RizzDB.
//!
//! Every module in this crate is compiled with `#![no_std]` (no `alloc` crate) and
//! `#[deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic, clippy::unreachable,
//! clippy::arithmetic_side_effects)]`, guaranteeing 0 B heap allocation, 0 OS syscalls, and
//! panic-free decoding on arbitrary untrusted byte slices by construction.

#![no_std]
#![deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]

/// Zero-copy Bloom filter wire header, fixed-point probe math, and borrowed [`bloom::BloomView`].
pub mod bloom {
    use core::fmt;
    use core::mem::size_of;

    use zerocopy::byteorder::little_endian::U64 as LeU64;
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    /// Most probes per key.
    pub const MAX_PROBES: u8 = 30;

    /// Exact 9-byte Bloom filter block header (`k: u8 | bits: le<u64>`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct BloomHeaderWire {
        /// Probe count (`1..=MAX_PROBES`).
        pub k: u8,
        /// Bit count (multiple of 64, `>= 64`).
        pub bits: LeU64,
    }
    const _: () = assert!(size_of::<BloomHeaderWire>() == 9);

    /// Structured decoding error for a persisted Bloom filter block.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BloomDecodeError {
        /// Fewer than 9 header bytes were provided.
        Truncated,
        /// Probe count `k` outside `1..=MAX_PROBES`.
        InvalidProbeCount(u8),
        /// Bit count `< 64` or not a multiple of 64.
        InvalidBitCount(u64),
        /// Trailing body byte length does not equal `bits / 8`.
        LengthMismatch {
            /// Declared bit count.
            bits: u64,
            /// Actual body byte length.
            actual_bytes: usize,
        },
        /// Filter has fewer bits than distinct keys declared in run properties.
        TooFewBitsForKeys {
            /// Declared bit count.
            bits: u64,
            /// Distinct keys in the run.
            distinct_keys: u64,
        },
    }

    impl fmt::Display for BloomDecodeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match *self {
                Self::Truncated => f.write_str("filter truncated"),
                Self::InvalidProbeCount(k) => write!(f, "filter probe count {k}"),
                Self::InvalidBitCount(bits) => write!(f, "filter bit count {bits}"),
                Self::LengthMismatch { bits, actual_bytes } => {
                    write!(f, "filter of {bits} bits has {actual_bytes} bytes of words")
                }
                Self::TooFewBitsForKeys {
                    bits,
                    distinct_keys,
                } => write!(f, "filter of {bits} bits for {distinct_keys} distinct keys"),
            }
        }
    }

    impl core::error::Error for BloomDecodeError {}

    /// Fixed-point integer approximation of `clamp(round(bits_per_key * ln 2), 1, 30)` (7 at 10).
    /// Zero floating-point casts or platform rounding differences.
    #[inline]
    #[must_use]
    pub const fn probes_for(bits_per_key: u32) -> u8 {
        let scaled = (bits_per_key as u64)
            .saturating_mul(693_147)
            .saturating_add(500_000)
            .wrapping_div(1_000_000);
        if scaled < 1 {
            1
        } else if scaled > MAX_PROBES as u64 {
            MAX_PROBES
        } else {
            scaled as u8
        }
    }

    /// Zero-copy borrowed view over a persisted Bloom filter block (`0 B` heap allocation).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct BloomView<'a> {
        k: u8,
        bits: u64,
        words: &'a [LeU64],
    }

    impl<'a> BloomView<'a> {
        /// Decodes a borrowed view over persisted Bloom filter bytes without allocating.
        #[inline]
        pub fn view(bytes: &'a [u8]) -> Result<Self, BloomDecodeError> {
            let (hdr, body) =
                BloomHeaderWire::ref_from_prefix(bytes).map_err(|_| BloomDecodeError::Truncated)?;
            let k = hdr.k;
            if !(1..=MAX_PROBES).contains(&k) {
                return Err(BloomDecodeError::InvalidProbeCount(k));
            }
            let bits = hdr.bits.get();
            if bits < 64 || (bits & 63) != 0 {
                return Err(BloomDecodeError::InvalidBitCount(bits));
            }
            let expected_bytes = bits >> 3;
            if (body.len() as u64) != expected_bytes {
                return Err(BloomDecodeError::LengthMismatch {
                    bits,
                    actual_bytes: body.len(),
                });
            }
            let words =
                <[LeU64]>::ref_from_bytes(body).map_err(|_| BloomDecodeError::LengthMismatch {
                    bits,
                    actual_bytes: body.len(),
                })?;
            Ok(Self { k, bits, words })
        }

        /// Like [`Self::view`], also enforcing `bits >= distinct_keys`.
        #[inline]
        pub fn view_for_keys(
            bytes: &'a [u8],
            distinct_keys: u64,
        ) -> Result<Self, BloomDecodeError> {
            let view = Self::view(bytes)?;
            if view.bits < distinct_keys {
                return Err(BloomDecodeError::TooFewBitsForKeys {
                    bits: view.bits,
                    distinct_keys,
                });
            }
            Ok(view)
        }

        /// Probes per key.
        #[inline]
        #[must_use]
        pub const fn k(&self) -> u8 {
            self.k
        }

        /// Bits of the filter.
        #[inline]
        #[must_use]
        pub const fn bits(&self) -> u64 {
            self.bits
        }

        /// Underlying little-endian 64-bit word slice.
        #[inline]
        #[must_use]
        pub const fn words(&self) -> &'a [LeU64] {
            self.words
        }

        /// Whether a key with `hash` may be present (`false`: certainly absent), with `0 B` heap
        /// allocation.
        #[inline]
        #[must_use]
        pub fn may_contain(&self, hash: u64) -> bool {
            let h1 = hash & 0xFFFF_FFFF;
            let h2 = (hash >> 32) | 1;
            let bits = self.bits;
            let is_pow2 = bits.is_power_of_two();
            let mask = bits.wrapping_sub(1);
            let mut pos = h1;
            for _ in 0..self.k {
                let b = if is_pow2 {
                    pos & mask
                } else {
                    match pos.checked_rem(bits) {
                        Some(rem) => rem,
                        None => return false,
                    }
                };
                #[allow(clippy::cast_possible_truncation)]
                let w = (b >> 6) as usize;
                let Some(word) = self.words.get(w) else {
                    return false;
                };
                if (word.get() & (1u64 << (b & 63))) == 0 {
                    return false;
                }
                pos = pos.wrapping_add(h2);
            }
            true
        }
    }
}

/// Zero-copy, panic-free `.run` file header and footer wire layouts (`docs/internals/storage-and-wal.md`).
pub mod run {
    use core::mem::size_of;

    use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    /// 8-byte `.run` file envelope magic (`RZRUN\0\0\x01`).
    pub const RUN_MAGIC: [u8; 8] = *b"RZRUN\0\0\x01";
    /// Exact byte length of [`RunHeaderWire`].
    pub const RUN_HEADER_LEN: usize = 32;
    /// Exact byte length of [`RunFooterWire`].
    pub const RUN_FOOTER_LEN: usize = 64;
    /// 4-byte `.run` footer magic (`RZRF`).
    pub const RUN_FOOTER_MAGIC: [u8; 4] = *b"RZRF";
    /// Minimum valid `.run` file byte length (`header + footer`).
    pub const MIN_RUN_BYTES: u64 = (RUN_HEADER_LEN as u64) + (RUN_FOOTER_LEN as u64);

    /// Exact 32-byte `.run` file header (including non-zero `header_crc` at bytes `28..32` across
    /// all formats `0`/`2`/`3`/`4`; `docs/internals/storage-and-wal.md`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct RunHeaderWire {
        /// 8-byte envelope magic (`RZRUN\0\0\x01`).
        pub magic: [u8; 8],
        /// Persisted file ID.
        pub file_id: LeU64,
        /// Tree tag (`1` = rows, `3` = ordered index).
        pub tree: u8,
        /// Block format byte (`0`, `2`, `3`, `4`).
        pub format: u8,
        /// Reserved zero padding bytes.
        pub pad0: [u8; 2],
        /// Table ID.
        pub table_id: LeU32,
        /// Index ID (`0` for row tree).
        pub index_id: LeU32,
        /// Non-zero CRC-32C over bytes `0..28` (enforced on Formats 0, 2, 3, and 4; `docs/internals/storage-and-wal.md`).
        pub header_crc: LeU32,
    }
    const _: () = assert!(size_of::<RunHeaderWire>() == RUN_HEADER_LEN);
    const _: () = assert!(core::mem::offset_of!(RunHeaderWire, tree) == 16);
    const _: () = assert!(core::mem::offset_of!(RunHeaderWire, format) == 17);
    const _: () = assert!(core::mem::offset_of!(RunHeaderWire, table_id) == 20);
    const _: () = assert!(core::mem::offset_of!(RunHeaderWire, index_id) == 24);
    const _: () = assert!(core::mem::offset_of!(RunHeaderWire, header_crc) == 28);

    /// Exact 64-byte `.run` file footer (`len - 64`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct RunFooterWire {
        /// Offset of the block index section.
        pub index_offset: LeU64,
        /// Byte length of the block index section.
        pub index_len: LeU32,
        /// Offset of the Bloom filter section.
        pub filter_offset: LeU64,
        /// Byte length of the Bloom filter section.
        pub filter_len: LeU32,
        /// Byte length of the column group directory / zones block (`0` for entries runs).
        pub zones_len: LeU32,
        /// Offset of the run properties section.
        pub props_offset: LeU64,
        /// Byte length of the run properties section.
        pub props_len: LeU32,
        /// CRC32C over the contiguous metadata region `[index | filter | props | zones]`.
        pub meta_crc: LeU32,
        /// Number of data blocks / row groups in the run.
        pub block_count: LeU32,
        /// File ID echoed from the header.
        pub file_id: LeU64,
        /// 4-byte footer magic (`RZRF`).
        pub magic: [u8; 4],
        /// CRC32C over bytes `0..60`.
        pub footer_crc: LeU32,
    }
    const _: () = assert!(size_of::<RunFooterWire>() == RUN_FOOTER_LEN);

    /// Zero-copy, panic-free view over a 32-byte `.run` header.
    #[inline]
    pub fn decode_run_header(bytes: &[u8]) -> Result<&RunHeaderWire, &'static str> {
        let (hdr, _) = RunHeaderWire::ref_from_prefix(bytes).map_err(|_| "header truncated")?;
        Ok(hdr)
    }

    /// Zero-copy, panic-free view and caller-supplied CRC verification over a 64-byte `.run`
    /// footer.
    #[inline]
    pub fn decode_run_footer_with_crc(
        bytes: &[u8],
        crc32c: impl FnOnce(&[u8]) -> u32,
    ) -> Result<(&RunFooterWire, u32), &'static str> {
        let footer = RunFooterWire::ref_from_bytes(bytes).map_err(|_| "footer truncated")?;
        if footer.magic != RUN_FOOTER_MAGIC {
            return Err("footer magic");
        }
        let body = bytes.get(..60).ok_or("footer truncated")?;
        let crc = footer.footer_crc.get();
        if crc32c(body) != crc {
            return Err("footer CRC");
        }
        Ok((footer, crc))
    }

    /// Structural zero-copy `.run` footer bounds check (`file_id`, magic, and non-overflowing
    /// section bounds within `[0, file_len - 64]`).
    #[inline]
    pub fn view_run_footer_checked(
        bytes: &[u8],
        file_id: u64,
        file_len: u64,
    ) -> Result<&RunFooterWire, &'static str> {
        let Some(footer_off) = file_len.checked_sub(RUN_FOOTER_LEN as u64) else {
            return Err("footer truncated");
        };
        if file_len < MIN_RUN_BYTES {
            return Err("footer truncated");
        }
        let (footer, _) = RunFooterWire::ref_from_prefix(bytes).map_err(|_| "footer truncated")?;
        if footer.magic != RUN_FOOTER_MAGIC {
            return Err("footer magic");
        }
        if footer.file_id.get() != file_id {
            return Err("footer file_id");
        }
        let idx_end = footer
            .index_offset
            .get()
            .checked_add(u64::from(footer.index_len.get()));
        let flt_end = footer
            .filter_offset
            .get()
            .checked_add(u64::from(footer.filter_len.get()));
        let prp_end = footer
            .props_offset
            .get()
            .checked_add(u64::from(footer.props_len.get()));
        match (idx_end, flt_end, prp_end) {
            (Some(ie), Some(fe), Some(pe))
                if ie <= footer_off && fe <= footer_off && pe <= footer_off =>
            {
                Ok(footer)
            }
            _ => Err("footer section out of bounds"),
        }
    }
}

/// Zero-copy, panic-free `.seg` header, footer, and block-trailer wire layouts (`ADR-0083`).
pub mod seg {
    use core::mem::size_of;

    use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    /// Exact byte length of [`SegHeaderWire`].
    pub const SEG_HEADER_LEN: usize = 8;
    /// Exact byte length of [`SegFooterWire`].
    pub const SEG_FOOTER_LEN: usize = 48;
    /// 4-byte `.seg` footer magic (`RZSF`).
    pub const SEG_FOOTER_MAGIC: [u8; 4] = *b"RZSF";
    /// Minimum valid `.seg` file byte length (`header + footer`).
    pub const MIN_SEG_BYTES: u64 = (SEG_HEADER_LEN as u64) + (SEG_FOOTER_LEN as u64);

    /// Exact 8-byte `.seg` header magic.
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct SegHeaderWire {
        /// 8-byte segment file magic.
        pub magic: [u8; 8],
    }
    const _: () = assert!(size_of::<SegHeaderWire>() == SEG_HEADER_LEN);

    /// Exact 48-byte `.seg` container trailer (`len - 48`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct SegFooterWire {
        /// Byte offset of the metadata section.
        pub meta_offset: LeU64,
        /// Byte length of the metadata section.
        pub meta_len: LeU32,
        /// CRC-32C over the metadata payload.
        pub meta_crc: LeU32,
        /// Row count stored in this segment.
        pub row_count: LeU64,
        /// Maximum timestamp covered by this segment.
        pub max_ts: LeU64,
        /// Number of data blocks in this segment.
        pub block_count: LeU32,
        /// Family-specific 4-byte footer flags.
        pub flags: [u8; 4],
        /// 4-byte footer magic (`RZSF`).
        pub magic: [u8; 4],
        /// CRC-32C over bytes `0..44`.
        pub footer_crc: LeU32,
    }
    const _: () = assert!(size_of::<SegFooterWire>() == SEG_FOOTER_LEN);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, meta_offset) == 0);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, meta_len) == 8);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, meta_crc) == 12);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, row_count) == 16);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, max_ts) == 24);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, block_count) == 32);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, flags) == 36);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, magic) == 40);
    const _: () = assert!(core::mem::offset_of!(SegFooterWire, footer_crc) == 44);

    /// Exact 4-byte block CRC trailer appended to every `.seg` data block.
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct SegBlockTrailerWire {
        /// CRC-32C over the preceding block payload bytes.
        pub crc: LeU32,
    }
    const _: () = assert!(size_of::<SegBlockTrailerWire>() == 4);

    /// Validates an 8-byte `.seg` header magic without panicking or allocating.
    #[inline]
    pub fn decode_seg_header<'a>(
        bytes: &'a [u8],
        expected_magic: &[u8; 8],
    ) -> Result<&'a SegHeaderWire, &'static str> {
        let hdr = SegHeaderWire::ref_from_bytes(bytes).map_err(|_| "bad header magic")?;
        if &hdr.magic != expected_magic {
            return Err("bad header magic");
        }
        Ok(hdr)
    }

    /// Validates a 48-byte `.seg` footer magic and caller-supplied CRC-32C without panicking or
    /// allocating.
    #[inline]
    pub fn decode_seg_footer_with_crc(
        bytes: &[u8],
        crc32c: impl FnOnce(&[u8]) -> u32,
    ) -> Result<(&SegFooterWire, u32), &'static str> {
        let footer = SegFooterWire::ref_from_bytes(bytes).map_err(|_| "bad footer magic")?;
        if footer.magic != SEG_FOOTER_MAGIC {
            return Err("bad footer magic");
        }
        let body = bytes.get(..44).ok_or("bad footer magic")?;
        let stored_crc = footer.footer_crc.get();
        if crc32c(body) != stored_crc {
            return Err("footer CRC mismatch");
        }
        Ok((footer, stored_crc))
    }

    /// Structural zero-copy `.seg` footer bounds check (magic and metadata section inside
    /// `[SEG_HEADER_LEN, file_len - SEG_FOOTER_LEN]`).
    #[inline]
    pub fn view_seg_footer_checked(
        bytes: &[u8],
        file_len: u64,
    ) -> Result<&SegFooterWire, &'static str> {
        let Some(footer_off) = file_len.checked_sub(SEG_FOOTER_LEN as u64) else {
            return Err("bad footer magic");
        };
        if file_len < MIN_SEG_BYTES {
            return Err("bad footer magic");
        }
        let (footer, _) = SegFooterWire::ref_from_prefix(bytes).map_err(|_| "bad footer magic")?;
        if footer.magic != SEG_FOOTER_MAGIC {
            return Err("bad footer magic");
        }
        let meta_off = footer.meta_offset.get();
        let Some(meta_end) = meta_off.checked_add(u64::from(footer.meta_len.get())) else {
            return Err("footer meta out of bounds");
        };
        if meta_off < SEG_HEADER_LEN as u64 || meta_end > footer_off {
            return Err("footer meta out of bounds");
        }
        Ok(footer)
    }

    /// Splits a `[payload || crc32c]` segment block and validates its 4-byte CRC trailer.
    #[inline]
    pub fn decode_crc_block_with_crc(
        raw: &[u8],
        payload_len: usize,
        crc32c: impl FnOnce(&[u8]) -> u32,
    ) -> Result<&[u8], &'static str> {
        let (payload, trailer_bytes) = raw
            .split_at_checked(payload_len)
            .ok_or("short read on segment block")?;
        let trailer = SegBlockTrailerWire::ref_from_bytes(trailer_bytes)
            .map_err(|_| "short read on segment block")?;
        if trailer.crc.get() != crc32c(payload) {
            return Err("block CRC mismatch");
        }
        Ok(payload)
    }
}

/// Zero-copy, panic-free WAL segment and frame header wire layouts (`docs/internals/storage-and-wal.md`, `docs/internals/storage-and-wal.md`).
pub mod wal {
    use core::mem::size_of;

    use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    /// Exact byte length of [`WalSegmentHeaderWire`].
    pub const WAL_HEADER_LEN: usize = 28;
    /// Exact byte length of [`WalFrameHeaderWire`].
    pub const WAL_FRAME_HEADER_LEN: usize = 16;

    /// Exact 28-byte WAL segment header (`magic[7] | format | first_commit_ts | salt | header_crc`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct WalSegmentHeaderWire {
        /// 7-byte segment magic (`RZWAL\0\0` or legacy `NXWAL\0\0`).
        pub magic: [u8; 7],
        /// Format version byte.
        pub format: u8,
        /// Commit timestamp of the segment's first record.
        pub first_commit_ts: LeU64,
        /// Per-segment salt mixed into every frame CRC.
        pub salt: LeU64,
        /// CRC-32C over bytes `0..24`.
        pub header_crc: LeU32,
    }
    const _: () = assert!(size_of::<WalSegmentHeaderWire>() == WAL_HEADER_LEN);

    /// Exact 16-byte WAL frame header (`len | crc | synced_through`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct WalFrameHeaderWire {
        /// Payload byte length (`1..=max_record`).
        pub len: LeU32,
        /// Frame CRC-32C (`salt || len || synced_through || payload`).
        pub crc: LeU32,
        /// Durable WAL timestamp when the frame was appended.
        pub synced_through: LeU64,
    }
    const _: () = assert!(size_of::<WalFrameHeaderWire>() == WAL_FRAME_HEADER_LEN);

    /// Pure classification of a WAL segment's opening bytes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WalSegmentKind {
        /// Current format header with validated CRC-32C.
        Current {
            /// Format version byte.
            format: u8,
            /// Commit timestamp of the segment's first record.
            first_commit_ts: u64,
            /// Per-segment frame CRC salt.
            salt: u64,
        },
        /// Another recognized format version (older or newer).
        Other(u8),
        /// Unrecognized magic, truncated header, zero format byte, or CRC mismatch.
        Invalid,
    }

    /// Zero-copy, panic-free WAL segment header classifier using a caller-supplied CRC-32C
    /// function.
    #[inline]
    pub fn classify_wal_header_with_crc(
        data: &[u8],
        current_magic: &[u8; 7],
        legacy_magic: &[u8; 7],
        current_format: u8,
        crc32c: impl FnOnce(&[u8]) -> u32,
    ) -> WalSegmentKind {
        let prefix = data.first_chunk::<7>();
        let is_current = prefix == Some(current_magic);
        let is_legacy = prefix == Some(legacy_magic);
        if !is_current && !is_legacy {
            return WalSegmentKind::Invalid;
        }
        let Some(&format) = data.get(7) else {
            return WalSegmentKind::Invalid;
        };
        if format == 1 {
            return WalSegmentKind::Other(format);
        }
        let Ok((hdr, _)) = WalSegmentHeaderWire::ref_from_prefix(data) else {
            return WalSegmentKind::Invalid;
        };
        let Some(crc_body) = data.get(..24) else {
            return WalSegmentKind::Invalid;
        };
        if hdr.format == 0 || crc32c(crc_body) != hdr.header_crc.get() {
            return WalSegmentKind::Invalid;
        }
        if is_legacy {
            return if hdr.format < current_format {
                WalSegmentKind::Other(hdr.format)
            } else {
                WalSegmentKind::Invalid
            };
        }
        if hdr.format != current_format {
            return WalSegmentKind::Other(hdr.format);
        }
        WalSegmentKind::Current {
            format: hdr.format,
            first_commit_ts: hdr.first_commit_ts.get(),
            salt: hdr.salt.get(),
        }
    }

    /// Parses a 4-byte little-endian WAL frame length prefix without panicking.
    #[inline]
    #[must_use]
    pub fn decode_wal_frame_len(data: &[u8]) -> Option<u32> {
        let (len, _) = LeU32::ref_from_prefix(data).ok()?;
        Some(len.get())
    }

    /// Parses and bounds-checks a 16-byte WAL frame header (`1..=max_record`) without panicking.
    #[inline]
    #[must_use]
    pub fn decode_wal_frame_header(
        data: &[u8],
        max_record: usize,
    ) -> Option<(&WalFrameHeaderWire, &[u8])> {
        let (hdr, rest) = WalFrameHeaderWire::ref_from_prefix(data).ok()?;
        let len = hdr.len.get() as usize;
        if len == 0 || len > max_record {
            return None;
        }
        Some((hdr, rest))
    }
}

/// Pure MVCC snapshot visibility and flush/compaction version-retention kernels.
pub mod mvcc {
    /// Whether an entry at `entry_ts` is visible to a snapshot at `snap_ts` (before checking
    /// newer versions of the same key).
    #[inline]
    #[must_use]
    pub const fn is_version_visible(entry_ts: u64, snap_ts: u64) -> bool {
        entry_ts <= snap_ts
    }

    /// Pure MVCC version-retention rule for descending versions of one key during memtable flush
    /// (`horizon = min(version_horizon, freeze_ts)`).
    ///
    /// Returns `(keep_entry, next_already_kept_at_or_below)`. Every version strictly newer than
    /// `horizon` is retained, plus the newest single version at or below `horizon` so every
    /// snapshot with `snap_ts >= version_horizon` observes the exact same visible version before
    /// and after dropping older history.
    #[inline]
    #[must_use]
    pub const fn should_keep_version(
        entry_ts: u64,
        horizon: u64,
        already_kept_at_or_below: bool,
    ) -> (bool, bool) {
        if entry_ts > horizon {
            (true, already_kept_at_or_below)
        } else if !already_kept_at_or_below {
            (true, true)
        } else {
            (false, true)
        }
    }

    /// Compaction variant of [`should_keep_version`], also dropping a tombstone when it is the
    /// oldest kept version at or below `horizon` and no lower LSM level holds the key (`at_base`).
    ///
    /// Returns `(keep_entry, next_already_kept_at_or_below, dropped_base_tombstone)`.
    #[inline]
    #[must_use]
    pub const fn should_keep_compaction_version(
        entry_ts: u64,
        horizon: u64,
        already_kept_at_or_below: bool,
        is_put: bool,
        at_base: bool,
    ) -> (bool, bool, bool) {
        if entry_ts > horizon {
            (true, already_kept_at_or_below, false)
        } else if already_kept_at_or_below {
            (false, true, false)
        } else if !is_put && at_base {
            (false, true, true)
        } else {
            (true, true, false)
        }
    }
}

/// Zero-copy, panic-free portable Roaring bitmap header/container validation and heap estimation
/// (`ADR-0113`, `ADR-0117`).
pub mod roaring {
    /// Per-container slot size in `roaring 0.12`'s `Vec<Container>` (40 bytes on 64-bit targets).
    pub const CONTAINER_SLOT_BYTES: u64 = 40;
    /// Minimum `Vec<Container>` allocation size in `roaring`.
    pub const MIN_CONTAINER_SLOTS: u64 = 4;
    /// Heap allocation of one bitset container (`Box<[u64; 1024]>` = 8,192 bytes).
    pub const BITSET_STORE_BYTES: u64 = 8_192;

    const SERIAL_COOKIE_NO_RUN: u32 = 12_346;
    const SERIAL_COOKIE_RUN: u32 = 12_347;
    const NO_OFFSET_THRESHOLD: usize = 4;
    const ARRAY_MAX_CARD: usize = 4_096;
    const BITMAP_BYTES: usize = 8_192;

    #[inline]
    fn read_le_u16(bytes: &[u8], pos: usize) -> Option<u16> {
        let chunk = bytes.get(pos..)?.first_chunk::<2>()?;
        Some(u16::from_le_bytes(*chunk))
    }

    #[inline]
    fn read_le_u32(bytes: &[u8], pos: usize) -> Option<u32> {
        let chunk = bytes.get(pos..)?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*chunk))
    }

    /// Validates a portable Roaring byte slice and returns the worst-case heap byte footprint that
    /// `RoaringBitmap::deserialize_from` will allocate, **before** allocating anything.
    ///
    /// # Errors
    ///
    /// Returns a static diagnostic string if the serialized header, container descriptors,
    /// offsets, runs, or length are malformed.
    pub fn validate_roaring_and_estimate_heap(bytes: &[u8]) -> Result<u64, &'static str> {
        let cookie = read_le_u32(bytes, 0).ok_or("truncated roaring header")?;
        let (size, has_runs, has_offsets, mut pos) = if cookie == SERIAL_COOKIE_NO_RUN {
            let size = read_le_u32(bytes, 4).ok_or("truncated roaring size")? as usize;
            if size == 0 {
                if bytes.len() != 8 {
                    return Err("trailing bytes in empty roaring bitmap");
                }
                return Ok(0);
            }
            (size, false, true, 8usize)
        } else if (cookie & 0xFFFF) == SERIAL_COOKIE_RUN {
            let size = (cookie >> 16).saturating_add(1) as usize;
            (size, true, size >= NO_OFFSET_THRESHOLD, 4usize)
        } else {
            return Err("invalid roaring cookie");
        };

        if size > 65_536 {
            return Err("too many roaring containers");
        }

        let run_bits = if has_runs {
            let n = size.saturating_add(7) >> 3;
            let end = pos.checked_add(n).ok_or("roaring run bitmap overflow")?;
            let slice = bytes.get(pos..end).ok_or("truncated roaring run bitmap")?;
            pos = end;
            Some(slice)
        } else {
            None
        };

        let desc_bytes = size.checked_mul(4).ok_or("roaring descriptor overflow")?;
        let desc_end = pos
            .checked_add(desc_bytes)
            .ok_or("roaring descriptor overflow")?;
        let desc = bytes
            .get(pos..desc_end)
            .ok_or("truncated roaring descriptors")?;
        pos = desc_end;

        let mut prev_key = 0u16;
        for i in 0..size {
            let off = i.checked_mul(4).ok_or("roaring descriptor overflow")?;
            let key = read_le_u16(desc, off).ok_or("truncated roaring descriptors")?;
            if i > 0 && key <= prev_key {
                return Err("roaring container keys not strictly ascending");
            }
            prev_key = key;
        }

        let offsets = if has_offsets {
            let off_bytes = size.checked_mul(4).ok_or("roaring offset table overflow")?;
            let off_end = pos
                .checked_add(off_bytes)
                .ok_or("roaring offset table overflow")?;
            let slice = bytes
                .get(pos..off_end)
                .ok_or("truncated roaring offset table")?;
            pos = off_end;
            Some(slice)
        } else {
            None
        };

        let mut store_bytes = 0u64;
        for i in 0..size {
            let desc_off = i.checked_mul(4).ok_or("roaring descriptor overflow")?;
            if let Some(offs) = offsets {
                let declared =
                    read_le_u32(offs, desc_off).ok_or("truncated roaring offset table")? as usize;
                if declared != pos {
                    return Err("roaring container offset mismatch");
                }
            }
            let card_off = desc_off
                .checked_add(2)
                .ok_or("roaring descriptor overflow")?;
            let card_minus_one =
                read_le_u16(desc, card_off).ok_or("truncated roaring descriptors")?;
            let card = usize::from(card_minus_one).saturating_add(1);
            let is_run = run_bits.is_some_and(|rb| {
                rb.get(i >> 3)
                    .is_some_and(|&byte| (byte & (1u8 << (i & 7))) != 0)
            });
            if is_run {
                let n_runs = read_le_u16(bytes, pos).ok_or("truncated roaring run count")? as usize;
                pos = pos.checked_add(2).ok_or("roaring run header overflow")?;
                if n_runs == 0 {
                    return Err("empty roaring run container");
                }
                let run_bytes = n_runs
                    .checked_mul(4)
                    .ok_or("roaring run payload overflow")?;
                let run_end = pos
                    .checked_add(run_bytes)
                    .ok_or("roaring run payload overflow")?;
                if run_end > bytes.len() {
                    return Err("truncated roaring run container");
                }
                let mut prev_end = 0u32;
                let mut total_card = 0usize;
                for r in 0..n_runs {
                    let start = u32::from(
                        read_le_u16(bytes, pos).ok_or("truncated roaring run container")?,
                    );
                    let len_off = pos.checked_add(2).ok_or("roaring run payload overflow")?;
                    let run_len = u32::from(
                        read_le_u16(bytes, len_off).ok_or("truncated roaring run container")?,
                    );
                    pos = pos.checked_add(4).ok_or("roaring run payload overflow")?;
                    if r > 0 && start <= prev_end.saturating_add(1) {
                        return Err("overlapping, contiguous, or unsorted roaring runs");
                    }
                    let end = start.saturating_add(run_len);
                    if end > 65_535 {
                        return Err("roaring run exceeds 65535");
                    }
                    prev_end = end;
                    total_card = total_card.saturating_add(run_len.saturating_add(1) as usize);
                }
                if total_card != card {
                    return Err("roaring run container cardinality mismatch");
                }
                let decoded_store = (run_bytes as u64).saturating_mul(2);
                store_bytes = store_bytes.saturating_add(decoded_store);
            } else if card <= ARRAY_MAX_CARD {
                let payload_len = card
                    .checked_mul(2)
                    .ok_or("roaring array container overflow")?;
                let end = pos
                    .checked_add(payload_len)
                    .ok_or("roaring array container overflow")?;
                if end > bytes.len() {
                    return Err("truncated roaring array container");
                }
                pos = end;
                store_bytes = store_bytes.saturating_add(payload_len as u64);
            } else {
                let end = pos
                    .checked_add(BITMAP_BYTES)
                    .ok_or("roaring bitmap container overflow")?;
                if end > bytes.len() {
                    return Err("truncated roaring bitmap container");
                }
                pos = end;
                store_bytes = store_bytes.saturating_add(BITSET_STORE_BYTES);
            }
        }

        if pos != bytes.len() {
            return Err("trailing bytes in roaring bitmap");
        }

        let containers = size as u64;
        let container_vec_bytes = if containers <= MIN_CONTAINER_SLOTS {
            containers.saturating_mul(CONTAINER_SLOT_BYTES)
        } else {
            // Exact midpoint factor `40 * 1.25 = 50` bytes per container slot.
            containers.saturating_mul(50)
        };
        Ok(container_vec_bytes.saturating_add(store_bytes))
    }
}

#[cfg(kani)]
mod verify_kani;

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::bloom::{BloomDecodeError, BloomView, probes_for};
    use super::mvcc::{should_keep_compaction_version, should_keep_version};
    use super::run::{RUN_FOOTER_MAGIC, RunFooterWire, decode_run_header, view_run_footer_checked};
    use super::seg::{SEG_FOOTER_MAGIC, decode_seg_header, view_seg_footer_checked};
    use super::wal::{WalSegmentKind, classify_wal_header_with_crc, decode_wal_frame_header};

    #[test]
    fn filter_probes_and_view_roundtrip() {
        assert_eq!(probes_for(0), 1);
        assert_eq!(probes_for(10), 7);
        assert_eq!(probes_for(100), 30);
        assert_eq!(BloomView::view(&[]), Err(BloomDecodeError::Truncated));

        let mut raw = [0u8; 25];
        raw[0] = 7;
        raw[1..9].copy_from_slice(&128u64.to_le_bytes());
        let h = 0x1234_5678_9abc_def0u64;
        let mut words = [0u64; 2];
        let mut pos = h & 0xFFFF_FFFF;
        let hi = (h >> 32) | 1;
        for _ in 0..7 {
            let b = pos & 127;
            words[(b / 64) as usize] |= 1u64 << (b & 63);
            pos = pos.wrapping_add(hi);
        }
        raw[9..17].copy_from_slice(&words[0].to_le_bytes());
        raw[17..25].copy_from_slice(&words[1].to_le_bytes());
        let view = BloomView::view_for_keys(&raw, 1).expect("valid bloom");
        assert!(view.may_contain(h));
    }

    #[test]
    fn wire_decoders_reject_truncated_inputs_cleanly() {
        assert!(decode_run_header(&[0u8; 31]).is_err());
        assert!(view_run_footer_checked(&[0u8; 64], 1, 95).is_err());
        let mut rf = [0u8; 64];
        rf[56..60].copy_from_slice(&RUN_FOOTER_MAGIC);
        rf[48..56].copy_from_slice(&7u64.to_le_bytes());
        let _: &RunFooterWire = view_run_footer_checked(&rf, 7, 128).expect("valid run footer");

        assert!(decode_seg_header(&[0u8; 7], b"RZSEG\0\0\x01").is_err());
        let mut sf = [0u8; 48];
        sf[0..8].copy_from_slice(&8u64.to_le_bytes());
        sf[8..12].copy_from_slice(&16u32.to_le_bytes());
        sf[40..44].copy_from_slice(&SEG_FOOTER_MAGIC);
        assert!(view_seg_footer_checked(&sf, 80).is_ok());

        assert_eq!(
            classify_wal_header_with_crc(&[], b"RZWAL\0\0", b"NXWAL\0\0", 7, |_| 0),
            WalSegmentKind::Invalid
        );
        assert!(decode_wal_frame_header(&[0u8; 16], 1024).is_none());
    }

    #[test]
    fn mvcc_retention_preserves_horizon_and_base_tombstone_drop() {
        assert_eq!(should_keep_version(20, 10, false), (true, false));
        assert_eq!(should_keep_version(10, 10, false), (true, true));
        assert_eq!(should_keep_version(5, 10, true), (false, true));
        assert_eq!(
            should_keep_compaction_version(10, 10, false, false, true),
            (false, true, true)
        );
        assert_eq!(
            should_keep_compaction_version(10, 10, false, false, false),
            (true, true, false)
        );
    }
}
