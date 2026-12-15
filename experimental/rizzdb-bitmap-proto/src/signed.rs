//! A base piece and deltas that name what they remove.
//!
//! A delta holds, per position and value code, the rows that gained the value (`add`) and the
//! rows that lost it (`del`). The writer knows the lost value from the row's old image, so a
//! row whose value did not change appears in neither. Reading a delta then costs in proportion
//! to its content, and the base is read unmasked.

use std::collections::{BTreeMap, HashMap};

use crate::eval::Index;
use crate::piece::{Bm, Piece};

/// One delta: per position, value code to the rows that gained and that lost the value.
#[derive(Clone, Debug, Default)]
pub struct Delta {
    add: Vec<HashMap<i64, Bm>>,
    del: Vec<HashMap<i64, Bm>>,
}

/// A base piece with signed deltas, oldest first.
#[derive(Clone, Debug, Default)]
pub struct Signed {
    codes: Vec<Vec<i64>>,
    base: Vec<HashMap<i64, Bm>>,
    rows: Bm,
    deltas: Vec<Delta>,
}

impl Signed {
    /// The signed form of `pieces` (oldest first; the first holds every row).
    pub fn new(pieces: &[Piece]) -> Self {
        let Some((first, later)) = pieces.split_first() else {
            return Self::default();
        };
        let mut state: Vec<BTreeMap<i64, Bm>> = first.positions.clone();
        let mut deltas = Vec::new();
        for piece in later {
            let mut delta = Delta::default();
            for (pos, values) in state.iter_mut().enumerate() {
                let (mut add, mut del) = (HashMap::new(), HashMap::new());
                for (code, rows) in values.iter_mut() {
                    let lost = &*rows & &piece.touched;
                    if !lost.is_empty() {
                        *rows -= &lost;
                        del.insert(*code, lost);
                    }
                }
                for (code, gained) in &piece.positions[pos] {
                    *values.entry(*code).or_default() |= gained;
                    let mut gained = gained.clone();
                    if let Some(lost) = del.get_mut(code) {
                        // Rows that kept the value are no change.
                        let kept = &gained & &*lost;
                        gained -= &kept;
                        *lost -= &kept;
                    }
                    if !gained.is_empty() {
                        add.insert(*code, gained);
                    }
                }
                del.retain(|_, rows| !rows.is_empty());
                delta.add.push(add);
                delta.del.push(del);
            }
            deltas.push(delta);
        }
        Self {
            codes: state.iter().map(|v| v.keys().copied().collect()).collect(),
            base: first
                .positions
                .iter()
                .map(|v| v.iter().map(|(c, b)| (*c, b.clone())).collect())
                .collect(),
            rows: first.touched.clone(),
            deltas,
        }
    }

    /// Rows named by the deltas, with repeats: the size of what a reader adds to the base.
    pub fn delta_rows(&self) -> u64 {
        let len = |maps: &[HashMap<i64, Bm>]| -> u64 {
            maps.iter().flat_map(HashMap::values).map(Bm::len).sum()
        };
        self.deltas.iter().map(|d| len(&d.add) + len(&d.del)).sum()
    }
}

impl Index for Signed {
    fn rows_with(&self, pos: usize, codes: &[i64]) -> Bm {
        let mut out = Bm::new();
        for code in codes {
            let Some(first) = self
                .base
                .get(pos)
                .and_then(|v| v.get(code))
                .map(|b| (b, 0))
                .or_else(|| {
                    // A value no base row has: start at the first delta that adds it.
                    self.deltas
                        .iter()
                        .enumerate()
                        .find_map(|(i, d)| d.add[pos].get(code).map(|b| (b, i + 1)))
                })
            else {
                continue;
            };
            let (start, from) = first;
            if self.deltas[from..]
                .iter()
                .all(|d| !d.add[pos].contains_key(code) && !d.del[pos].contains_key(code))
            {
                out |= start;
                continue;
            }
            let mut rows = start.clone();
            for delta in &self.deltas[from..] {
                if let Some(lost) = delta.del[pos].get(code) {
                    rows -= lost;
                }
                if let Some(gained) = delta.add[pos].get(code) {
                    rows |= gained;
                }
            }
            out |= rows;
        }
        out
    }

    fn count_position(&self, pos: usize, context: Option<&Bm>) -> Vec<(i64, u64)> {
        let size = |rows: &Bm| context.map_or(rows.len(), |c| c.intersection_len(rows));
        self.codes[pos]
            .iter()
            .filter_map(|code| {
                let mut n = self.base[pos].get(code).map_or(0, size);
                for delta in &self.deltas {
                    // Every row a delta removes had the value, so the count never dips below 0.
                    n += delta.add[pos].get(code).map_or(0, size);
                    n -= delta.del[pos].get(code).map_or(0, size);
                }
                (n > 0).then_some((*code, n))
            })
            .collect()
    }

    fn rows(&self) -> Bm {
        self.rows.clone()
    }
}
