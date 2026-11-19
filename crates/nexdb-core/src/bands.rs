//! Numeric bands (Phase 24b, ADR 0033 decision 3): fixed, strictly ascending bounds of one
//! column type, so a bitmap position can index the band number of a value instead of the
//! value.

use crate::{DataType, Error, Result, Value};

/// Most bounds of a band definition: bands `0..=255` fit a `u8`.
pub const MAX_BAND_BOUNDS: usize = 255;

/// Strictly ascending bounds of one type (`Int64`, `Decimal`, `Date` or `Timestamp`; ADR 0033
/// decision 3). `Value` order is SQL order for these types (ADR 0026).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Bands {
    bounds: Vec<Value>,
}

impl Bands {
    /// Bands of a column of type `ty`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` unless `ty` is bandable ([`DataType::is_bandable`]) and `bounds` holds 1 to
    /// [`MAX_BAND_BOUNDS`] strictly ascending values each admitted by `ty` (for `Decimal`:
    /// the column's scale, within its precision; Phase 24b review round 1 M6).
    pub fn new(ty: DataType, bounds: Vec<Value>) -> Result<Self> {
        let bands = Self { bounds };
        bands.check(ty)?;
        Ok(bands)
    }

    /// Bands decoded from the log or a file, **unchecked**: the codec checks structure only,
    /// and nothing may use them before the catalog's check of the decoded definition
    /// ([`IndexDef::validate`](crate::IndexDef::validate), with [`Bands::admits`]). Unchecked
    /// bounds may be unordered (then [`Bands::band_of`] is not a band) or more than 255 (then
    /// it saturates at 255). Public only because the codec lives in another crate.
    pub fn decoded(bounds: Vec<Value>) -> Self {
        Self { bounds }
    }

    /// The bounds, ascending.
    pub fn bounds(&self) -> &[Value] {
        &self.bounds
    }

    /// The number of bounds, so the bands are `0..=len()`.
    pub fn len(&self) -> usize {
        self.bounds.len()
    }

    /// Never true for bands built by [`Bands::new`] (one bound at least).
    pub fn is_empty(&self) -> bool {
        self.bounds.is_empty()
    }

    /// Whether these bands suit a column of `ty`: the checks of [`Bands::new`] (a definition
    /// decoded from the log or a file is checked against its column with this).
    pub fn admits(&self, ty: DataType) -> bool {
        self.check(ty).is_ok()
    }

    /// The band of `v`: the number of bounds `≤ v`, in `0..=len()`. `v` is a value of the
    /// column's type (the caller's rule; other values are compared in `Value` order).
    pub fn band_of(&self, v: &Value) -> u8 {
        let band = self.bounds.partition_point(|b| b <= v);
        // At most 255 bounds once checked; saturated for unchecked `decoded` bands.
        u8::try_from(band).unwrap_or(u8::MAX)
    }

    /// The band of `v` as the `Value` a banded position stores (`Value::Int64`).
    pub fn band_value(&self, v: &Value) -> Value {
        Value::Int64(i64::from(self.band_of(v)))
    }

    fn check(&self, ty: DataType) -> Result<()> {
        let invalid = |message: String| Err(Error::InvalidSchema { message });
        if !ty.is_bandable() {
            return invalid(format!(
                "a banded column must be Int64, Decimal, Date or Timestamp, not {ty:?}"
            ));
        }
        if self.bounds.is_empty() || self.bounds.len() > MAX_BAND_BOUNDS {
            return invalid(format!(
                "bands have 1 to {MAX_BAND_BOUNDS} bounds, not {}",
                self.bounds.len()
            ));
        }
        if let Some(b) = self.bounds.iter().find(|b| !ty.admits(b)) {
            return invalid(format!("band bound {b:?} is not a value of {ty:?}"));
        }
        if let Some(w) = self.bounds.windows(2).find(|w| w[0] >= w[1]) {
            return invalid(format!(
                "band bounds must be strictly ascending: {:?} then {:?}",
                w[0], w[1]
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ints(b: &[i64]) -> Vec<Value> {
        b.iter().map(|v| Value::Int64(*v)).collect()
    }

    fn message(r: Result<Bands>) -> String {
        match r {
            Err(Error::InvalidSchema { message }) => message,
            other => panic!("expected InvalidSchema, got {other:?}"),
        }
    }

    #[test]
    fn new_validates_count_order_and_type() {
        assert!(message(Bands::new(DataType::Int64, Vec::new())).contains("1 to 255"));
        let many: Vec<i64> = (0..256).collect();
        assert!(message(Bands::new(DataType::Int64, ints(&many))).contains("1 to 255"));
        assert!(Bands::new(DataType::Int64, ints(&many[..255])).is_ok());
        assert!(message(Bands::new(DataType::Int64, ints(&[3, 1]))).contains("ascending"));
        assert!(message(Bands::new(DataType::Int64, ints(&[1, 1]))).contains("ascending"));
        assert!(message(Bands::new(DataType::Float64, ints(&[1]))).contains("Float64"));
        assert!(message(Bands::new(DataType::Text, vec![Value::text("a")])).contains("Text"));
        assert!(message(Bands::new(DataType::Bool, vec![Value::Bool(true)])).contains("Bool"));
        // A bound of another type.
        assert!(message(Bands::new(DataType::Date, ints(&[1]))).contains("not a value"));
        // Decimal: the column's scale and precision (review round 1 M6).
        let money = DataType::decimal(6, 2).unwrap();
        let d = |units: i64, scale: u8| Value::decimal(units, scale).unwrap();
        assert!(Bands::new(money, vec![d(1_000, 2), d(2_000, 2)]).is_ok());
        assert!(message(Bands::new(money, vec![d(10, 1)])).contains("not a value"));
        assert!(message(Bands::new(money, vec![d(1_000_000, 2)])).contains("not a value"));
        assert!(Bands::new(money, vec![d(999_999, 2)]).is_ok());
        let b = Bands::new(DataType::Int64, ints(&[1, 5])).unwrap();
        assert!(b.admits(DataType::Int64));
        assert!(!b.admits(DataType::Date));
        assert!(!b.admits(DataType::Float64));
        assert_eq!(b.len(), 2);
        assert!(!b.is_empty());
        // Unchecked decoded bands: refused by `admits`, and `band_of` never panics.
        let many = Bands::decoded(ints(&(0..300).collect::<Vec<_>>()));
        assert!(!many.admits(DataType::Int64));
        assert_eq!(many.band_of(&Value::Int64(1_000)), 255);
        assert!(!Bands::decoded(ints(&[3, 1])).admits(DataType::Int64));
    }

    #[test]
    fn band_of_at_below_and_above_every_bound() {
        let b = Bands::new(DataType::Int64, ints(&[1, 10, 100])).unwrap();
        for (v, band) in [
            (i64::MIN, 0),
            (0, 0),
            (1, 1),
            (9, 1),
            (10, 2),
            (99, 2),
            (100, 3),
            (i64::MAX, 3),
        ] {
            assert_eq!(b.band_of(&Value::Int64(v)), band, "{v}");
        }
        assert_eq!(b.band_value(&Value::Int64(50)), Value::Int64(2));
        let date = |d: i32| Value::date_days(d).unwrap();
        let dates = Bands::new(DataType::Date, vec![date(10), date(20)]).unwrap();
        assert_eq!(
            [9, 10, 19, 20, 21].map(|d| dates.band_of(&date(d))),
            [0, 1, 1, 2, 2]
        );
        let ts = |m: i64| Value::timestamp_micros(m).unwrap();
        let stamps = Bands::new(DataType::Timestamp, vec![ts(-5), ts(5)]).unwrap();
        assert_eq!(
            [-6, -5, 0, 5, 6].map(|m| stamps.band_of(&ts(m))),
            [0, 1, 1, 2, 2]
        );
        let money = DataType::decimal(14, 2).unwrap();
        let d = |units: i64| Value::decimal(units, 2).unwrap();
        let prices = Bands::new(money, vec![d(1_000), d(2_000)]).unwrap();
        assert_eq!(
            [-1, 999, 1_000, 1_999, 2_000].map(|u| prices.band_of(&d(u))),
            [0, 0, 1, 1, 2]
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..nexdb_model::seed::proptest_config() })]
        /// `band_of` equals a linear count of the bounds `≤ v`, for each bandable type.
        #[test]
        fn band_of_equals_a_linear_search(
            mut raw in proptest::collection::btree_set(-1_000i64..1_000, 1..40),
            probes in proptest::collection::vec(-1_100i64..1_100, 1..40),
            kind in 0u8..4,
        ) {
            // A `BTreeSet` iterates in ascending order.
            let sorted: Vec<i64> = std::mem::take(&mut raw).into_iter().collect();
            let (ty, of): (DataType, fn(i64) -> Value) = match kind {
                0 => (DataType::Int64, Value::Int64),
                1 => (DataType::decimal(9, 3).unwrap(), |u| Value::decimal(u, 3).unwrap()),
                2 => (DataType::Date, |d| Value::date_days(i32::try_from(d).unwrap()).unwrap()),
                _ => (DataType::Timestamp, |m| Value::timestamp_micros(m).unwrap()),
            };
            let bands = Bands::new(ty, sorted.iter().map(|v| of(*v)).collect()).unwrap();
            for p in probes {
                let linear = sorted.iter().filter(|b| **b <= p).count();
                prop_assert_eq!(usize::from(bands.band_of(&of(p))), linear);
            }
        }
    }
}
