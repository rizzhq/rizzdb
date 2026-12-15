//! A piece and how pieces are built and merged.

use std::collections::BTreeMap;

use roaring::RoaringTreemap;

/// A set of 64-bit row ids.
pub type Bm = RoaringTreemap;

/// One immutable piece of the index.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Piece {
    /// Per position: value code to the rows this piece wrote with that value.
    pub positions: Vec<BTreeMap<i64, Bm>>,
    /// Every row this piece wrote.
    pub touched: Bm,
}

/// The piece of `rows`: a row id and one code per position.
pub fn piece_of_rows(positions: usize, rows: impl Iterator<Item = (u64, Vec<i64>)>) -> Piece {
    let mut piece = Piece {
        positions: vec![BTreeMap::new(); positions],
        touched: Bm::new(),
    };
    for (id, codes) in rows {
        piece.touched.insert(id);
        for (pos, code) in codes.into_iter().enumerate() {
            piece.positions[pos].entry(code).or_default().insert(id);
        }
    }
    piece
}

/// A cheap deterministic hash of a row id and a salt.
fn mix(id: u64, salt: u64) -> u64 {
    let mut x = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 29;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^ (x >> 32)
}

/// `n` pieces, oldest first, that together hold the table `rows` (a row id and its current
/// codes): the first holds every row, and each later one rewrites `share` of the rows. Only a
/// row's newest write has its current codes; an older write differs at the positions in
/// `mutable` (their code moved by one within `0..cardinality`), as after an update of that
/// column. So an answer that fails to mask a rewritten row is wrong.
pub fn build_pieces(
    rows: &[(u64, Vec<i64>)],
    positions: usize,
    n: usize,
    share: f64,
    mutable: &[(usize, i64)],
) -> Vec<Piece> {
    let threshold = (share * u64::MAX as f64) as u64;
    let writes = |k: usize, id: u64| k == 0 || mix(id, k as u64) < threshold;
    (0..n)
        .map(|k| {
            piece_of_rows(
                positions,
                rows.iter()
                    .filter(|(id, _)| writes(k, *id))
                    .map(|(id, codes)| {
                        let newest = !(k + 1..n).any(|later| writes(later, *id));
                        let mut codes = codes.clone();
                        if !newest {
                            for &(pos, cardinality) in mutable {
                                codes[pos] = (codes[pos] + 1 + (k as i64 % 2)) % cardinality;
                            }
                        }
                        (*id, codes)
                    }),
            )
        })
        .collect()
}

/// For each piece (oldest first) the rows that newer pieces rewrote; `None` for the newest.
pub fn masks(pieces: &[Piece]) -> Vec<Option<Bm>> {
    let mut newer = Bm::new();
    let mut out = vec![None; pieces.len()];
    for (i, piece) in pieces.iter().enumerate().rev() {
        if i + 1 < pieces.len() {
            out[i] = Some(newer.clone());
        }
        newer |= &piece.touched;
    }
    out
}

/// One piece equal to `pieces` (oldest first): what a segment merge writes.
pub fn merge(pieces: &[Piece]) -> Piece {
    let masks = masks(pieces);
    let positions = pieces.first().map_or(0, |p| p.positions.len());
    let mut out = Piece {
        positions: vec![BTreeMap::new(); positions],
        touched: Bm::new(),
    };
    for (piece, mask) in pieces.iter().zip(&masks) {
        out.touched |= &piece.touched;
        for (pos, values) in piece.positions.iter().enumerate() {
            for (code, bitmap) in values {
                let slot: &mut Bm = out.positions[pos].entry(*code).or_default();
                match mask {
                    Some(mask) => *slot |= bitmap - mask,
                    None => *slot |= bitmap,
                }
            }
        }
    }
    for values in &mut out.positions {
        values.retain(|_, bitmap| !bitmap.is_empty());
    }
    out
}
