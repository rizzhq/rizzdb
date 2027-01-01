//! Pure-Rust blocked time-series column chunk codecs (`docs/internals/storage-and-wal.md`, `ADR-0050`):
//!
//! - [`Encoding::Delta2`](super::Encoding::Delta2): 128-value blocked second-difference
//!   (delta-of-delta) bit-packing for monotonic or regularly spaced `I64` / `Timestamp` columns.
//! - [`Encoding::FloatXor`](super::Encoding::FloatXor): 128-value blocked Gorilla/Chimp XOR
//!   bitstream encoding for `F64` metric and measurement columns.
//!
//! Both codecs are O(1) random-access via a `FOR_u64(n_blocks + 1)` block-offset directory
//! (each point lookup decodes at most one 128-value block), require zero external dependencies,
//! and enforce strict canonicality (G7), canonical float / type-range checks (G12), and exact
//! zone verification (G13).

use rizzdb_core::F64;

use crate::colblock::{pack, packed_len, width_of};

#[cfg(not(kani))]
use super::for_pack::unpack_block;
use super::for_pack::{ForHdr, put_for_u64};
#[cfg(not(kani))]
use super::fused::FOR_BLOCK;

/// Number of non-NULL values per [`Encoding::Delta2`](super::Encoding::Delta2) block.
pub(crate) const DELTA2_BLOCK: usize = 128;

/// Number of non-NULL values per [`Encoding::FloatXor`](super::Encoding::FloatXor) block.
pub(crate) const FLOAT_XOR_BLOCK: usize = 128;

/// Bijective ZigZag encoding mapping signed `i64` deltas onto small unsigned `u64`s.
#[inline]
pub(crate) const fn zigzag_encode(x: i64) -> u64 {
    ((x << 1) ^ (x >> 63)) as u64
}

/// Inverse of [`zigzag_encode`].
#[inline]
pub(crate) const fn zigzag_decode(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

// ---------------------------------------------------------------------------------------------
// Delta2 (128-value blocked delta-of-delta)

/// Exact encoded byte length of [`encode_delta2`] without allocating any buffers.
///
/// Caller ensures `vals.len() >= 3`.
pub(super) fn delta2_encoded_len(vals: &[i64]) -> usize {
    debug_assert!(vals.len() >= 3);
    let n_blocks = vals.len().div_ceil(DELTA2_BLOCK);
    let mut blocks_bytes = 0usize;
    for chunk in vals.chunks(DELTA2_BLOCK) {
        let m = chunk.len();
        blocks_bytes += match m {
            1 => 8,
            2 => 16,
            _ => {
                let mut d1 = chunk[1].wrapping_sub(chunk[0]);
                let mut max_zz = 0u64;
                for i in 2..m {
                    let d = chunk[i].wrapping_sub(chunk[i - 1]);
                    let d2 = d.wrapping_sub(d1);
                    d1 = d;
                    let zz = zigzag_encode(d2);
                    if zz > max_zz {
                        max_zz = zz;
                    }
                }
                let width = width_of(max_zz);
                17 + packed_len(m - 2, width)
            }
        };
    }
    let offsets_width = width_of(blocks_bytes as u64);
    9 + packed_len(n_blocks + 1, offsets_width) + blocks_bytes
}

/// Encodes `vals` (`vals.len() >= 3`) as `FOR_u64(n_blocks + 1) offsets | blocks`.
pub(super) fn encode_delta2(vals: &[i64]) -> Vec<u8> {
    debug_assert!(vals.len() >= 3);
    let n_blocks = vals.len().div_ceil(DELTA2_BLOCK);
    let mut offsets: Vec<u64> = Vec::with_capacity(n_blocks + 1);
    offsets.push(0);
    let mut blocks = Vec::new();
    let mut zz_buf = [0u64; DELTA2_BLOCK];

    for chunk in vals.chunks(DELTA2_BLOCK) {
        let m = chunk.len();
        blocks.extend_from_slice(&chunk[0].to_le_bytes());
        if m >= 2 {
            let mut d1 = chunk[1].wrapping_sub(chunk[0]);
            blocks.extend_from_slice(&d1.to_le_bytes());
            if m >= 3 {
                let mut max_zz = 0u64;
                for i in 2..m {
                    let d = chunk[i].wrapping_sub(chunk[i - 1]);
                    let d2 = d.wrapping_sub(d1);
                    d1 = d;
                    let zz = zigzag_encode(d2);
                    zz_buf[i - 2] = zz;
                    if zz > max_zz {
                        max_zz = zz;
                    }
                }
                let width = width_of(max_zz);
                blocks.push(width);
                pack(zz_buf[..m - 2].iter().copied(), width, &mut blocks);
            }
        }
        offsets.push(blocks.len() as u64);
    }

    let mut out = Vec::with_capacity(
        (9 + packed_len(n_blocks + 1, width_of(blocks.len() as u64)) + blocks.len()).min(1 << 20),
    );
    put_for_u64(&offsets, &mut out);
    out.extend_from_slice(&blocks);
    out
}

/// Zero-allocation `Copy` decode error for [`Encoding::Delta2`](super::Encoding::Delta2) and
/// [`Encoding::FloatXor`](super::Encoding::FloatXor) blocks (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsDecodeError {
    /// Underlying FOR block-offset decode error.
    For(super::for_pack::ForDecodeError),
    /// Block byte bounds out of range or inverted.
    BlockBoundsOutOfRange {
        /// Context label for the codec.
        what: &'static str,
        /// Zero-based block index.
        block_idx: usize,
        /// Start byte offset.
        start: u64,
        /// End byte offset.
        end: u64,
        /// Total available block byte length.
        len: usize,
    },
    /// Delta2 block byte length did not match expected length.
    Delta2LenMismatch {
        /// Observed byte length.
        actual: usize,
        /// Expected byte length.
        expected: usize,
    },
    /// Delta2 block truncated before its 17-byte header.
    Delta2HeaderTruncated,
    /// Delta2 bit width `> 64`.
    Delta2WidthInvalid(u8),
    /// Delta2 final packed byte had non-zero padding bits.
    Delta2PaddingBits,
    /// Delta2 bit width was wider than minimal for its values.
    Delta2WidthNotMinimal {
        /// Observed bit width.
        actual: u8,
        /// Minimal required bit width.
        needed: u8,
    },
    /// FloatXor bitstream truncated.
    FloatXorTruncated,
    /// Single-value FloatXor block had length other than 8 bytes.
    FloatXorSingleLenMismatch(usize),
    /// Decoded IEEE-754 float was not canonical (`-0.0` or NaN).
    FloatXorNotCanonical,
    /// FloatXor control bit reused an unset XOR window.
    FloatXorUnsetWindow,
    /// FloatXor XOR window exceeded 64 bits.
    FloatXorWindowOverflow {
        /// Leading zero count.
        lead: u8,
        /// Significant bit length.
        sig_len: u8,
    },
    /// FloatXor block byte length did not match consumed bits.
    FloatXorLenMismatch {
        /// Observed byte length.
        actual: usize,
        /// Expected byte length.
        expected: usize,
    },
    /// FloatXor final byte had non-zero padding bits.
    FloatXorPaddingBits,
}

impl From<super::for_pack::ForDecodeError> for TsDecodeError {
    #[inline]
    fn from(err: super::for_pack::ForDecodeError) -> Self {
        Self::For(err)
    }
}

impl std::fmt::Display for TsDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::For(err) => std::fmt::Display::fmt(&err, f),
            Self::BlockBoundsOutOfRange {
                what,
                block_idx,
                start,
                end,
                len,
            } => write!(
                f,
                "G7: {what} block {block_idx} bounds {start}..{end} out of {len}"
            ),
            Self::Delta2LenMismatch { actual, expected } => {
                write!(f, "G7: Delta2 block len {actual} != {expected}")
            }
            Self::Delta2HeaderTruncated => f.write_str("G7: Delta2 block header truncated"),
            Self::Delta2WidthInvalid(width) => write!(f, "G7: Delta2 block width {width} > 64"),
            Self::Delta2PaddingBits => f.write_str("G7: Delta2 padding bits"),
            Self::Delta2WidthNotMinimal { actual, needed } => {
                write!(
                    f,
                    "G7: Delta2 block width {actual} not minimal (need {needed})"
                )
            }
            Self::FloatXorTruncated => f.write_str("G7: FloatXor block truncated"),
            Self::FloatXorSingleLenMismatch(actual) => {
                write!(f, "G7: FloatXor 1-value block len {actual} != 8")
            }
            Self::FloatXorNotCanonical => f.write_str("G12: float not canonical"),
            Self::FloatXorUnsetWindow => f.write_str("G7: FloatXor reused unset window"),
            Self::FloatXorWindowOverflow { lead, sig_len } => {
                write!(
                    f,
                    "G7: FloatXor window overflow lead={lead} sig_len={sig_len}"
                )
            }
            Self::FloatXorLenMismatch { actual, expected } => {
                write!(f, "G7: FloatXor block len {actual} != expected {expected}")
            }
            Self::FloatXorPaddingBits => f.write_str("G7: FloatXor padding bits"),
        }
    }
}

impl std::error::Error for TsDecodeError {}

/// Decodes one [`Encoding::Delta2`](super::Encoding::Delta2) block of `m` (`1..=128`) values
/// from `block_bytes` into `out[..m]` (`out.len() >= m`), verifying exact block length, canonical
/// `width` (G7), and zero packed padding bits (G7).
pub(crate) fn decode_delta2_block(
    block_bytes: &[u8],
    m: usize,
    out: &mut [i64],
) -> Result<(), TsDecodeError> {
    debug_assert!((1..=DELTA2_BLOCK).contains(&m) && out.len() >= m);
    if m == 1 {
        if block_bytes.len() != 8 {
            return Err(TsDecodeError::Delta2LenMismatch {
                actual: block_bytes.len(),
                expected: 8,
            });
        }
        out[0] = i64::from_le_bytes(block_bytes[0..8].try_into().expect("8"));
        return Ok(());
    }
    if m == 2 {
        if block_bytes.len() != 16 {
            return Err(TsDecodeError::Delta2LenMismatch {
                actual: block_bytes.len(),
                expected: 16,
            });
        }
        let v0 = i64::from_le_bytes(block_bytes[0..8].try_into().expect("8"));
        let d0 = i64::from_le_bytes(block_bytes[8..16].try_into().expect("8"));
        out[0] = v0;
        out[1] = v0.wrapping_add(d0);
        return Ok(());
    }
    if block_bytes.len() < 17 {
        return Err(TsDecodeError::Delta2HeaderTruncated);
    }
    let v0 = i64::from_le_bytes(block_bytes[0..8].try_into().expect("8"));
    let mut d1 = i64::from_le_bytes(block_bytes[8..16].try_into().expect("8"));
    let width = block_bytes[16];
    if width > 64 {
        return Err(TsDecodeError::Delta2WidthInvalid(width));
    }
    let count = m - 2;
    let payload_len = packed_len(count, width);
    if block_bytes.len() != 17 + payload_len {
        return Err(TsDecodeError::Delta2LenMismatch {
            actual: block_bytes.len(),
            expected: 17 + payload_len,
        });
    }
    let payload = &block_bytes[17..];
    // G7: check unused high bits of the final packed byte are 0.
    let used_bits = count * usize::from(width);
    let rem = used_bits % 8;
    if rem != 0 && payload[payload_len - 1] >> rem != 0 {
        return Err(TsDecodeError::Delta2PaddingBits);
    }

    out[0] = v0;
    let mut cur = v0.wrapping_add(d1);
    out[1] = cur;

    let mut max_zz = 0u64;
    if width == 0 {
        for slot in &mut out[2..m] {
            cur = cur.wrapping_add(d1);
            *slot = cur;
        }
    } else {
        let mut done = 0usize;
        #[cfg(not(kani))]
        {
            let w = usize::from(width);
            if count >= FOR_BLOCK && (1..=56).contains(&w) && payload.len() >= 8 {
                let wide = (payload.len() - 8) * 8 / w + 1;
                let mut zz_chunk = [0u64; FOR_BLOCK];
                while done + FOR_BLOCK <= count && done + FOR_BLOCK <= wide {
                    unpack_block(&payload[done * w / 8..], w, &mut zz_chunk);
                    for (j, &zz) in zz_chunk.iter().enumerate() {
                        if zz > max_zz {
                            max_zz = zz;
                        }
                        let d2 = zigzag_decode(zz);
                        d1 = d1.wrapping_add(d2);
                        cur = cur.wrapping_add(d1);
                        out[2 + done + j] = cur;
                    }
                    done += FOR_BLOCK;
                }
            }
        }
        while done < count {
            let zz = crate::colblock::unpack_one(payload, width, done);
            if zz > max_zz {
                max_zz = zz;
            }
            let d2 = zigzag_decode(zz);
            d1 = d1.wrapping_add(d2);
            cur = cur.wrapping_add(d1);
            out[2 + done] = cur;
            done += 1;
        }
    }
    if width_of(max_zz) != width {
        return Err(TsDecodeError::Delta2WidthNotMinimal {
            actual: width,
            needed: width_of(max_zz),
        });
    }
    Ok(())
}

/// Resolves block `block_idx`'s byte slice inside `bytes` using `offsets`.
#[inline]
pub(super) fn block_slice<'a>(
    body: &'a [u8],
    offsets: &ForHdr,
    bytes: &std::ops::Range<usize>,
    block_idx: usize,
    what: &'static str,
) -> Result<&'a [u8], TsDecodeError> {
    let start = offsets.get(body, block_idx, what)?;
    let end = offsets.get(body, block_idx + 1, what)?;
    if start > end || end > bytes.len() as u64 {
        return Err(TsDecodeError::BlockBoundsOutOfRange {
            what,
            block_idx,
            start,
            end,
            len: bytes.len(),
        });
    }
    Ok(&body[bytes.start + start as usize..bytes.start + end as usize])
}

// ---------------------------------------------------------------------------------------------
// FloatXor (128-value blocked Gorilla/Chimp XOR bitstream)

/// MSB-first bit writer for [`encode_float_xor`].
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    cur: u8,
    used: u8,
}

impl<'a> BitWriter<'a> {
    #[inline]
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            cur: 0,
            used: 0,
        }
    }

    /// Appends the lowest `n` (`1..=64`) bits of `val`, MSB first.
    #[inline]
    fn write_bits(&mut self, val: u64, mut n: u8) {
        debug_assert!((1..=64).contains(&n));
        while n > 0 {
            let room = 8 - self.used;
            let take = n.min(room);
            let shift = n - take;
            let mask = if take == 8 { 0xFF } else { (1u8 << take) - 1 };
            let bits = ((val >> shift) as u8) & mask;
            self.cur |= bits << (room - take);
            self.used += take;
            n -= take;
            if self.used == 8 {
                self.out.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }
    }

    #[inline]
    fn finish(self) {
        if self.used > 0 {
            self.out.push(self.cur);
        }
    }
}

/// MSB-first bit reader for [`decode_float_xor_block`].
struct BitReader<'a> {
    src: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(src: &'a [u8]) -> Self {
        Self { src, bit_pos: 0 }
    }

    #[inline]
    fn read_bit(&mut self) -> Result<bool, TsDecodeError> {
        let byte_idx = self.bit_pos / 8;
        let Some(&b) = self.src.get(byte_idx) else {
            return Err(TsDecodeError::FloatXorTruncated);
        };
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Ok(((b >> shift) & 1) != 0)
    }

    /// Reads `n` (`1..=64`) bits MSB first.
    #[inline]
    fn read_bits(&mut self, mut n: u8) -> Result<u64, TsDecodeError> {
        debug_assert!((1..=64).contains(&n));
        if self.bit_pos + usize::from(n) > self.src.len() * 8 {
            return Err(TsDecodeError::FloatXorTruncated);
        }
        let mut acc = 0u64;
        while n > 0 {
            let byte_idx = self.bit_pos / 8;
            let bit_off = (self.bit_pos % 8) as u8;
            let avail = 8 - bit_off;
            let take = n.min(avail);
            let b = self.src[byte_idx];
            let mask = if take == 8 { 0xFF } else { (1u8 << take) - 1 };
            let bits = (b >> (avail - take)) & mask;
            acc = (acc << take) | u64::from(bits);
            self.bit_pos += usize::from(take);
            n -= take;
        }
        Ok(acc)
    }

    /// Verifies that every byte of `src` was consumed and trailing padding bits are 0 (G7).
    #[inline]
    fn finish(self) -> Result<(), TsDecodeError> {
        let expected_bytes = self.bit_pos.div_ceil(8);
        if expected_bytes != self.src.len() {
            return Err(TsDecodeError::FloatXorLenMismatch {
                actual: self.src.len(),
                expected: expected_bytes,
            });
        }
        let rem = self.bit_pos % 8;
        if rem != 0 {
            let pad_mask = (1u8 << (8 - rem)) - 1;
            if self.src[expected_bytes - 1] & pad_mask != 0 {
                return Err(TsDecodeError::FloatXorPaddingBits);
            }
        }
        Ok(())
    }
}

/// Exact encoded byte length of [`encode_float_xor`] without allocating any buffers.
///
/// Caller ensures `vals.len() >= 2`.
pub(super) fn float_xor_encoded_len(vals: &[F64]) -> usize {
    debug_assert!(vals.len() >= 2);
    let n_blocks = vals.len().div_ceil(FLOAT_XOR_BLOCK);
    let mut blocks_bytes = 0usize;
    for chunk in vals.chunks(FLOAT_XOR_BLOCK) {
        let mut bits = 0usize;
        let mut prev = chunk[0].get().to_bits();
        let mut prev_lead = 64u8;
        let mut prev_trail = 0u8;
        for v in &chunk[1..] {
            let cur = v.get().to_bits();
            let xor = prev ^ cur;
            if xor == 0 {
                bits += 1;
            } else {
                let lead = (xor.leading_zeros() as u8).min(31);
                let trail = xor.trailing_zeros() as u8;
                if prev_lead != 64 && lead >= prev_lead && trail >= prev_trail {
                    let sig_len = usize::from(64 - prev_lead - prev_trail);
                    bits += 2 + sig_len;
                } else {
                    let sig_len = usize::from(64 - lead - trail);
                    bits += 2 + 5 + 6 + sig_len;
                    prev_lead = lead;
                    prev_trail = trail;
                }
            }
            prev = cur;
        }
        blocks_bytes += 8 + bits.div_ceil(8);
    }
    let offsets_width = width_of(blocks_bytes as u64);
    9 + packed_len(n_blocks + 1, offsets_width) + blocks_bytes
}

/// Encodes `vals` (`vals.len() >= 2`) as `FOR_u64(n_blocks + 1) offsets | blocks`.
pub(super) fn encode_float_xor(vals: &[F64]) -> Vec<u8> {
    debug_assert!(vals.len() >= 2);
    let n_blocks = vals.len().div_ceil(FLOAT_XOR_BLOCK);
    let mut offsets: Vec<u64> = Vec::with_capacity(n_blocks + 1);
    offsets.push(0);
    let mut blocks = Vec::new();

    for chunk in vals.chunks(FLOAT_XOR_BLOCK) {
        let mut prev = chunk[0].get().to_bits();
        blocks.extend_from_slice(&prev.to_le_bytes());
        if chunk.len() >= 2 {
            let mut bw = BitWriter::new(&mut blocks);
            let mut prev_lead = 64u8;
            let mut prev_trail = 0u8;
            for v in &chunk[1..] {
                let cur = v.get().to_bits();
                let xor = prev ^ cur;
                if xor == 0 {
                    bw.write_bits(0, 1);
                } else {
                    let lead = (xor.leading_zeros() as u8).min(31);
                    let trail = xor.trailing_zeros() as u8;
                    if prev_lead != 64 && lead >= prev_lead && trail >= prev_trail {
                        let sig_len = 64 - prev_lead - prev_trail;
                        bw.write_bits(0b10, 2);
                        bw.write_bits(xor >> prev_trail, sig_len);
                    } else {
                        let sig_len = 64 - lead - trail;
                        bw.write_bits(0b11, 2);
                        bw.write_bits(u64::from(lead), 5);
                        bw.write_bits(u64::from(sig_len - 1), 6);
                        bw.write_bits(xor >> trail, sig_len);
                        prev_lead = lead;
                        prev_trail = trail;
                    }
                }
                prev = cur;
            }
            bw.finish();
        }
        offsets.push(blocks.len() as u64);
    }

    let mut out = Vec::with_capacity(
        (9 + packed_len(n_blocks + 1, width_of(blocks.len() as u64)) + blocks.len()).min(1 << 20),
    );
    put_for_u64(&offsets, &mut out);
    out.extend_from_slice(&blocks);
    out
}

/// Decodes one [`Encoding::FloatXor`](super::Encoding::FloatXor) block of `m` (`1..=128`) values
/// from `block_bytes` into `out[..m]` (`out.len() >= m`), checking every float is canonical (G12)
/// and verifying exact block byte consumption + zero trailing padding bits (G7).
pub(crate) fn decode_float_xor_block(
    block_bytes: &[u8],
    m: usize,
    out: &mut [F64],
) -> Result<(), TsDecodeError> {
    debug_assert!((1..=FLOAT_XOR_BLOCK).contains(&m) && out.len() >= m);
    if block_bytes.len() < 8 {
        return Err(TsDecodeError::FloatXorTruncated);
    }
    let v0_bits = u64::from_le_bytes(block_bytes[0..8].try_into().expect("8"));
    let v0 = F64::new(f64::from_bits(v0_bits));
    if v0.get().to_bits() != v0_bits {
        return Err(TsDecodeError::FloatXorNotCanonical);
    }
    out[0] = v0;
    if m == 1 {
        if block_bytes.len() != 8 {
            return Err(TsDecodeError::FloatXorSingleLenMismatch(block_bytes.len()));
        }
        return Ok(());
    }

    let mut br = BitReader::new(&block_bytes[8..]);
    let mut prev = v0_bits;
    let mut prev_lead = 64u8;
    let mut prev_trail = 0u8;

    for slot in &mut out[1..m] {
        let cur = if !br.read_bit()? {
            prev
        } else if !br.read_bit()? {
            if prev_lead == 64 {
                return Err(TsDecodeError::FloatXorUnsetWindow);
            }
            let sig_len = 64 - prev_lead - prev_trail;
            let sig = br.read_bits(sig_len)?;
            prev ^ (sig << prev_trail)
        } else {
            let lead = br.read_bits(5)? as u8;
            let sig_len = (br.read_bits(6)? as u8) + 1;
            if lead + sig_len > 64 {
                return Err(TsDecodeError::FloatXorWindowOverflow { lead, sig_len });
            }
            let trail = 64 - lead - sig_len;
            let sig = br.read_bits(sig_len)?;
            prev_lead = lead;
            prev_trail = trail;
            prev ^ (sig << trail)
        };
        let f = F64::new(f64::from_bits(cur));
        if f.get().to_bits() != cur {
            return Err(TsDecodeError::FloatXorNotCanonical);
        }
        *slot = f;
        prev = cur;
    }

    br.finish()?;
    Ok(())
}
