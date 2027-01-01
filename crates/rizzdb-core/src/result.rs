//! Columnar query results (docs/internals/query-execution.md): [`ResultSet`] and its row views.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt;

use crate::batch::{Column, ResultBatch};
use crate::schema::DataType;
use crate::value::Value;

/// A query result: named, typed output columns and the rows in the defined output order,
/// stored as column batches (docs/internals/query-execution.md). Equality is logical (see the `PartialEq` impl): it is
/// what Invariant 1 (snapshot equivalence) compares across access paths.
///
/// Invariants (checked by the constructors): every batch has `columns.len()` columns, column
/// `i` of type `columns[i].1`; no batch is empty (an empty result has no batches). Consumers
/// must not rely on batch boundaries.
#[derive(Clone)]
pub struct ResultSet {
    columns: Vec<(String, DataType)>,
    batches: Vec<ResultBatch>,
}

impl ResultSet {
    /// A result from column metadata and batches; drops empty batches.
    ///
    /// # Panics
    ///
    /// Panics if a batch's column count or a column's type does not match `columns`.
    pub fn new(columns: Vec<(String, DataType)>, batches: Vec<ResultBatch>) -> Self {
        let batches: Vec<ResultBatch> = batches.into_iter().filter(|b| !b.is_empty()).collect();
        for b in &batches {
            assert_eq!(
                b.columns().len(),
                columns.len(),
                "result batch column count differs from the output columns"
            );
            for (c, (name, t)) in b.columns().iter().zip(&columns) {
                assert_eq!(
                    c.data_type(),
                    *t,
                    "result column {name:?} has the wrong type"
                );
            }
        }
        Self { columns, batches }
    }

    /// One batch built with [`Column::push`] (plain `Text`); for tests and small results.
    ///
    /// # Panics
    ///
    /// Panics as [`ResultSet::new`], or if a value does not fit its column's type.
    pub fn from_rows(columns: Vec<(String, DataType)>, rows: Vec<Vec<Value>>) -> Self {
        if rows.is_empty() {
            return Self::new(columns, Vec::new());
        }
        let mut out: Vec<Column> = columns
            .iter()
            .map(|(_, t)| Column::with_capacity(*t, rows.len()))
            .collect();
        for row in &rows {
            assert_eq!(
                row.len(),
                columns.len(),
                "row width differs from the columns"
            );
            for (c, v) in out.iter_mut().zip(row) {
                c.push(v);
            }
        }
        Self::new(columns, vec![ResultBatch::new(out)])
    }

    /// Output column names and types.
    pub fn columns(&self) -> &[(String, DataType)] {
        &self.columns
    }

    /// The batches, in output order (none empty).
    pub fn batches(&self) -> &[ResultBatch] {
        &self.batches
    }

    /// The batches, by value.
    pub fn into_batches(self) -> Vec<ResultBatch> {
        self.batches
    }

    /// Total rows over all batches.
    pub fn row_count(&self) -> usize {
        self.batches.iter().map(ResultBatch::len).sum()
    }

    /// Whether the result has no rows.
    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    /// Borrowed row views in output order (no allocation per row).
    pub fn rows(&self) -> Rows<'_> {
        Rows {
            batches: &self.batches,
            batch: 0,
            row: 0,
            remaining: self.row_count(),
        }
    }

    /// Every row as values: the P0 shape, one `Vec` per row (the API-boundary cost, paid only
    /// by callers that want rows).
    pub fn to_rows(&self) -> Vec<Vec<Value>> {
        self.rows().map(|r| r.to_vec()).collect()
    }
}

/// Disagreement between a statement's declared output schema and an observed [`ResultSet`] or
/// [`ResultBatch`] (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeAgreementError {
    /// Declared and returned column counts differ.
    ColumnCountMismatch {
        /// Declared columns.
        described: Vec<(String, DataType)>,
        /// Returned columns.
        returned: Vec<(String, DataType)>,
    },
    /// Column name or type at `index` differs from its declared description.
    ColumnMismatch {
        /// Zero-based column position.
        index: usize,
        /// Declared column name.
        described_name: String,
        /// Declared column type.
        described_type: DataType,
        /// Returned column name.
        returned_name: String,
        /// Returned column type.
        returned_type: DataType,
    },
    /// Batch vector count differs from the result's column count.
    BatchWidthMismatch {
        /// Number of vectors in the batch.
        vectors: usize,
        /// Number of columns in the result.
        columns: usize,
    },
    /// Batch vector data type disagrees with the column's declared type.
    VectorTypeMismatch {
        /// Zero-based column position.
        index: usize,
        /// Column name.
        name: String,
        /// Declared column type.
        expected: DataType,
        /// Actual vector data type.
        actual: DataType,
    },
    /// A non-NULL value in the batch is not admitted by the column's declared type.
    ValueNotAdmitted {
        /// Zero-based row index in the result.
        row: usize,
        /// Zero-based column position.
        column: usize,
        /// Column name.
        name: String,
        /// Declared column type.
        expected: DataType,
        /// Offending value.
        value: Value,
    },
}

impl fmt::Display for TypeAgreementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ColumnCountMismatch {
                described,
                returned,
            } => write!(
                f,
                "described {} columns, returned {}: {described:?} vs {returned:?}",
                described.len(),
                returned.len(),
            ),
            Self::ColumnMismatch {
                index,
                described_name,
                described_type,
                returned_name,
                returned_type,
            } => write!(
                f,
                "column {index} described as {described_name:?} {described_type:?}, returned as {returned_name:?} {returned_type:?}"
            ),
            Self::BatchWidthMismatch { vectors, columns } => {
                write!(f, "a batch of {vectors} vectors for {columns} columns")
            }
            Self::VectorTypeMismatch {
                index,
                name,
                expected,
                actual,
            } => write!(
                f,
                "column {index} ({name:?}) typed {expected:?} holds a {actual:?} vector"
            ),
            Self::ValueNotAdmitted {
                row,
                column,
                name,
                expected,
                value,
            } => write!(
                f,
                "row {row} column {column} ({name:?}) typed {expected:?} holds {value:?}"
            ),
        }
    }
}

impl core::error::Error for TypeAgreementError {}

/// Checks that a result agrees with its declared description (the type and value agreement
/// oracle, target architecture section 7): when `declared` is given, the same number of output
/// columns with the same names and types; and every value of every batch admitted by its
/// column's type (`DataType::admits`: a decimal within its precision at its scale). Returns the
/// first disagreement.
///
/// # Errors
///
/// A [`TypeAgreementError`] naming the column (and row) that disagrees.
pub fn check_type_agreement(
    declared: Option<&[(String, DataType)]>,
    result: &ResultSet,
) -> Result<(), Box<TypeAgreementError>> {
    if let Some(declared) = declared {
        check_declared_columns(declared, result.columns())?;
    }
    let mut row = 0usize;
    for batch in result.batches() {
        check_batch_agreement(result.columns(), batch, row)?;
        row += batch.len();
    }
    Ok(())
}

/// The column half of [`check_type_agreement`]: `returned` has `declared`'s names and types.
///
/// # Errors
///
/// A [`TypeAgreementError`] naming the first differing column.
pub fn check_declared_columns(
    declared: &[(String, DataType)],
    returned: &[(String, DataType)],
) -> Result<(), Box<TypeAgreementError>> {
    if declared.len() != returned.len() {
        return Err(Box::new(TypeAgreementError::ColumnCountMismatch {
            described: declared.to_vec(),
            returned: returned.to_vec(),
        }));
    }
    for (i, ((dn, dt), (rn, rt))) in declared.iter().zip(returned).enumerate() {
        if dt != rt || dn != rn {
            return Err(Box::new(TypeAgreementError::ColumnMismatch {
                index: i,
                described_name: dn.clone(),
                described_type: *dt,
                returned_name: rn.clone(),
                returned_type: *rt,
            }));
        }
    }
    Ok(())
}

/// The value half of [`check_type_agreement`] for one batch of a result with `columns`, whose
/// first row is row `first_row` of the result: each vector has its column's type and every
/// non-NULL value is admitted by it.
///
/// # Errors
///
/// A [`TypeAgreementError`] naming the first disagreeing column and row.
pub fn check_batch_agreement(
    columns: &[(String, DataType)],
    batch: &ResultBatch,
    first_row: usize,
) -> Result<(), Box<TypeAgreementError>> {
    if batch.columns().len() != columns.len() {
        return Err(Box::new(TypeAgreementError::BatchWidthMismatch {
            vectors: batch.columns().len(),
            columns: columns.len(),
        }));
    }
    for (i, (column, (name, t))) in batch.columns().iter().zip(columns).enumerate() {
        if column.data_type() != *t {
            return Err(Box::new(TypeAgreementError::VectorTypeMismatch {
                index: i,
                name: name.clone(),
                expected: *t,
                actual: column.data_type(),
            }));
        }
        for r in 0..column.len() {
            let v = column.get(r);
            if v != Value::Null && !t.admits(&v) {
                return Err(Box::new(TypeAgreementError::ValueNotAdmitted {
                    row: first_row + r,
                    column: i,
                    name: name.clone(),
                    expected: *t,
                    value: v,
                }));
            }
        }
    }
    Ok(())
}

/// Logical equality: same output columns, same number of rows, and equal values row by row in
/// order ([`Column`] equality per cell: `Dict` equals `Text` with the same strings, NULL slots
/// compare by validity only, floats as [`crate::value::F64`]), regardless of batch boundaries.
impl PartialEq for ResultSet {
    fn eq(&self, other: &Self) -> bool {
        if self.columns != other.columns || self.row_count() != other.row_count() {
            return false;
        }
        let same_boundaries = self.batches.len() == other.batches.len()
            && self
                .batches
                .iter()
                .zip(&other.batches)
                .all(|(a, b)| a.len() == b.len());
        if same_boundaries {
            return self
                .batches
                .iter()
                .zip(&other.batches)
                .all(|(a, b)| a.columns() == b.columns());
        }
        let width = self.columns.len();
        self.rows()
            .zip(other.rows())
            .all(|(a, b)| (0..width).all(|c| a.get(c) == b.get(c)))
    }
}

impl Eq for ResultSet {}

/// Rows shown before the `Debug` output truncates.
const DEBUG_ROWS: usize = 20;

/// Logical rows, not batches: the column metadata, `row_count`, then the first 20 rows as value
/// lists and `… (N more rows)`, so `assert_eq!` failures read like P0's row results.
impl fmt::Debug for ResultSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Shown<'a>(&'a ResultSet);
        impl fmt::Debug for Shown<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut list = f.debug_list();
                list.entries(self.0.rows().take(DEBUG_ROWS).map(|r| r.to_vec()));
                let more = self.0.row_count().saturating_sub(DEBUG_ROWS);
                if more > 0 {
                    list.entry(&format_args!("… ({more} more rows)"));
                }
                list.finish()
            }
        }
        f.debug_struct("ResultSet")
            .field("columns", &self.columns)
            .field("row_count", &self.row_count())
            .field("rows", &Shown(self))
            .finish()
    }
}

/// One row of a result, borrowed from its batch.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    batch: &'a ResultBatch,
    index: usize,
}

impl RowView<'_> {
    /// Number of values (output columns).
    pub fn len(&self) -> usize {
        self.batch.columns().len()
    }

    /// Whether the row has no values (never, for a valid result).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value of output column `c` (one `Value`; text and JSON clone an `Arc`).
    ///
    /// # Panics
    ///
    /// Panics if `c` is out of bounds.
    pub fn get(&self, c: usize) -> Value {
        self.batch.column(c).get(self.index)
    }

    /// The data type of output column `c`.
    ///
    /// # Panics
    ///
    /// Panics if `c` is out of bounds.
    pub fn column_type(&self, c: usize) -> DataType {
        self.batch.column(c).data_type()
    }

    /// The row's values (one `Vec`).
    pub fn to_vec(&self) -> Vec<Value> {
        (0..self.len()).map(|c| self.get(c)).collect()
    }
}

impl fmt::Debug for RowView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RowView").field(&self.to_vec()).finish()
    }
}

impl ResultBatch {
    /// Borrowed row views for this batch in row order (no allocation per row).
    pub fn rows(&self) -> Rows<'_> {
        Rows {
            batches: core::slice::from_ref(self),
            batch: 0,
            row: 0,
            remaining: self.len(),
        }
    }
}

/// Iterator over a result's rows in output order, batch by batch.
#[derive(Clone)]
pub struct Rows<'a> {
    batches: &'a [ResultBatch],
    batch: usize,
    row: usize,
    remaining: usize,
}

impl<'a> Iterator for Rows<'a> {
    type Item = RowView<'a>;

    fn next(&mut self) -> Option<RowView<'a>> {
        while let Some(batch) = self.batches.get(self.batch) {
            if self.row < batch.len() {
                let view = RowView {
                    batch,
                    index: self.row,
                };
                self.row += 1;
                self.remaining -= 1;
                return Some(view);
            }
            self.batch += 1;
            self.row = 0;
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Rows<'_> {}

/// Result construction, logical equality and `Debug`, and row views.
#[cfg(test)]
mod result_tests {
    use super::*;
    use crate::batch::testing::{column, value};
    use proptest::prelude::*;

    /// Seeds of one row: `Int64`, `Text`, `Float64` (kinds 0, 3, 1).
    type Seeds = [Option<u8>; 3];
    const KINDS: [usize; 3] = [0, 3, 1];

    fn meta() -> Vec<(String, DataType)> {
        vec![
            ("a".to_owned(), DataType::Int64),
            ("t".to_owned(), DataType::Text),
            ("f".to_owned(), DataType::Float64),
        ]
    }

    fn values(rows: &[Seeds]) -> Vec<Vec<Value>> {
        rows.iter()
            .map(|r| {
                (0..3)
                    .map(|c| r[c].map_or(Value::Null, |k| value(KINDS[c], k)))
                    .collect()
            })
            .collect()
    }

    /// One batch of the rows; text as `Dict` if `dict`, NULL payloads `junk`.
    fn batch(rows: &[Seeds], dict: bool, junk: u8) -> ResultBatch {
        ResultBatch::new(
            (0..3)
                .map(|c| {
                    let kind = if c == 1 && dict { 5 } else { KINDS[c] };
                    let seeds: Vec<Option<u8>> = rows.iter().map(|r| r[c]).collect();
                    column(kind, &seeds, junk)
                })
                .collect(),
        )
    }

    /// The rows split after every `i` with `cuts[i]`.
    fn split(rows: &[Seeds], cuts: &[bool], dict: bool, junk: u8) -> ResultSet {
        let mut batches = Vec::new();
        let mut start = 0;
        for i in 0..rows.len() {
            if i + 1 == rows.len() || cuts[i] {
                batches.push(batch(&rows[start..=i], dict, junk));
                start = i + 1;
            }
        }
        ResultSet::new(meta(), batches)
    }

    fn lengths(r: &ResultSet) -> Vec<usize> {
        r.batches().iter().map(ResultBatch::len).collect()
    }

    fn row_seeds() -> impl Strategy<Value = Vec<Seeds>> {
        let cell = || prop::option::weighted(0.8, any::<u8>());
        prop::collection::vec([cell(), cell(), cell()], 0..30)
    }

    fn cuts() -> impl Strategy<Value = Vec<bool>> {
        prop::collection::vec(any::<bool>(), 30)
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// U3: equality ignores batch boundaries, text's physical form and NULL payloads, and
        /// sees one changed cell, one extra row and other column names.
        #[test]
        fn equality_is_logical(
            rows in row_seeds(),
            (c1, c2) in (cuts(), cuts()),
            (d1, d2) in (any::<bool>(), any::<bool>()),
            (j1, j2) in (any::<u8>(), any::<u8>()),
            pick in (any::<prop::sample::Index>(), 0..3usize),
        ) {
            let a = split(&rows, &c1, d1, j1);
            let b = split(&rows, &c2, d2, j2);
            prop_assert_eq!(&a, &b);
            prop_assert_eq!(&b, &a);
            // Same boundaries, other text form and payloads: the batch-wise fast path.
            let same = split(&rows, &c1, !d1, j1.wrapping_add(1));
            prop_assert_eq!(lengths(&same), lengths(&a));
            prop_assert_eq!(&a, &same);
            prop_assert_eq!(&a, &ResultSet::from_rows(meta(), values(&rows)));
            // One changed cell.
            if !rows.is_empty() {
                let (r, c) = (pick.0.index(rows.len()), pick.1);
                let mut changed = rows.clone();
                changed[r][c] = match changed[r][c] {
                    // `Int64` and `Text` (`s{k % 10}`): `k ^ 1` always changes the value;
                    // floats could map to −0.0 and 0.0, which are equal (docs/internals/sql-and-types.md).
                    Some(k) if c < 2 => Some(k ^ 1),
                    Some(_) => None,
                    None => Some(1),
                };
                prop_assert_ne!(&a, &split(&changed, &c2, d2, j2));
                prop_assert_ne!(&a, &split(&changed, &c1, d1, j1));
            }
            // One extra row.
            let mut longer = rows.clone();
            longer.push([Some(1), None, Some(2)]);
            prop_assert_ne!(&a, &split(&longer, &c2, d2, j2));
            // Other column names.
            let mut renamed = meta();
            renamed[2].0 = "g".to_owned();
            prop_assert_ne!(&a, &ResultSet::new(renamed, b.into_batches()));
        }

        /// U4: row views yield every row in order across batch boundaries, with an exact
        /// length; `to_rows` of `from_rows` is the input.
        #[test]
        fn row_views_cross_boundaries(rows in row_seeds(), c in cuts(), d in any::<bool>()) {
            let expected = values(&rows);
            let r = split(&rows, &c, d, 0);
            prop_assert_eq!(r.row_count(), rows.len());
            prop_assert_eq!(r.is_empty(), rows.is_empty());
            let mut it = r.rows();
            for (i, want) in expected.iter().enumerate() {
                prop_assert_eq!(it.len(), rows.len() - i);
                let view = it.next().expect("a row");
                prop_assert_eq!(view.len(), 3);
                for (c, v) in want.iter().enumerate() {
                    prop_assert_eq!(&view.get(c), v);
                }
                prop_assert_eq!(&view.to_vec(), want);
            }
            prop_assert_eq!(it.len(), 0);
            prop_assert!(it.next().is_none());
            prop_assert_eq!(&r.to_rows(), &expected);
            prop_assert_eq!(ResultSet::from_rows(meta(), expected.clone()).to_rows(), expected);
        }
    }

    /// U2: empty batches are dropped; an empty result has none.
    #[test]
    fn new_drops_empty_batches() {
        let rows = [[Some(1), Some(2), None], [None, Some(3), Some(4)]];
        let r = ResultSet::new(
            meta(),
            vec![
                batch(&[], true, 0),
                batch(&rows, true, 0),
                batch(&[], false, 0),
            ],
        );
        assert_eq!(lengths(&r), vec![2]);
        let empty = ResultSet::new(meta(), vec![batch(&[], false, 0)]);
        assert!(empty.is_empty() && empty.batches().is_empty());
        assert_eq!(empty.row_count(), 0);
        assert_eq!(empty, ResultSet::from_rows(meta(), Vec::new()));
        assert!(
            ResultSet::from_rows(meta(), Vec::new())
                .batches()
                .is_empty()
        );
    }

    #[test]
    #[should_panic(expected = "column count")]
    fn new_checks_the_column_count() {
        let b = ResultBatch::new(vec![column(0, &[Some(1)], 0)]);
        let _ = ResultSet::new(meta(), vec![b]);
    }

    #[test]
    #[should_panic(expected = "wrong type")]
    fn new_checks_column_types() {
        let b = ResultBatch::new(vec![
            column(0, &[Some(1)], 0),
            column(0, &[Some(1)], 0),
            column(1, &[Some(1)], 0),
        ]);
        let _ = ResultSet::new(meta(), vec![b]);
    }

    /// U3: `Debug` prints logical rows, at most 20, then the remaining count.
    #[test]
    fn debug_prints_logical_rows() {
        let columns = vec![("n".to_owned(), DataType::Int64)];
        let rows: Vec<Vec<Value>> = (0..25).map(|i| vec![Value::Int64(i * 1000)]).collect();
        let int_batch = |rows: &[Vec<Value>]| {
            let mut c = Column::empty(DataType::Int64);
            rows.iter().for_each(|r| c.push(&r[0]));
            ResultBatch::new(vec![c])
        };
        let batches = vec![int_batch(&rows[..7]), int_batch(&rows[7..])];
        let text = format!("{:?}", ResultSet::new(columns.clone(), batches));
        assert!(
            text.starts_with(
                "ResultSet { columns: [(\"n\", Int64)], row_count: 25, \
                 rows: [[Int64(0)], [Int64(1000)]"
            ),
            "{text}"
        );
        assert!(text.contains("[Int64(19000)], … (5 more rows)]"), "{text}");
        assert!(!text.contains("Int64(20000)"), "{text}");
        let short = format!("{:?}", ResultSet::from_rows(columns, rows[..2].to_vec()));
        assert!(!short.contains("more rows"), "{short}");
        assert!(
            short.ends_with("rows: [[Int64(0)], [Int64(1000)]] }"),
            "{short}"
        );
    }
}

#[cfg(test)]
mod agreement_tests {
    use super::*;

    fn decimal(units: i128, scale: u8) -> Value {
        Value::decimal(units, scale).unwrap()
    }

    #[test]
    fn check_type_agreement_reports_types_scales_and_values() {
        let d2 = DataType::decimal(4, 2).unwrap();
        let ok = ResultSet::from_rows(
            vec![("d".to_owned(), d2), ("n".to_owned(), DataType::Int64)],
            vec![
                vec![decimal(1234, 2), Value::Int64(1)],
                vec![Value::Null, Value::Null],
            ],
        );
        let declared = ok.columns().to_vec();
        assert_eq!(check_type_agreement(Some(&declared), &ok), Ok(()));
        assert_eq!(check_type_agreement(None, &ok), Ok(()));
        // A differing scale or type in the description.
        let d3 = vec![
            ("d".to_owned(), DataType::decimal(5, 3).unwrap()),
            ("n".to_owned(), DataType::Int64),
        ];
        let e = check_type_agreement(Some(&d3), &ok)
            .unwrap_err()
            .to_string();
        assert!(e.contains("column 0"), "{e}");
        let text = vec![("d".to_owned(), d2), ("n".to_owned(), DataType::Text)];
        let e = check_type_agreement(Some(&text), &ok)
            .unwrap_err()
            .to_string();
        assert!(e.contains("column 1"), "{e}");
        assert!(check_type_agreement(Some(&declared[..1]), &ok).is_err());
        // A value past its column's precision (units pushed at another scale).
        let mut wide = Column::with_capacity(d2, 1);
        wide.push_i64(123_400);
        let bad = ResultSet::new(
            vec![("d".to_owned(), d2)],
            vec![ResultBatch::new(vec![wide])],
        );
        let e = check_type_agreement(None, &bad).unwrap_err().to_string();
        assert!(e.contains("row 0 column 0"), "{e}");
    }
}
