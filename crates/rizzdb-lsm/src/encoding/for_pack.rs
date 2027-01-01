//! Frame-of-Reference (FOR) bitpacking, bitmaps, CRC sealing, and [`PackedU64`] key chunks.

use std::sync::Arc;

use crate::colblock::{pack, packed_len, unpack_one, width_of};

use super::{BIAS, Encoding, FOR_BLOCK};

// ---------------------------------------------------------------------------------------------
// FOR arrays

/// Zero-allocation `Copy` decode error for `ForHdr` and [`PackedU64`] (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForDecodeError {
    /// FOR header truncated (fewer than 9 bytes).
    HeaderTruncated(&'static str),
    /// Bit width outside `0..=64`.
    InvalidWidth {
        /// Context label for the FOR array.
        what: &'static str,
        /// Observed bit width.
        width: u8,
    },
    /// Packed values truncated or byte length overflowed.
    ValuesTruncated(&'static str),
    /// `base + delta` overflowed `u64`.
    BaseDeltaOverflow(&'static str),
    /// Non-zero unused high bits in the final packed byte.
    PaddingBits(&'static str),
    /// Empty FOR array has non-zero `base` or `width`.
    EmptyNotCanonical(&'static str),
    /// `base` is not the minimum element (`min delta != 0`).
    BaseNotMinimum(&'static str),
    /// Bit `width` is wider than required for `max delta`.
    WidthNotMinimal {
        /// Context label for the FOR array.
        what: &'static str,
        /// Observed non-minimal bit width.
        width: u8,
    },
    /// Chunk shorter than minimum header + 4-byte CRC (G1).
    ChunkTruncated,
    /// Chunk CRC-32C mismatch (G1).
    ChunkCrcMismatch,
    /// Key chunk encoding byte is not FOR (G6).
    NotForKeyChunk,
    /// Trailing unconsumed bytes in a key chunk (G14).
    TrailingKeyBytes,
}

impl std::fmt::Display for ForDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::HeaderTruncated(what) => write!(f, "G7: {what}: FOR header truncated"),
            Self::InvalidWidth { what, width } => write!(f, "G7: {what}: width {width}"),
            Self::ValuesTruncated(what) => write!(f, "G7: {what}: packed values truncated"),
            Self::BaseDeltaOverflow(what) => write!(f, "G7: {what}: base + delta overflows"),
            Self::PaddingBits(what) => write!(f, "G7: {what}: padding bits"),
            Self::EmptyNotCanonical(what) => write!(f, "G7: {what}: empty FOR not canonical"),
            Self::BaseNotMinimum(what) => write!(f, "G7: {what}: base is not the minimum"),
            Self::WidthNotMinimal { what, width } => {
                write!(f, "G7: {what}: width {width} not minimal")
            }
            Self::ChunkTruncated => f.write_str("G1: chunk truncated"),
            Self::ChunkCrcMismatch => f.write_str("G1: chunk CRC mismatch"),
            Self::NotForKeyChunk => f.write_str("G6: a key chunk is not FOR"),
            Self::TrailingKeyBytes => f.write_str("G14: trailing bytes in a key chunk"),
        }
    }
}

impl std::error::Error for ForDecodeError {}

/// A FOR array's header and the range of its packed bytes in a chunk.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ForHdr {
    pub(super) base: u64,
    pub(crate) width: u8,
    /// Byte offset of the packed values.
    pub(super) at: usize,
    pub(super) n: usize,
}

impl ForHdr {
    /// Parses `FOR_u64(n)` at `*at` of `b` without heap allocation (G7, structural: width ≤ 64,
    /// packed length in bounds).
    pub(crate) fn parse(
        b: &[u8],
        at: &mut usize,
        n: usize,
        what: &'static str,
    ) -> Result<Self, ForDecodeError> {
        let Some(end_head) = at.checked_add(9) else {
            return Err(ForDecodeError::HeaderTruncated(what));
        };
        let head = b
            .get(*at..end_head)
            .ok_or(ForDecodeError::HeaderTruncated(what))?;
        let base = u64::from_le_bytes(head[..8].try_into().expect("8"));
        let width = head[8];
        if width > 64 {
            return Err(ForDecodeError::InvalidWidth { what, width });
        }
        let start = end_head;
        let len = packed_len(n, width);
        let Some(end) = start.checked_add(len) else {
            return Err(ForDecodeError::ValuesTruncated(what));
        };
        if b.len() < end {
            return Err(ForDecodeError::ValuesTruncated(what));
        }
        *at = end;
        Ok(ForHdr {
            base,
            width,
            at: start,
            n,
        })
    }

    pub(super) fn packed<'a>(&self, b: &'a [u8]) -> &'a [u8] {
        &b[self.at..self.at + packed_len(self.n, self.width)]
    }

    pub(super) fn delta(&self, b: &[u8], i: usize) -> u64 {
        unpack_one(self.packed(b), self.width, i)
    }

    /// Value `i` with checked addition (G16), zero heap allocation.
    pub(crate) fn get(
        &self,
        b: &[u8],
        i: usize,
        what: &'static str,
    ) -> Result<u64, ForDecodeError> {
        self.base
            .checked_add(self.delta(b, i))
            .ok_or(ForDecodeError::BaseDeltaOverflow(what))
    }

    /// G7's full part over the whole array: base the minimum, width minimal, padding 0, no
    /// overflow.
    pub(super) fn check_full(&self, b: &[u8], what: &'static str) -> Result<(), ForDecodeError> {
        let packed = self.packed(b);
        let rem = (self.n * usize::from(self.width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err(ForDecodeError::PaddingBits(what));
        }
        if self.n == 0 {
            if self.base != 0 || self.width != 0 {
                return Err(ForDecodeError::EmptyNotCanonical(what));
            }
            return Ok(());
        }
        let (mut min, mut max) = (u64::MAX, 0);
        let w = usize::from(self.width);
        if w == 0 {
            min = 0;
            max = 0;
        } else {
            let mut i = 0;
            if (1..=56).contains(&w) && packed.len() >= 8 {
                let wide = (packed.len() - 8) * 8 / w + 1;
                let mut block = [0u64; FOR_BLOCK];
                while i + FOR_BLOCK <= self.n && i + FOR_BLOCK <= wide {
                    unpack_block(&packed[i * w / 8..], w, &mut block);
                    for d in &block {
                        min = min.min(*d);
                        max = max.max(*d);
                    }
                    i += FOR_BLOCK;
                }
            }
            while i < self.n {
                let d = unpack_one(packed, self.width, i);
                min = min.min(d);
                max = max.max(d);
                i += 1;
            }
        }
        check_for_extremes(self, min, max, what)
    }
}

/// G7 from the minimum and maximum deltas of a non-empty FOR array.
pub(super) fn check_for_extremes(
    h: &ForHdr,
    min: u64,
    max: u64,
    what: &'static str,
) -> Result<(), ForDecodeError> {
    if min != 0 {
        return Err(ForDecodeError::BaseNotMinimum(what));
    }
    if width_of(max) != h.width {
        return Err(ForDecodeError::WidthNotMinimal {
            what,
            width: h.width,
        });
    }
    if h.base.checked_add(max).is_none() {
        return Err(ForDecodeError::BaseDeltaOverflow(what));
    }
    Ok(())
}

/// Appends `FOR_u64` of `values`: the minimum as the base, the minimal width.
pub fn put_for_u64(values: &[u64], out: &mut Vec<u8>) {
    put_for_u64_with(values, |b| out.push(b));
}

pub(crate) fn put_for_u64_with(values: &[u64], mut emit: impl FnMut(u8)) {
    let base = values.iter().copied().min().unwrap_or(0);
    let max = values.iter().copied().max().unwrap_or(0);
    let width = width_of(max - base);
    let bb = base.to_le_bytes();
    emit(bb[0]);
    emit(bb[1]);
    emit(bb[2]);
    emit(bb[3]);
    emit(bb[4]);
    emit(bb[5]);
    emit(bb[6]);
    emit(bb[7]);
    emit(width);
    crate::colblock::pack_with(values.iter().map(|v| v - base), width, emit);
}

pub(super) fn for_u64_len(values: &[u64]) -> usize {
    let base = values.iter().copied().min().unwrap_or(0);
    let max = values.iter().copied().max().unwrap_or(0);
    9 + packed_len(values.len(), width_of(max - base))
}

/// Unpacks the 64 deltas of `W` bits (1 to 56) that start at the first bit of `p`, each from
/// the 8-byte window at its byte: offsets and shifts known to the compiler.
fn unpack_width<const W: usize>(p: &[u8], out: &mut [u64; FOR_BLOCK]) {
    let p = &p[..(FOR_BLOCK - 1) * W / 8 + 8];
    let mask = (1u64 << W) - 1;
    for (k, d) in out.iter_mut().enumerate() {
        let o = k * W / 8;
        let word = u64::from_le_bytes(p[o..o + 8].try_into().expect("8 bytes"));
        *d = (word >> (k * W % 8)) & mask;
    }
}

/// [`unpack_width`] of the width `w` (1 to 56).
pub(super) fn unpack_block(p: &[u8], w: usize, out: &mut [u64; FOR_BLOCK]) {
    macro_rules! widths {
        ($($w:literal)*) => {
            match w {
                $($w => unpack_width::<$w>(p, out),)*
                _ => unreachable!("a width of 1 to 56 bits: {w}"),
            }
        };
    }
    widths!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28
        29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56);
}

pub(super) fn bias(v: i64) -> u64 {
    (v as u64) ^ BIAS
}

pub(super) fn unbias(v: u64) -> i64 {
    (v ^ BIAS) as i64
}

pub(super) fn bit(b: &[u8], i: usize) -> bool {
    b[i / 8] >> (i % 8) & 1 == 1
}

pub(super) fn put_bitmap(bits: impl IntoIterator<Item = bool>, out: &mut Vec<u8>) {
    pack(bits.into_iter().map(u64::from), 1, out);
}

/// Splits the CRC off a chunk and checks it (G1).
pub(super) fn body_of(bytes: &[u8]) -> Result<&[u8], ForDecodeError> {
    if bytes.len() < 5 {
        return Err(ForDecodeError::ChunkTruncated);
    }
    let (body, crc) = bytes.split_at(bytes.len() - 4);
    if crate::sum::crc32c(body) != u32::from_le_bytes(crc.try_into().expect("4")) {
        return Err(ForDecodeError::ChunkCrcMismatch);
    }
    Ok(body)
}

/// Appends the CRC of `out[from..]`.
pub(super) fn seal(out: &mut Vec<u8>, from: usize) {
    let crc = crate::sum::crc32c(&out[from..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

// ---------------------------------------------------------------------------------------------
// Key chunks

/// A FOR-packed `u64` array read in place (the sequences and timestamps chunks of a group):
/// `1u8 (FOR) | FOR_u64(n) | crc32c u32`.
#[derive(Clone, Debug)]
pub struct PackedU64 {
    bytes: Arc<[u8]>,
    hdr: ForHdr,
}

impl PackedU64 {
    /// Appends the key chunk of `values` (the writer).
    pub fn encode(values: &[u64], out: &mut Vec<u8>) {
        let from = out.len();
        out.push(Encoding::For as u8);
        put_for_u64(values, out);
        seal(out, from);
    }

    /// The encoded length of [`PackedU64::encode`] of `values`, CRC included.
    pub fn encoded_len_of(values: &[u64]) -> usize {
        1 + for_u64_len(values) + 4
    }

    /// The structural check of a key chunk of `n` values (G1, G6, G7 widths, G14). Total on
    /// any input.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn structural(bytes: Arc<[u8]>, n: usize) -> Result<Self, ForDecodeError> {
        let body = body_of(&bytes)?;
        if body.first() != Some(&(Encoding::For as u8)) {
            return Err(ForDecodeError::NotForKeyChunk);
        }
        let mut at = 1;
        let hdr = ForHdr::parse(body, &mut at, n, "keys")?;
        if at != body.len() {
            return Err(ForDecodeError::TrailingKeyBytes);
        }
        Ok(Self { bytes, hdr })
    }

    /// [`PackedU64::structural`] plus G7's full part.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn full(bytes: Arc<[u8]>, n: usize) -> Result<Self, ForDecodeError> {
        let k = Self::structural(bytes, n)?;
        k.hdr.check_full(&k.bytes, "keys")?;
        Ok(k)
    }

    /// Values in the array.
    pub fn len(&self) -> usize {
        self.hdr.n
    }

    /// Whether it holds no value.
    pub fn is_empty(&self) -> bool {
        self.hdr.n == 0
    }

    /// The chunk's bytes, CRC included.
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Value `i` (checked addition, G16).
    ///
    /// # Errors
    ///
    /// G7 on an overflowing `base + delta`.
    ///
    /// # Panics
    ///
    /// If `i ≥ len()`.
    pub fn get(&self, i: usize) -> Result<u64, ForDecodeError> {
        assert!(i < self.hdr.n, "key index {i} of {}", self.hdr.n);
        self.hdr.get(&self.bytes, i, "keys")
    }

    /// Every value, in order (one sequential unpack; a cursor's keys). The addition is
    /// checked once for the largest delta the width admits, else per value (G16).
    ///
    /// # Errors
    ///
    /// G7 on an overflowing `base + delta`.
    pub fn to_vec(&self) -> Result<Vec<u64>, ForDecodeError> {
        let h = &self.hdr;
        let packed = h.packed(&self.bytes);
        let mask = if h.width == 64 {
            u64::MAX
        } else {
            (1u64 << h.width) - 1
        };
        let safe = h.base.checked_add(mask).is_some();
        let mut out = Vec::with_capacity(h.n.min(1 << 16));
        if h.width == 0 {
            // alloc-bounded: h.n is validated row-group row count (GroupMeta)
            out.resize(h.n, h.base);
            return Ok(out);
        }
        for i in 0..h.n {
            let d = unpack_one(packed, h.width, i);
            out.push(if safe {
                h.base + d
            } else {
                h.base
                    .checked_add(d)
                    .ok_or(ForDecodeError::BaseDeltaOverflow("keys"))?
            });
        }
        Ok(out)
    }

    /// The first index in `from..len()` whose value is `≥ v`, for a non-decreasing array:
    /// galloping from `from`, then a binary search (`len()` if none).
    ///
    /// # Errors
    ///
    /// As [`PackedU64::get`].
    pub fn gallop(&self, from: usize, v: u64) -> Result<usize, ForDecodeError> {
        let n = self.hdr.n;
        let (mut lo, mut step) = (from, 1);
        let mut hi = from;
        while hi < n && self.get(hi)? < v {
            lo = hi + 1;
            hi = from + step;
            step *= 2;
        }
        let mut hi = hi.min(n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid)? < v {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

impl ForHdr {
    pub(super) fn check_full_padding(
        &self,
        b: &[u8],
        what: &'static str,
    ) -> Result<(), ForDecodeError> {
        let packed = self.packed(b);
        let rem = (self.n * usize::from(self.width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err(ForDecodeError::PaddingBits(what));
        }
        Ok(())
    }
}
