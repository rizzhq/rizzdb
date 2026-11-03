//! Immutable column segments (Phase 4 spec, "Segments").
//!
//! A segment holds the projected columns of every row visible at `T0`, in `RowId` order, split
//! into blocks of [`BLOCK_ROWS`] rows. `Int64` uses frame-of-reference bit-packing per block,
//! `Text` a sorted dictionary with bit-packed codes, the other types are plain. Each block has a
//! zone map per column.

use std::ops::Bound;
use std::sync::Arc;

use nexdb_core::{
    Column, ColumnVec, DataType, Dict, F64, Json, RowId, Timestamp, Value, ValueRange,
};

/// Default rows per block.
pub const BLOCK_ROWS: usize = 1024;

/// Bit-packed unsigned offsets from a base.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Packed {
    width: u32,
    len: usize,
    words: Vec<u64>,
}

impl Packed {
    fn pack(values: &[u64]) -> Self {
        let max = values.iter().copied().max().unwrap_or(0);
        let width = 64 - max.leading_zeros();
        let mut words = vec![0u64; (values.len() * width as usize).div_ceil(64)];
        if width > 0 {
            for (i, v) in values.iter().enumerate() {
                let bit = i * width as usize;
                let (w, off) = (bit / 64, bit % 64);
                words[w] |= v << off;
                if off + width as usize > 64 {
                    words[w + 1] |= v >> (64 - off);
                }
            }
        }
        Self {
            width,
            len: values.len(),
            words,
        }
    }

    fn get(&self, i: usize) -> u64 {
        if self.width == 0 {
            return 0;
        }
        let width = self.width as usize;
        let bit = i * width;
        let (w, off) = (bit / 64, bit % 64);
        let mut v = self.words[w] >> off;
        if off + width > 64 {
            v |= self.words[w + 1] << (64 - off);
        }
        if width < 64 {
            v & ((1u64 << width) - 1)
        } else {
            v
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Encoded {
    /// Per block: minimum and offsets from it.
    Int64(Vec<(i64, Packed)>),
    /// Sorted dictionary and per-block codes.
    Text {
        dict: Arc<[Arc<str>]>,
        codes: Vec<Packed>,
    },
    Float64(Vec<F64>),
    Bool(Vec<bool>),
    Json(Vec<Json>),
}

/// Min/max over the non-NULL values of one column in one block, and its NULL count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneMap {
    /// Smallest non-NULL value (`None` if all are NULL).
    pub min: Option<Value>,
    /// Largest non-NULL value.
    pub max: Option<Value>,
    /// Number of NULLs.
    pub null_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EncodedColumn {
    data: Encoded,
    validity: Vec<bool>,
}

/// An immutable segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    t0: Timestamp,
    block_rows: usize,
    types: Vec<DataType>,
    row_ids: Vec<RowId>,
    columns: Vec<EncodedColumn>,
    /// `zones[block][column]`.
    zones: Vec<Vec<ZoneMap>>,
}

fn block_ranges(n: usize, rows: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    (0..n.div_ceil(rows)).map(move |b| b * rows..((b + 1) * rows).min(n))
}

fn encode(column: &Column, data_type: DataType, block_rows: usize) -> Encoded {
    let n = column.len();
    match &column.data {
        ColumnVec::Int64(v) => Encoded::Int64(
            block_ranges(n, block_rows)
                .map(|r| {
                    let live = || r.clone().filter(|i| column.validity[*i]).map(|i| v[i]);
                    let base = live().min().unwrap_or(0);
                    let offsets: Vec<u64> = r
                        .clone()
                        .map(|i| {
                            if column.validity[i] {
                                (i128::from(v[i]) - i128::from(base)) as u64
                            } else {
                                0
                            }
                        })
                        .collect();
                    (base, Packed::pack(&offsets))
                })
                .collect(),
        ),
        ColumnVec::Text(v) => {
            let mut dict: Vec<Arc<str>> = v
                .iter()
                .enumerate()
                .filter(|(i, _)| column.validity[*i])
                .map(|(_, s)| s.clone())
                .collect();
            dict.sort();
            dict.dedup();
            assert!(
                u32::try_from(dict.len()).is_ok(),
                "dictionary codes fit in u32"
            );
            let code = |s: &Arc<str>| dict.binary_search(s).map_or(0, |c| c as u64);
            let codes = block_ranges(n, block_rows)
                .map(|r| {
                    Packed::pack(
                        &r.map(|i| if column.validity[i] { code(&v[i]) } else { 0 })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            Encoded::Text {
                dict: dict.into(),
                codes,
            }
        }
        ColumnVec::Float64(v) => Encoded::Float64(v.clone()),
        ColumnVec::Bool(v) => Encoded::Bool(v.clone()),
        ColumnVec::Json(v) => {
            debug_assert_eq!(data_type, DataType::Json);
            Encoded::Json(v.clone())
        }
        ColumnVec::Dict(_) => unreachable!("Segment::build pushes text as ColumnVec::Text"),
    }
}

impl Segment {
    /// Builds a segment from rows (values in projection column order), sorting them by `RowId`.
    ///
    /// # Panics
    ///
    /// Panics if a value does not match its column type.
    pub fn build(
        t0: Timestamp,
        types: &[DataType],
        block_rows: usize,
        mut rows: Vec<(RowId, Vec<Value>)>,
    ) -> Self {
        assert!(block_rows > 0, "blocks hold at least one row");
        rows.sort_by_key(|(id, _)| *id);
        let mut columns: Vec<Column> = types.iter().map(|t| Column::empty(*t)).collect();
        for (_, values) in &rows {
            for (c, v) in columns.iter_mut().zip(values) {
                c.push(v);
            }
        }
        let zones = block_ranges(rows.len(), block_rows)
            .map(|r| {
                columns
                    .iter()
                    .map(|c| {
                        let live: Vec<Value> = r
                            .clone()
                            .filter(|i| c.validity[*i])
                            .map(|i| c.get(i))
                            .collect();
                        ZoneMap {
                            min: live.iter().min().cloned(),
                            max: live.iter().max().cloned(),
                            null_count: r.len() - live.len(),
                        }
                    })
                    .collect()
            })
            .collect();
        let encoded = columns
            .iter()
            .zip(types)
            .map(|(c, t)| EncodedColumn {
                data: encode(c, *t, block_rows),
                validity: c.validity.clone(),
            })
            .collect();
        Self {
            t0,
            block_rows,
            types: types.to_vec(),
            row_ids: rows.into_iter().map(|(id, _)| id).collect(),
            columns: encoded,
            zones,
        }
    }

    /// The snapshot the segment was built at.
    pub fn t0(&self) -> Timestamp {
        self.t0
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.row_ids.len()
    }

    /// Whether the segment has no rows.
    pub fn is_empty(&self) -> bool {
        self.row_ids.is_empty()
    }

    /// Number of blocks.
    pub fn block_count(&self) -> usize {
        self.zones.len()
    }

    /// Row positions of block `b`.
    pub fn block(&self, b: usize) -> std::ops::Range<usize> {
        b * self.block_rows..((b + 1) * self.block_rows).min(self.len())
    }

    /// Zone map of column `c` in block `b`.
    pub fn zone(&self, b: usize, c: usize) -> &ZoneMap {
        &self.zones[b][c]
    }

    /// `RowId` at position `i`.
    pub fn row_id(&self, i: usize) -> RowId {
        self.row_ids[i]
    }

    /// Value of column `c` at position `i`.
    pub fn value(&self, c: usize, i: usize) -> Value {
        let col = &self.columns[c];
        if !col.validity[i] {
            return Value::Null;
        }
        let (b, j) = (i / self.block_rows, i % self.block_rows);
        match &col.data {
            Encoded::Int64(blocks) => {
                let (base, packed) = &blocks[b];
                Value::Int64((i128::from(*base) + i128::from(packed.get(j))) as i64)
            }
            Encoded::Text { dict, codes } => Value::Text(dict[codes[b].get(j) as usize].clone()),
            Encoded::Float64(v) => Value::Float64(v[i]),
            Encoded::Bool(v) => Value::Bool(v[i]),
            Encoded::Json(v) => Value::Json(v[i].clone()),
        }
    }

    /// All values of the row at position `i`.
    pub fn row(&self, i: usize) -> Vec<Value> {
        (0..self.types.len()).map(|c| self.value(c, i)).collect()
    }

    /// Column types.
    pub fn types(&self) -> &[DataType] {
        &self.types
    }

    /// Position of a row, if the segment holds it.
    pub fn position(&self, id: RowId) -> Option<usize> {
        self.row_ids.binary_search(&id).ok()
    }

    /// Number of rows with a smaller `RowId` (where a row with `id` sorts in), searching
    /// forward from `from` (a lower bound of the answer) by galloping, so ascending ids cost
    /// about the log of the gap each.
    pub fn insertion_point(&self, id: RowId, from: usize) -> usize {
        let ids = &self.row_ids;
        let mut lo = from.min(ids.len());
        // Interpolation: row ids are mostly dense, so the sequence gap usually is the position
        // gap; one probe confirms it.
        if let Some(start) = ids.get(lo)
            && start.partition_id == id.partition_id
            && start.sequence <= id.sequence
        {
            let guess = usize::try_from(id.sequence - start.sequence)
                .ok()
                .and_then(|gap| lo.checked_add(gap))
                .filter(|g| *g < ids.len());
            if let Some(g) = guess
                && ids[g] == id
            {
                return g;
            }
        }
        let mut step = 1;
        while lo + step <= ids.len() && ids[lo + step - 1] < id {
            lo += step;
            step *= 2;
        }
        let hi = (lo + step).min(ids.len());
        lo + ids[lo..hi].partition_point(|x| *x < id)
    }

    /// The sorted dictionary of column `c`, if it is a `Text` column.
    pub fn dictionary(&self, c: usize) -> Option<&Arc<[Arc<str>]>> {
        match &self.columns[c].data {
            Encoded::Text { dict, .. } => Some(dict),
            _ => None,
        }
    }

    /// An empty batch column for column `c`; `Text` becomes a [`Dict`] over the segment's
    /// dictionary, so [`Segment::decode`] copies codes.
    pub fn empty_column(&self, c: usize, capacity: usize) -> Column {
        match &self.columns[c].data {
            Encoded::Text { dict, .. } => Column {
                data: ColumnVec::Dict(Dict::new(dict.clone())),
                validity: Vec::with_capacity(capacity),
            },
            _ => Column::with_capacity(self.types[c], capacity),
        }
    }

    /// Appends the values of column `c` at the positions of block `b` where `keep` holds,
    /// typed (no `Value` except for `Json`). `out` comes from [`Segment::empty_column`].
    ///
    /// # Panics
    ///
    /// Panics if `keep` does not cover the block or `out` has another type.
    pub fn decode(&self, c: usize, b: usize, keep: &[bool], out: &mut Column) {
        self.decode_part(c, b, keep, 0..keep.len(), out);
    }

    /// [`Segment::decode`] restricted to the block offsets `part`.
    ///
    /// # Panics
    ///
    /// Panics if `keep` does not cover the block, `part` exceeds it, or `out` has another type.
    pub fn decode_part(
        &self,
        c: usize,
        b: usize,
        keep: &[bool],
        part: std::ops::Range<usize>,
        out: &mut Column,
    ) {
        assert_eq!(keep.len(), self.block(b).len(), "keep covers the block");
        self.decode_where(c, b, part, |j| keep[j], out);
    }

    fn decode_where(
        &self,
        c: usize,
        b: usize,
        part: std::ops::Range<usize>,
        keep: impl Fn(usize) -> bool,
        out: &mut Column,
    ) {
        let range = self.block(b);
        assert!(part.end <= range.len(), "part within the block");
        let col = &self.columns[c];
        let validity = &col.validity[range.clone()];
        let kept = || part.clone().filter(|j| keep(*j));
        match (&col.data, &mut out.data) {
            (Encoded::Int64(blocks), ColumnVec::Int64(v)) => {
                let (base, packed) = &blocks[b];
                // base + offset fits in i64; two's complement wrapping gives it exactly.
                #[allow(clippy::cast_possible_wrap)]
                v.extend(kept().map(|j| {
                    if validity[j] {
                        base.wrapping_add(packed.get(j) as i64)
                    } else {
                        0
                    }
                }));
            }
            (Encoded::Text { dict, codes }, ColumnVec::Dict(d)) => {
                assert!(Arc::ptr_eq(dict, &d.dict), "column from empty_column");
                let packed = &codes[b];
                #[allow(clippy::cast_possible_truncation)] // codes < dict.len() <= u32::MAX
                d.codes.extend(kept().map(|j| packed.get(j) as u32));
            }
            (Encoded::Float64(s), ColumnVec::Float64(v)) => {
                v.extend(kept().map(|j| s[range.start + j]));
            }
            (Encoded::Bool(s), ColumnVec::Bool(v)) => {
                v.extend(kept().map(|j| s[range.start + j]));
            }
            (Encoded::Json(s), ColumnVec::Json(v)) => {
                v.extend(kept().map(|j| s[range.start + j].clone()));
            }
            (_, data) => panic!("column {c} does not decode into {data:?}"),
        }
        out.validity.extend(kept().map(|j| validity[j]));
    }

    /// Appends the value of column `c` at position `i`, typed (no `Value` except for `Json`).
    pub fn copy_slot(&self, c: usize, i: usize, out: &mut Column) {
        let b = i / self.block_rows;
        let j = i - self.block(b).start;
        self.decode_where(c, b, j..j + 1, |_| true, out);
    }

    /// Prepares `range` on column `c` for [`Segment::filter_block`] (the range has the
    /// column's type).
    pub fn prepare_filter<'a>(&self, c: usize, range: &'a ValueRange) -> BlockFilter<'a> {
        let kind = match &self.columns[c].data {
            Encoded::Int64(_) => int_bounds(range)
                .map_or(FilterKind::Values, |(lo, hi)| FilterKind::Int64 { lo, hi }),
            Encoded::Text { dict, .. } => text_codes(dict, range),
            _ => FilterKind::Values,
        };
        BlockFilter {
            column: c,
            range,
            kind,
        }
    }

    /// Clears `keep[j]` for the rows of block `b` that do not match the filter (NULL never
    /// matches).
    pub fn filter_block(&self, f: &BlockFilter<'_>, b: usize, keep: &mut [bool]) {
        let range = self.block(b);
        let col = &self.columns[f.column];
        for (j, k) in keep.iter_mut().enumerate() {
            if !*k {
                continue;
            }
            let i = range.start + j;
            *k = col.validity[i]
                && match (&f.kind, &col.data) {
                    (FilterKind::Int64 { lo, hi }, Encoded::Int64(blocks)) => {
                        let (base, packed) = &blocks[b];
                        let v = i128::from(*base) + i128::from(packed.get(j));
                        *lo <= v && v <= *hi
                    }
                    (FilterKind::Codes { lo, hi }, Encoded::Text { codes, .. }) => {
                        (*lo..*hi).contains(&codes[b].get(j))
                    }
                    _ => f.range.matches(&self.value(f.column, i)),
                };
        }
    }
}

/// Inclusive `i128` bounds of an `Int64` range (`None` if a bound has another type).
fn int_bounds(range: &ValueRange) -> Option<(i128, i128)> {
    let lo = match &range.lower {
        Bound::Unbounded => i128::MIN,
        Bound::Included(Value::Int64(x)) => i128::from(*x),
        Bound::Excluded(Value::Int64(x)) => i128::from(*x) + 1,
        _ => return None,
    };
    let hi = match &range.upper {
        Bound::Unbounded => i128::MAX,
        Bound::Included(Value::Int64(x)) => i128::from(*x),
        Bound::Excluded(Value::Int64(x)) => i128::from(*x) - 1,
        _ => return None,
    };
    Some((lo, hi))
}

/// The code interval of a `Text` range over a sorted dictionary.
fn text_codes(dict: &[Arc<str>], range: &ValueRange) -> FilterKind {
    let text = |b: &Bound<Value>| match b {
        Bound::Included(Value::Text(s)) | Bound::Excluded(Value::Text(s)) => Some(s.clone()),
        _ => None,
    };
    let lo = match &range.lower {
        Bound::Unbounded => Some(0),
        Bound::Included(_) => text(&range.lower).map(|l| dict.partition_point(|s| *s < l)),
        Bound::Excluded(_) => text(&range.lower).map(|l| dict.partition_point(|s| *s <= l)),
    };
    let hi = match &range.upper {
        Bound::Unbounded => Some(dict.len()),
        Bound::Included(_) => text(&range.upper).map(|u| dict.partition_point(|s| *s <= u)),
        Bound::Excluded(_) => text(&range.upper).map(|u| dict.partition_point(|s| *s < u)),
    };
    match (lo, hi) {
        (Some(lo), Some(hi)) => FilterKind::Codes {
            lo: lo as u64,
            hi: (hi.max(lo)) as u64,
        },
        _ => FilterKind::Values,
    }
}

/// A [`ValueRange`] prepared for one segment column.
#[derive(Clone, Debug)]
pub struct BlockFilter<'a> {
    column: usize,
    range: &'a ValueRange,
    kind: FilterKind,
}

#[derive(Clone, Debug)]
enum FilterKind {
    /// Inclusive bounds.
    Int64 { lo: i128, hi: i128 },
    /// Matching codes `lo..hi` (the dictionary is sorted).
    Codes { lo: u64, hi: u64 },
    /// Through `Value`.
    Values,
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexdb_core::{ColumnId, PartitionId, ValueRange};
    use proptest::prelude::*;
    use std::ops::Bound;

    const TYPES: [DataType; 5] = [
        DataType::Int64,
        DataType::Text,
        DataType::Float64,
        DataType::Bool,
        DataType::Json,
    ];

    fn value_of(t: DataType) -> BoxedStrategy<Value> {
        let v = match t {
            DataType::Int64 => prop_oneof![any::<i64>(), Just(i64::MIN), Just(i64::MAX), -5i64..5]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Text => "[a-c]{0,3}".prop_map(|s| Value::text(&s)).boxed(),
            DataType::Float64 => prop_oneof![any::<f64>(), Just(f64::NAN), Just(-0.0)]
                .prop_map(Value::float)
                .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Json => prop_oneof![Just("1"), Just("[true]"), Just("{\"a\":null}")]
                .prop_map(|j| Value::Json(Json::parse(j).unwrap()))
                .boxed(),
        };
        prop_oneof![1 => Just(Value::Null), 5 => v].boxed()
    }

    fn rows() -> impl Strategy<Value = Vec<(RowId, Vec<Value>)>> {
        let row = TYPES.iter().map(|t| value_of(*t)).collect::<Vec<_>>();
        (prop::collection::vec(row, 0..2_500), any::<u64>()).prop_map(|(values, salt)| {
            values
                .into_iter()
                .enumerate()
                .map(|(i, v)| {
                    (
                        RowId::new(
                            PartitionId::ZERO,
                            (i as u64).wrapping_mul(7).wrapping_add(salt % 3),
                        ),
                        v,
                    )
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, ..nexdb_model::seed::proptest_config() })]

        #[test]
        fn segments_round_trip(rows in rows(), block in prop_oneof![Just(1usize), Just(4), Just(1024)]) {
            let seg = Segment::build(Timestamp::new(3), &TYPES, block, rows.clone());
            let mut sorted = rows;
            sorted.sort_by_key(|(id, _)| *id);
            prop_assert_eq!(seg.len(), sorted.len());
            for (i, (id, values)) in sorted.iter().enumerate() {
                prop_assert_eq!(seg.row_id(i), *id);
                prop_assert_eq!(&seg.row(i), values);
            }
        }

        #[test]
        fn zone_maps_never_exclude_a_match(rows in rows(), block in prop_oneof![Just(3usize), Just(1024)], c in 0usize..5, a in value_of(DataType::Int64), b in value_of(DataType::Int64), f in value_of(DataType::Float64)) {
            let seg = Segment::build(Timestamp::new(1), &TYPES, block, rows);
            // Filters on the Int64 column (c == 0) or the Float64 column.
            let (col, lo, hi) = if c % 2 == 0 { (0, a, b) } else { (2, f.clone(), f) };
            let bound = |v: Value, inc: bool| if v == Value::Null { Bound::Unbounded } else if inc { Bound::Included(v) } else { Bound::Excluded(v) };
            let range = ValueRange { column: ColumnId::new(col as u16), lower: bound(lo, c < 3), upper: bound(hi, c != 1) };
            for blk in 0..seg.block_count() {
                let z = seg.zone(blk, col);
                let any_match = seg.block(blk).any(|i| range.matches(&seg.value(col, i)));
                let may = match (&z.min, &z.max) {
                    (Some(min), Some(max)) => range.may_match(min, max),
                    _ => false,
                };
                prop_assert!(!any_match || may, "block {blk} pruned although a row matches");
            }
        }
    }

    /// `insertion_point` (Phase 7c: interpolation probe, then galloping) equals a plain
    /// partition point for every id and every lower bound `from`, across gaps, partitions and
    /// ids past either end.
    #[test]
    fn insertion_points_match_partition_points() {
        let ids: Vec<RowId> = [0u64, 1, 2, 5, 6, 9, 10, 11, 40]
            .iter()
            .map(|s| RowId::new(PartitionId::ZERO, *s))
            .chain(
                [0u64, 3, 4]
                    .iter()
                    .map(|s| RowId::new(PartitionId::new(1), *s)),
            )
            .collect();
        let rows: Vec<_> = ids.iter().map(|id| (*id, vec![Value::Int64(1)])).collect();
        let seg = Segment::build(Timestamp::new(1), &[DataType::Int64], 4, rows);
        let probes: Vec<RowId> = (0..45u64)
            .map(|s| RowId::new(PartitionId::ZERO, s))
            .chain((0..6u64).map(|s| RowId::new(PartitionId::new(1), s)))
            .chain([RowId::new(PartitionId::new(2), 0)])
            .collect();
        for id in probes {
            let expected = ids.partition_point(|x| *x < id);
            for from in 0..=expected {
                assert_eq!(
                    seg.insertion_point(id, from),
                    expected,
                    "{id:?} from {from}"
                );
            }
        }
    }

    #[test]
    fn packing_edges() {
        for values in [
            vec![],
            vec![0],
            vec![u64::MAX, 0, 1],
            (0..200).collect::<Vec<u64>>(),
        ] {
            let p = Packed::pack(&values);
            assert_eq!(
                (0..values.len()).map(|i| p.get(i)).collect::<Vec<_>>(),
                values
            );
        }
        let extremes = vec![
            (
                RowId::new(PartitionId::ZERO, 0),
                vec![Value::Int64(i64::MIN)],
            ),
            (
                RowId::new(PartitionId::ZERO, 1),
                vec![Value::Int64(i64::MAX)],
            ),
            (RowId::new(PartitionId::ZERO, 2), vec![Value::Null]),
        ];
        let seg = Segment::build(
            Timestamp::ZERO,
            &[DataType::Int64],
            BLOCK_ROWS,
            extremes.clone(),
        );
        assert_eq!(
            (0..3).map(|i| seg.row(i)).collect::<Vec<_>>(),
            extremes.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
        );
        assert_eq!(seg.zone(0, 0).null_count, 1);
    }
}
