//! Test support: the writers' images and rule checks, exact roots, and the
//! crash loop's comparison with a fresh build.

#[cfg(feature = "testing")]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "testing")]
use nexdb_core::{IndexId, Timestamp, Value};

use crate::EngineInner;
#[cfg(feature = "testing")]
use crate::handover::SyncBuild;
#[cfg(feature = "testing")]
use crate::repr::RepId;

#[cfg(feature = "testing")]
use super::IndexRoot;
use super::IndexWriter;
#[cfg(feature = "testing")]
use super::{IndexBuild, insert_bit, position_mut};

/// A writer's state by value, comparable across writers whose codes differ (tests, and the
/// crash loop's loaded-equals-fresh-build check, Phase 24b item 6).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(feature = "testing")]
pub struct WriterImage {
    /// Value → row sequences with its bit.
    pub bitmaps: BTreeMap<Value, Vec<u64>>,
    /// D.
    pub dirty: Vec<u64>,
    /// Per row of D, the values of its dirty codes.
    pub dirty_values: BTreeMap<u64, BTreeSet<Value>>,
    /// Rows with a known latest value.
    pub latest: BTreeMap<u64, Value>,
    /// Rows whose latest value is unresolved.
    pub unknown: Vec<u64>,
    /// The root's `lower` and `rows`.
    pub lower: Timestamp,
    /// The root's row count.
    pub rows: u64,
}

#[cfg(all(feature = "testing", not(loom)))]
#[cfg_attr(not(test), allow(dead_code))] // tests
impl IndexWriter {
    /// The writer's state by value at position 0, for rows below `upto`.
    pub fn image(&self, upto: u64) -> WriterImage {
        self.image_at(0, upto)
    }
}

impl IndexWriter {
    /// The writer's state by value at position `p` (Phase 24b), for rows below `upto`.
    #[cfg(feature = "testing")]
    pub fn image_at(&self, p: usize, upto: u64) -> WriterImage {
        let (root, position) = (self.root(), &self.positions()[p]);
        WriterImage {
            bitmaps: root
                .position(p)
                .bitmaps
                .iter()
                .map(|(v, b)| (v.clone(), b.iter().collect()))
                .collect(),
            dirty: root.positions[p].dirty.iter().collect(),
            dirty_values: position
                .dirty_values()
                .iter()
                .map(|(seq, codes)| {
                    let values = codes.iter().map(|c| position.codes().value(*c).clone());
                    (*seq, values.collect())
                })
                .collect(),
            latest: (0..upto)
                .filter_map(|seq| {
                    Some((
                        seq,
                        position.codes().value(position.latest().get(seq)?).clone(),
                    ))
                })
                .collect(),
            unknown: (0..upto)
                .filter(|s| position.latest().is_unknown(*s))
                .collect(),
            lower: root.lower,
            rows: root.rows,
        }
    }
}

#[cfg(all(feature = "testing", not(loom)))]
#[cfg_attr(not(test), allow(dead_code))] // tests
impl IndexWriter {
    /// The writer's row rules (`debug_check_row`, the full form) for every row below `upto`,
    /// plus: D = `dirty_values`' keys, `dirty_since` empty or equal to D, a dirty row's known
    /// latest value among its codes, no unresolved latest value outside D.
    pub fn check_rules(&self, upto: u64) {
        for p in 0..self.positions().len() {
            self.check_rules_at(p, upto);
        }
    }

    /// [`Self::check_rules`] at position `p` (Phase 24b).
    pub fn check_rules_at(&self, p: usize, upto: u64) {
        let position = &self.positions()[p];
        // Every value-map key is the interned value: one string per value (code review of
        // item 6, L7).
        for (v, _) in self.root().positions[p].bitmaps.iter() {
            let code = position
                .codes()
                .code_of(v)
                .expect("a value with bits is interned");
            let interned = position.codes().value(code);
            let text = |v: &Value| match v {
                Value::Text(s) => Some(s.as_ptr()),
                Value::Json(j) => Some(j.as_str().as_ptr()),
                _ => None,
            };
            assert_eq!(
                text(v),
                text(interned),
                "{v:?}: the key is the interned string"
            );
        }
        let dirty: Vec<u64> = self.root().positions[p].dirty.iter().collect();
        assert_eq!(
            dirty,
            position.dirty_values().keys().copied().collect::<Vec<_>>()
        );
        assert!(
            position.dirty_since().is_empty()
                || dirty == position.dirty_since().keys().copied().collect::<Vec<_>>(),
            "dirty_since"
        );
        for seq in 0..upto {
            let bits = self.codes_with_bits(p, seq);
            match position.dirty_values().get(&seq) {
                Some(codes) => {
                    assert_eq!(&bits, codes, "row {seq} of D: bits = dirty codes");
                    if let Some(code) = position.latest().get(seq) {
                        assert!(codes.contains(&code), "row {seq}: latest not in codes");
                    }
                }
                None => {
                    assert!(
                        !position.latest().is_unknown(seq),
                        "row {seq} unresolved outside D"
                    );
                    let latest: BTreeSet<u32> = position.latest().get(seq).into_iter().collect();
                    assert_eq!(bits, latest, "clean row {seq}: bits = latest value");
                }
            }
        }
    }
}

/// The root a fresh build at `lower` holds for `rows` (`RowId.sequence` and the indexed value
/// of every live row): exact bits, D empty (test fixtures and oracles).
#[cfg(all(feature = "testing", not(loom)))]
#[cfg_attr(not(test), allow(dead_code))] // tests
pub fn exact_root<'a>(
    lower: Timestamp,
    rows: impl IntoIterator<Item = (u64, &'a Value)>,
) -> IndexRoot {
    exact_root_codes(
        lower,
        1,
        rows.into_iter().map(|(seq, v)| (seq, vec![v.clone()])),
    )
}

/// [`exact_root`] of `positions` positions (Phase 24b): `rows` gives each live row's code at
/// every position (test fixtures and oracles).
#[cfg(feature = "testing")]
#[cfg_attr(any(not(test), loom), allow(dead_code))] // tests
pub fn exact_root_codes(
    lower: Timestamp,
    positions: usize,
    rows: impl IntoIterator<Item = (u64, Vec<Value>)>,
) -> IndexRoot {
    let mut root = IndexRoot::empty(positions, lower);
    for (seq, codes) in rows {
        debug_assert_eq!(codes.len(), positions, "one code per position");
        for (p, code) in codes.iter().enumerate() {
            insert_bit(&mut position_mut(&mut root.positions, p).bitmaps, code, seq);
        }
        root.rows += 1;
    }
    root
}

impl EngineInner {
    /// **Test support** (Phase 24b item 6, the crash loop): the attached writer of bitmap
    /// index `i` equals a fresh build of its table at `visible_ts`: the same number of
    /// positions, and at each its whole image except `lower` (bitmaps, D, the dirty rows'
    /// values, latest and unresolved codes by value, the root's row count) and its bit
    /// counters. Call it with no commit in flight (the build reads the table at `visible_ts`
    /// before the comparison takes the commit section; a commit between them is reported as a
    /// moved `visible_ts`), and only where D is exact: with no commit since the recovery (or
    /// the last full prune), since a commit's D keeps rows a fresh build has clean.
    ///
    /// # Errors
    ///
    /// What differs, the build's errors, or an index that is not attached.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn check_bitmap_index_fresh(&self, i: IndexId) -> std::result::Result<(), String> {
        let shared = self.index_state(i).ok_or("no such index")?;
        let ts = self.visible_ts();
        let mut fresh = IndexBuild {
            shared,
            stats: std::sync::Arc::default(),
            limit: self.config.test_max_index_codes(),
        }
        .build(self, ts)
        .map_err(|e| format!("fresh build: {e}"))?;
        let fresh: &mut IndexWriter = fresh
            .index_writer()
            .ok_or("an index build is an index writer")?;
        let mut guard = self.commit_section().ok_or("poisoned")?;
        if self.visible_ts() != ts {
            return Err(format!("visible_ts moved from {ts} during the check"));
        }
        let writer = guard
            .sync
            .get_mut(RepId::Index(i))
            .and_then(|w| w.index_writer())
            .ok_or("the index is not attached")?;
        compare_with_fresh(writer, fresh, i, ts)
    }
}

/// **Test support** (Phase 29c, B15; the crash loop's check, Phase 24b item 6): `writer`
/// equals `fresh`, a writer just built from `index`'s table at `ts`: the same number of
/// positions, and at each its whole image except `lower` (bitmaps, D, the dirty rows' values,
/// latest and unresolved codes by value, the root's row count) and its bit counters.
///
/// # Errors
///
/// What differs.
#[cfg(feature = "testing")]
pub fn compare_with_fresh(
    writer: &IndexWriter,
    fresh: &IndexWriter,
    index: IndexId,
    ts: Timestamp,
) -> std::result::Result<(), String> {
    let upto = writer
        .positions()
        .iter()
        .chain(fresh.positions())
        .map(|p| p.latest().page_bound())
        .max()
        .unwrap_or(0);
    if writer.positions().len() != fresh.positions().len()
        || writer.root().positions.len() != fresh.root().positions.len()
    {
        return Err(format!(
            "index {index}: the writer has {} positions, a fresh build {}",
            writer.positions().len(),
            fresh.positions().len()
        ));
    }
    for p in 0..fresh.positions().len() {
        let (mut got, mut want) = (writer.image_at(p, upto), fresh.image_at(p, upto));
        // `lower` is the only part that may differ: the build covers from `ts`.
        (got.lower, want.lower) = (Timestamp::default(), Timestamp::default());
        let counters =
            |w: &IndexWriter| (w.positions()[p].bits(), w.positions()[p].expected_bits());
        if got != want || counters(writer) != counters(fresh) {
            return Err(format!(
                "index {index} position {p} at {ts}: the writer {got:?} (bits {:?}) differs \
                 from a fresh build {want:?} (bits {:?})",
                counters(writer),
                counters(fresh)
            ));
        }
    }
    Ok(())
}
