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

#[inline]
fn read_extra_len(src: &[u8], pos: &mut usize, base: usize) -> Result<usize, String> {
    let mut total = base;
    loop {
        let Some(&b) = src.get(*pos) else {
            return Err("lz4 truncated length".to_owned());
        };
        *pos += 1;
        total = total
            .checked_add(usize::from(b))
            .ok_or_else(|| "lz4 length overflow".to_owned())?;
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
/// Returns an error string if the input is truncated, contains invalid offsets, overflows
/// `uncompressed_len`, or does not produce exactly `uncompressed_len` bytes.
pub fn decompress_block(
    src: &[u8],
    uncompressed_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if uncompressed_len > MAX_DECOMPRESSED_BYTES {
        return Err(format!(
            "lz4 uncompressed len {uncompressed_len} exceeds cap"
        ));
    }
    out.clear();
    if uncompressed_len == 0 {
        return if src.is_empty() {
            Ok(())
        } else {
            Err("lz4 trailing bytes on empty output".to_owned())
        };
    }
    if out.capacity() < uncompressed_len {
        out.reserve((uncompressed_len - out.len()).min(MAX_DECOMPRESSED_BYTES));
    }
    let mut pos = 0usize;
    let n = src.len();
    while pos < n {
        let token = src[pos];
        pos += 1;

        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            lit_len = read_extra_len(src, &mut pos, 15)?;
        }
        let lit_end = pos
            .checked_add(lit_len)
            .ok_or_else(|| "lz4 literal overflow".to_owned())?;
        if lit_end > n {
            return Err("lz4 literal truncated".to_owned());
        }
        if out.len() + lit_len > uncompressed_len {
            return Err("lz4 literal exceeds uncompressed length".to_owned());
        }
        out.extend_from_slice(&src[pos..lit_end]);
        pos = lit_end;

        if pos == n {
            break;
        }
        if pos + 2 > n {
            return Err("lz4 offset truncated".to_owned());
        }
        let offset = usize::from(u16::from_le_bytes([src[pos], src[pos + 1]]));
        pos += 2;
        if offset == 0 || offset > out.len() {
            return Err(format!("lz4 invalid offset {offset} at out {}", out.len()));
        }

        let mut match_len = usize::from(token & 0x0F) + MIN_MATCH;
        if (token & 0x0F) == 15 {
            match_len = read_extra_len(src, &mut pos, match_len)?;
        }
        if out.len() + match_len > uncompressed_len {
            return Err("lz4 match exceeds uncompressed length".to_owned());
        }

        let match_start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(match_start..match_start + match_len);
        } else {
            // Overlapping RLE-style copy (e.g. offset == 1 repeating one byte).
            let mut rem = match_len;
            let mut cur_offset = offset;
            while rem > 0 {
                let take = rem.min(cur_offset);
                let start = out.len() - cur_offset;
                out.extend_from_within(start..start + take);
                rem -= take;
                cur_offset += take;
            }
        }
    }
    if out.len() != uncompressed_len {
        return Err(format!(
            "lz4 produced {} bytes, expected {uncompressed_len}",
            out.len()
        ));
    }
    Ok(())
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
