//! Pure safe Rust LZ4 block compression and decompression for LSM row and index run blocks
//! (ADR-0014).
//!
//! Implements the standard LZ4 block format: a sequence of `(token, [lit_len_ext], literals,
//! [offset_le16, [match_len_ext]])` tuples. The last sequence omits the match portion. Every
//! read and write is bounds-checked; decompression is total on arbitrary corrupted bytes.

/// Minimum match length in standard LZ4.
const MIN_MATCH: usize = 4;

/// Standard LZ4 end-of-block literal margin so matches never reach the final 5 bytes.
const MFLIMIT: usize = 12;
const LAST_LITERALS: usize = 5;

/// Maximum backward match offset representable in LZ4's 16-bit offset field.
const MAX_DISTANCE: usize = 65_535;

/// Hash table size (4,096 entries × 4 B = 16 KiB on stack).
const HASH_LOG: u32 = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;

/// Hard upper bound on a single decompressed block (64 MiB) so corrupt lengths cannot OOM.
pub(crate) const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

#[inline]
fn load_u32(src: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(src[at..at + 4].try_into().expect("4 bytes"))
}

#[inline]
fn load_u64(src: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(src[at..at + 8].try_into().expect("8 bytes"))
}

#[inline]
fn hash4(v: u32) -> usize {
    ((v.wrapping_mul(2_654_435_761)) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn write_extra_len(mut rem: usize, out: &mut Vec<u8>) {
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
}

/// Counts matching bytes starting at `a` and `b` up to `limit`, comparing 8 bytes at a time.
#[inline]
fn match_len_fast(src: &[u8], mut a: usize, mut b: usize, b_limit: usize) -> usize {
    let b_start = b;
    while b + 8 <= b_limit {
        let diff = load_u64(src, a) ^ load_u64(src, b);
        if diff != 0 {
            return (b - b_start) + (diff.trailing_zeros() as usize / 8);
        }
        a += 8;
        b += 8;
    }
    while b < b_limit && src[a] == src[b] {
        a += 1;
        b += 1;
    }
    b - b_start
}

/// Compresses `src` into standard LZ4 block format, clearing and filling `out`.
pub fn compress_block(src: &[u8], out: &mut Vec<u8>) {
    out.clear();
    if src.is_empty() {
        return;
    }
    let n = src.len();
    out.reserve(n / 2 + 16);

    if n < MFLIMIT {
        emit_last_literals(src, out);
        return;
    }

    let mut table = [0u32; HASH_SIZE];
    let mut ip = 0usize;
    let mut anchor = 0usize;
    let mf_limit = n - MFLIMIT;
    let match_limit = n - LAST_LITERALS;

    // Seed position 0 and start searching from position 1.
    table[hash4(load_u32(src, 0))] = 0;
    ip += 1;

    while ip <= mf_limit {
        let mut step = 1usize;
        let mut search_misses = 1usize << 6;
        let cand: usize;
        loop {
            let v = load_u32(src, ip);
            let h = hash4(v);
            let prev = table[h] as usize;
            table[h] = ip as u32;
            if ip > prev && ip - prev <= MAX_DISTANCE && load_u32(src, prev) == v {
                cand = prev;
                break;
            }
            let next_ip = ip + step;
            search_misses += 1;
            step = search_misses >> 6;
            if next_ip > mf_limit {
                emit_last_literals(&src[anchor..], out);
                return;
            }
            ip = next_ip;
        }

        // Extend match backward if anchor allows.
        let mut m_ip = ip;
        let mut m_cand = cand;
        while m_ip > anchor && m_cand > 0 && src[m_ip - 1] == src[m_cand - 1] {
            m_ip -= 1;
            m_cand -= 1;
        }

        // Emit literals + match sequence.
        let lit_len = m_ip - anchor;
        let m_extra = match_len_fast(src, m_cand + MIN_MATCH, m_ip + MIN_MATCH, match_limit);
        let tok_pos = out.len();
        let lit_nibble = lit_len.min(15) as u8;
        let match_nibble = m_extra.min(15) as u8;
        out.push((lit_nibble << 4) | match_nibble);
        if lit_len >= 15 {
            write_extra_len(lit_len - 15, out);
        }
        out.extend_from_slice(&src[anchor..m_ip]);

        let offset = (m_ip - m_cand) as u16;
        out.extend_from_slice(&offset.to_le_bytes());
        if m_extra >= 15 {
            write_extra_len(m_extra - 15, out);
        }
        let _ = tok_pos;

        ip = m_ip + MIN_MATCH + m_extra;
        anchor = ip;
        if ip > mf_limit {
            break;
        }
        // Populate hash table at ip - 2 for better back-to-back match density.
        table[hash4(load_u32(src, ip - 2))] = (ip - 2) as u32;
    }

    if anchor < n {
        emit_last_literals(&src[anchor..], out);
    }
}

fn emit_last_literals(lits: &[u8], out: &mut Vec<u8>) {
    let lit_len = lits.len();
    let lit_nibble = lit_len.min(15) as u8;
    out.push(lit_nibble << 4);
    if lit_len >= 15 {
        write_extra_len(lit_len - 15, out);
    }
    out.extend_from_slice(lits);
}

/// Typed zero-allocation decode error returned by [`decompress_block`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lz4DecodeError {
    /// Expected uncompressed length exceeds `MAX_DECOMPRESSED_BYTES`.
    UncompressedLenExceedsCap {
        /// Requested uncompressed byte count.
        len: usize,
    },
    /// Non-empty compressed input when `uncompressed_len == 0`.
    TrailingBytesOnEmptyOutput,
    /// Multi-byte length extension ended before a `< 255` terminator byte.
    TruncatedLength,
    /// Multi-byte length extension overflowed `usize`.
    LengthOverflow,
    /// Literal range end overflowed `usize`.
    LiteralOverflow,
    /// Input ended before all literal bytes could be read.
    LiteralTruncated,
    /// Literal bytes exceed `uncompressed_len`.
    LiteralExceedsOutput,
    /// Input ended before the 2-byte match offset.
    OffsetTruncated,
    /// Match offset is 0 or exceeds bytes already produced.
    InvalidOffset {
        /// Decoded backward offset.
        offset: usize,
        /// Bytes produced so far.
        produced: usize,
    },
    /// Match copy would exceed `uncompressed_len`.
    MatchExceedsOutput,
    /// Decompressed byte count did not match `uncompressed_len`.
    OutputLengthMismatch {
        /// Bytes produced.
        produced: usize,
        /// Expected byte count.
        expected: usize,
    },
}

impl std::fmt::Display for Lz4DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::UncompressedLenExceedsCap { len } => {
                write!(f, "lz4 uncompressed len {len} exceeds cap")
            }
            Self::TrailingBytesOnEmptyOutput => f.write_str("lz4 trailing bytes on empty output"),
            Self::TruncatedLength => f.write_str("lz4 truncated length"),
            Self::LengthOverflow => f.write_str("lz4 length overflow"),
            Self::LiteralOverflow => f.write_str("lz4 literal overflow"),
            Self::LiteralTruncated => f.write_str("lz4 literal truncated"),
            Self::LiteralExceedsOutput => f.write_str("lz4 literal exceeds uncompressed length"),
            Self::OffsetTruncated => f.write_str("lz4 offset truncated"),
            Self::InvalidOffset { offset, produced } => {
                write!(f, "lz4 invalid offset {offset} at out {produced}")
            }
            Self::MatchExceedsOutput => f.write_str("lz4 match exceeds uncompressed length"),
            Self::OutputLengthMismatch { produced, expected } => {
                write!(f, "lz4 produced {produced} bytes, expected {expected}")
            }
        }
    }
}

impl std::error::Error for Lz4DecodeError {}

#[inline]
fn read_extra_len(src: &[u8], pos: &mut usize, base: usize) -> Result<usize, Lz4DecodeError> {
    let mut total = base;
    loop {
        let Some(&b) = src.get(*pos) else {
            return Err(Lz4DecodeError::TruncatedLength);
        };
        *pos += 1;
        total = total
            .checked_add(usize::from(b))
            .ok_or(Lz4DecodeError::LengthOverflow)?;
        if b != 255 {
            return Ok(total);
        }
    }
}

/// Decompresses an LZ4 block `src` of expected `uncompressed_len` bytes into `out` (clearing
/// `out` first). Total on arbitrary corrupted bytes.
///
/// # Errors
///
/// Returns [`Lz4DecodeError`] if the input is truncated, contains invalid offsets, overflows
/// `uncompressed_len`, or does not produce exactly `uncompressed_len` bytes.
pub fn decompress_block(
    src: &[u8],
    uncompressed_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), Lz4DecodeError> {
    if uncompressed_len > MAX_DECOMPRESSED_BYTES {
        return Err(Lz4DecodeError::UncompressedLenExceedsCap {
            len: uncompressed_len,
        });
    }
    out.clear();
    if uncompressed_len == 0 {
        return if src.is_empty() {
            Ok(())
        } else {
            Err(Lz4DecodeError::TrailingBytesOnEmptyOutput)
        };
    }
    out.resize(uncompressed_len.min(MAX_DECOMPRESSED_BYTES), 0);
    if let Err(err) = decompress_block_into(src, out) {
        out.clear();
        return Err(err);
    }
    Ok(())
}

/// Zero-allocation core of [`decompress_block`]: decompresses `src` into fixed output slice `out`
/// (`out.len()` is the exact expected uncompressed length). Total on arbitrary corrupted bytes.
pub(crate) fn decompress_block_into(src: &[u8], out: &mut [u8]) -> Result<(), Lz4DecodeError> {
    let uncompressed_len = out.len();
    if uncompressed_len == 0 {
        return if src.is_empty() {
            Ok(())
        } else {
            Err(Lz4DecodeError::TrailingBytesOnEmptyOutput)
        };
    }
    let mut pos = 0usize;
    let mut dst = 0usize;
    let n = src.len();
    while pos < n {
        if !decompress_one_sequence(src, &mut pos, out, &mut dst)? {
            break;
        }
    }
    if dst != uncompressed_len {
        return Err(Lz4DecodeError::OutputLengthMismatch {
            produced: dst,
            expected: uncompressed_len,
        });
    }
    Ok(())
}

/// Decodes one LZ4 sequence (token, literals, optional match) from `src[*pos..]` into
/// `out[*dst..]`. Returns `Ok(false)` when input ended cleanly after literals, `Ok(true)` if more
/// sequences may follow.
pub(crate) fn decompress_one_sequence(
    src: &[u8],
    pos: &mut usize,
    out: &mut [u8],
    dst: &mut usize,
) -> Result<bool, Lz4DecodeError> {
    let n = src.len();
    let uncompressed_len = out.len();
    let token = src[*pos];
    *pos += 1;

    let mut lit_len = usize::from(token >> 4);
    if lit_len == 15 {
        lit_len = read_extra_len(src, pos, 15)?;
    }
    let lit_end = pos
        .checked_add(lit_len)
        .ok_or(Lz4DecodeError::LiteralOverflow)?;
    if lit_end > n {
        return Err(Lz4DecodeError::LiteralTruncated);
    }
    if lit_len > uncompressed_len - *dst {
        return Err(Lz4DecodeError::LiteralExceedsOutput);
    }
    copy_slice(&mut out[*dst..*dst + lit_len], &src[*pos..lit_end]);
    *dst += lit_len;
    *pos = lit_end;

    if *pos == n {
        return Ok(false);
    }
    if *pos + 2 > n {
        return Err(Lz4DecodeError::OffsetTruncated);
    }
    let offset = usize::from(u16::from_le_bytes([src[*pos], src[*pos + 1]]));
    *pos += 2;
    if offset == 0 || offset > *dst {
        return Err(Lz4DecodeError::InvalidOffset {
            offset,
            produced: *dst,
        });
    }

    let mut match_len = usize::from(token & 0x0F) + MIN_MATCH;
    if (token & 0x0F) == 15 {
        match_len = read_extra_len(src, pos, match_len)?;
    }
    if match_len > uncompressed_len - *dst {
        return Err(Lz4DecodeError::MatchExceedsOutput);
    }

    #[cfg(kani)]
    {
        assert!(match_len <= 8);
        let d = *dst;
        if match_len > 0 {
            out[d] = out[d - offset];
        }
        if match_len > 1 {
            out[d + 1] = out[d + 1 - offset];
        }
        if match_len > 2 {
            out[d + 2] = out[d + 2 - offset];
        }
        if match_len > 3 {
            out[d + 3] = out[d + 3 - offset];
        }
        if match_len > 4 {
            out[d + 4] = out[d + 4 - offset];
        }
        if match_len > 5 {
            out[d + 5] = out[d + 5 - offset];
        }
        if match_len > 6 {
            out[d + 6] = out[d + 6 - offset];
        }
        if match_len > 7 {
            out[d + 7] = out[d + 7 - offset];
        }
        *dst = d + match_len;
    }
    #[cfg(not(kani))]
    {
        let match_start = *dst - offset;
        if offset >= match_len {
            out.copy_within(match_start..match_start + match_len, *dst);
            *dst += match_len;
        } else {
            // Overlapping RLE-style copy (e.g. offset == 1 repeating one byte).
            let mut rem = match_len;
            let mut cur_offset = offset;
            while rem > 0 {
                let take = rem.min(cur_offset);
                let start = *dst - cur_offset;
                out.copy_within(start..start + take, *dst);
                *dst += take;
                rem -= take;
                cur_offset += take;
            }
        }
    }
    Ok(true)
}

#[inline]
fn copy_slice(dst: &mut [u8], src: &[u8]) {
    #[cfg(kani)]
    {
        assert!(src.len() <= 5);
        if !src.is_empty() {
            dst[0] = src[0];
        }
        if src.len() > 1 {
            dst[1] = src[1];
        }
        if src.len() > 2 {
            dst[2] = src[2];
        }
        if src.len() > 3 {
            dst[3] = src[3];
        }
        if src.len() > 4 {
            dst[4] = src[4];
        }
    }
    #[cfg(not(kani))]
    {
        dst.copy_from_slice(src);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn repetitive_and_json_blocks_compress_strongly_and_round_trip() {
        let mut raw = Vec::new();
        for i in 0..120 {
            raw.extend_from_slice(
                format!(
                    r#"{{"event":"checkout","region":"eu-central","sku":"SKU-{:05}","detail":"item_{:04}","note":"standard fulfillment payload"}}"#,
                    i % 50,
                    i % 20
                )
                .as_bytes(),
            );
        }
        let mut comp = Vec::new();
        compress_block(&raw, &mut comp);
        let ratio = raw.len() as f64 / comp.len() as f64;
        assert!(
            ratio > 4.0,
            "expected > 4x LZ4 ratio on structured JSON block, got {ratio:.2}x"
        );
        let mut dec = Vec::new();
        decompress_block(&comp, raw.len(), &mut dec).unwrap();
        assert_eq!(dec, raw);

        // RLE-style single-byte repeat (exercises overlapping offset=1 copy).
        let zeros = vec![0xABu8; 8192];
        compress_block(&zeros, &mut comp);
        assert!(comp.len() < 80, "expected tiny RLE LZ4, got {}", comp.len());
        decompress_block(&comp, zeros.len(), &mut dec).unwrap();
        assert_eq!(dec, zeros);
    }

    #[test]
    fn corrupt_lz4_inputs_never_panic() {
        let mut out = Vec::new();
        assert!(decompress_block(&[0xF0], 100, &mut out).is_err());
        assert!(decompress_block(&[0x00, 0x00, 0x00], 10, &mut out).is_err());
        assert!(decompress_block(&[0x10, b'a', 0x05, 0x00], 10, &mut out).is_err());
        assert!(decompress_block(&[0x1F, b'a', 0x01, 0x00, 0xFF], 100, &mut out).is_err());
        assert!(decompress_block(&[], MAX_DECOMPRESSED_BYTES + 1, &mut out).is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]

        #[test]
        fn arbitrary_bytes_round_trip(input in prop::collection::vec(any::<u8>(), 0..4096)) {
            let mut comp = Vec::new();
            compress_block(&input, &mut comp);
            let mut dec = Vec::new();
            decompress_block(&comp, input.len(), &mut dec).unwrap();
            prop_assert_eq!(dec, input);
        }

        #[test]
        fn corrupt_random_bytes_are_total(
            junk in prop::collection::vec(any::<u8>(), 0..256),
            expected in 0usize..1024,
        ) {
            let mut out = Vec::new();
            let _ = decompress_block(&junk, expected, &mut out);
        }
    }
}
