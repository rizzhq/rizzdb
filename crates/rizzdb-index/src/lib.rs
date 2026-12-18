//! Secondary indexes of RizzDB, below the engine (`rizzdb-txn`; ADR-0041, ADR-0083):
//!
//! - persistent maps and Roaring bitmaps ([`pmap`], [`pbitmap`]);
//! - manifest-registered immutable `.seg` derived index segments ([`segment`]: bitmap/facet,
//!   JSON path bitmap, and 64-bit full-text indexes, sharing the engine's `BlockCache` via
//!   [`segment::cache::SegmentCache`]);
//! - shared full-text tokenization, Damerau-Levenshtein automaton, and pre-tokenized document
//!   deltas ([`fts`]);
//! - facet request types and validated plans ([`facets`]) and the row-source contract ([`source`]);
//! - ordered-index key encoding, bookkeeping, and deltas ([`ordered`]);
//! - representation identifiers, lifecycle states, and run-wide counters ([`rep`]).
//!
//! It names no engine type and does not depend on `rizzdb-lsm`; only `rizzdb-txn` depends on it
//! (`cargo xtask check-disallowed`).

/// The 32-bit Roaring bitmap type, re-exported for crates above.
pub use roaring::RoaringBitmap;

pub mod facets;
pub mod fts;
pub mod ordered;
pub mod pbitmap;
pub mod pmap;
pub mod rep;
pub mod segment;
pub mod source;

/// Strictly validates portable Roaring format bytes before delegating to
/// [`RoaringBitmap::deserialize_from`].
///
/// `roaring 0.10.12` checks neither that container keys are strictly ascending/unique nor that
/// run containers have `n_runs > 0`; malformed bitmaps passing `deserialize_from` can later panic
/// in `serialize_into` or range/iteration helpers. This validator rejects empty run containers,
/// overlapping/out-of-range runs, unsorted/duplicate container keys, mismatched offsets, and
/// trailing bytes.
pub(crate) fn validate_and_deserialize_roaring(
    bytes: &[u8],
) -> std::result::Result<RoaringBitmap, &'static str> {
    const SERIAL_COOKIE_NO_RUN: u32 = 12_346;
    const SERIAL_COOKIE_RUN: u32 = 12_347;
    const NO_OFFSET_THRESHOLD: usize = 4;
    const ARRAY_MAX_CARD: usize = 4_096;
    const BITMAP_BYTES: usize = 8_192;

    if bytes.len() < 4 {
        return Err("truncated roaring header");
    }
    let cookie = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let (size, has_runs, has_offsets, mut pos) = if cookie == SERIAL_COOKIE_NO_RUN {
        if bytes.len() < 8 {
            return Err("truncated roaring size");
        }
        let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if size == 0 {
            if bytes.len() != 8 {
                return Err("trailing bytes in empty roaring bitmap");
            }
            return Ok(RoaringBitmap::new());
        }
        (size, false, true, 8usize)
    } else if (cookie & 0xFFFF) == SERIAL_COOKIE_RUN {
        let size = ((cookie >> 16) + 1) as usize;
        (size, true, size >= NO_OFFSET_THRESHOLD, 4usize)
    } else {
        return Err("invalid roaring cookie");
    };

    if size > 65_536 {
        return Err("too many roaring containers");
    }

    let run_bits = if has_runs {
        let n = size.div_ceil(8);
        let end = pos.checked_add(n).ok_or("roaring run bitmap overflow")?;
        if end > bytes.len() {
            return Err("truncated roaring run bitmap");
        }
        let slice = &bytes[pos..end];
        pos = end;
        Some(slice)
    } else {
        None
    };

    let desc_bytes = size.checked_mul(4).ok_or("roaring descriptor overflow")?;
    let desc_end = pos
        .checked_add(desc_bytes)
        .ok_or("roaring descriptor overflow")?;
    if desc_end > bytes.len() {
        return Err("truncated roaring descriptors");
    }
    let desc = &bytes[pos..desc_end];
    pos = desc_end;

    let mut prev_key = 0u16;
    for i in 0..size {
        let key = u16::from_le_bytes([desc[i * 4], desc[i * 4 + 1]]);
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
        if off_end > bytes.len() {
            return Err("truncated roaring offset table");
        }
        let slice = &bytes[pos..off_end];
        pos = off_end;
        Some(slice)
    } else {
        None
    };

    for i in 0..size {
        if let Some(offs) = offsets {
            let declared = u32::from_le_bytes([
                offs[i * 4],
                offs[i * 4 + 1],
                offs[i * 4 + 2],
                offs[i * 4 + 3],
            ]) as usize;
            if declared != pos {
                return Err("roaring container offset mismatch");
            }
        }
        let card = usize::from(u16::from_le_bytes([desc[i * 4 + 2], desc[i * 4 + 3]])) + 1;
        let is_run = run_bits.is_some_and(|rb| (rb[i / 8] & (1 << (i % 8))) != 0);
        if is_run {
            let hdr_end = pos.checked_add(2).ok_or("roaring run header overflow")?;
            if hdr_end > bytes.len() {
                return Err("truncated roaring run count");
            }
            let n_runs = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            pos = hdr_end;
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
                let start = u32::from(u16::from_le_bytes([bytes[pos], bytes[pos + 1]]));
                let run_len = u32::from(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]));
                pos += 4;
                if r > 0 && start <= prev_end {
                    return Err("overlapping or unsorted roaring runs");
                }
                let end = start + run_len;
                if end > 65_535 {
                    return Err("roaring run exceeds 65535");
                }
                prev_end = end;
                total_card += (run_len + 1) as usize;
            }
            if total_card != card {
                return Err("roaring run container cardinality mismatch");
            }
        } else if card <= ARRAY_MAX_CARD {
            let payload_len = card * 2;
            let end = pos
                .checked_add(payload_len)
                .ok_or("roaring array container overflow")?;
            if end > bytes.len() {
                return Err("truncated roaring array container");
            }
            pos = end;
        } else {
            let end = pos
                .checked_add(BITMAP_BYTES)
                .ok_or("roaring bitmap container overflow")?;
            if end > bytes.len() {
                return Err("truncated roaring bitmap container");
            }
            pos = end;
        }
    }

    if pos != bytes.len() {
        return Err("trailing bytes in roaring bitmap");
    }

    RoaringBitmap::deserialize_from(bytes).map_err(|_| "corrupt roaring bitmap")
}
