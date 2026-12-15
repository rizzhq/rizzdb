//! Facet counts and candidate rows over a [`Store`].

use std::collections::BTreeMap;

use crate::piece::Bm;
use crate::store::Store;

/// A facet query: rows under every filter and every selection, and per counted position the
/// rows per value under the filters and every selection but that position's own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetQuery {
    /// `position = code`, all of them.
    pub filters: Vec<(usize, i64)>,
    /// `position IN codes`, all of them.
    pub selections: Vec<(usize, Vec<i64>)>,
    /// The counted positions.
    pub counts: Vec<usize>,
}

/// A facet query's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetAnswer {
    /// Rows under the filters and every selection.
    pub matched: u64,
    /// Per counted position: `(code, rows)` in code order, no zeros.
    pub counts: Vec<Vec<(i64, u64)>>,
}

/// What a facet query needs from an index.
pub trait Index {
    /// The current rows with one of `codes` at `pos`.
    fn rows_with(&self, pos: usize, codes: &[i64]) -> Bm;
    /// Rows per value of `pos` among `context` (`None`: all rows), in code order, no zeros.
    fn count_position(&self, pos: usize, context: Option<&Bm>) -> Vec<(i64, u64)>;
    /// Every current row.
    fn rows(&self) -> Bm;
}

impl<S: Store> Index for S {
    fn rows_with(&self, pos: usize, codes: &[i64]) -> Bm {
        rows_with(self, pos, codes)
    }
    fn count_position(&self, pos: usize, context: Option<&Bm>) -> Vec<(i64, u64)> {
        count_position(self, pos, context)
    }
    fn rows(&self) -> Bm {
        // Each row is in its newest piece's touched set.
        let mut all = Bm::new();
        for piece in 0..self.pieces() {
            all |= &*self.touched(piece);
        }
        all
    }
}

/// The current rows with one of `codes` at `pos`.
fn rows_with(store: &impl Store, pos: usize, codes: &[i64]) -> Bm {
    let mut out = Bm::new();
    for piece in 0..store.pieces() {
        for code in codes {
            if let Some(bitmap) = store.bitmap(piece, pos, *code) {
                match store.mask(piece) {
                    Some(mask) => out |= &*bitmap - mask,
                    None => out |= &*bitmap,
                }
            }
        }
    }
    out
}

fn and_all(mut sets: Vec<Bm>) -> Option<Bm> {
    // Smallest first, so every intersection is as small as it can be.
    sets.sort_by_key(Bm::len);
    let mut it = sets.into_iter();
    let mut out = it.next()?;
    for set in it {
        out &= set;
    }
    Some(out)
}

/// The rows under `filters` and `selections`: the candidates of a filtered scan.
pub fn candidates(
    store: &impl Index,
    filters: &[(usize, i64)],
    selections: &[(usize, Vec<i64>)],
) -> Bm {
    let mut sets: Vec<Bm> = filters
        .iter()
        .map(|(pos, code)| store.rows_with(*pos, &[*code]))
        .collect();
    sets.extend(
        selections
            .iter()
            .map(|(pos, codes)| store.rows_with(*pos, codes)),
    );
    // No condition: every row.
    and_all(sets).unwrap_or_else(|| store.rows())
}

/// Rows per value of `pos` among `context` (`None`: all rows).
fn count_position(store: &impl Store, pos: usize, context: Option<&Bm>) -> Vec<(i64, u64)> {
    let mut counts: BTreeMap<i64, u64> = BTreeMap::new();
    for piece in 0..store.pieces() {
        // The context's rows whose newest write is in this piece or an older one.
        let mask = store.mask(piece);
        let narrowed = match (context, mask) {
            (Some(context), Some(mask)) => Some(context - mask),
            _ => None,
        };
        let visible = narrowed.as_ref().or(context);
        for code in store.codes(piece, pos) {
            let bitmap = store
                .bitmap(piece, pos, *code)
                .expect("a listed code has a bitmap");
            let n = match (visible, mask) {
                (Some(visible), _) => visible.intersection_len(&bitmap),
                (None, Some(mask)) => bitmap.len() - bitmap.intersection_len(mask),
                (None, None) => bitmap.len(),
            };
            if n > 0 {
                *counts.entry(*code).or_default() += n;
            }
        }
    }
    counts.into_iter().collect()
}

/// Answers a facet query.
pub fn facets(store: &impl Index, q: &FacetQuery) -> FacetAnswer {
    let filters: Vec<Bm> = q
        .filters
        .iter()
        .map(|(pos, code)| store.rows_with(*pos, &[*code]))
        .collect();
    let base = and_all(filters);
    let selections: Vec<(usize, Bm)> = q
        .selections
        .iter()
        .map(|(pos, codes)| (*pos, store.rows_with(*pos, codes)))
        .collect();
    let under = |skip: Option<usize>| -> Option<Bm> {
        let mut sets: Vec<Bm> = base.iter().cloned().collect();
        sets.extend(
            selections
                .iter()
                .filter(|(pos, _)| Some(*pos) != skip)
                .map(|(_, s)| s.clone()),
        );
        and_all(sets)
    };
    let all = under(None);
    let matched = match &all {
        Some(rows) => rows.len(),
        None => store.rows().len(),
    };
    let counts = q
        .counts
        .iter()
        .map(|pos| {
            if selections.iter().any(|(p, _)| p == pos) {
                store.count_position(*pos, under(Some(*pos)).as_ref())
            } else {
                store.count_position(*pos, all.as_ref())
            }
        })
        .collect();
    FacetAnswer { matched, counts }
}
