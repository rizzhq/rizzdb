//! Numeric bands (docs/internals/indexes-and-segments.md): fixed, strictly ascending bounds of one column type,
//! so a bitmap position can index the band number of a value instead of the value.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{DataType, Error, Result, Value};

/// Most bounds of a band definition: bands `0..=255` fit a `u8`.
pub const MAX_BAND_BOUNDS: usize = 255;

/// Strictly ascending bounds of one type (`Int64`, `Decimal`, `Date` or `Timestamp`; docs/internals/indexes-and-segments.md
/// decision 3). `Value` order is SQL order for these types (docs/internals/sql-and-types.md).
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
    /// the column's scale, within its precision).
    pub fn new(ty: DataType, bounds: Vec<Value>) -> Result<Self> {
        let bands = Self { bounds };
        bands.check(ty)?;
        Ok(bands)
    }

    /// Bands decoded from the log or a file, with the rules that need no column type: 1 to
    /// [`MAX_BAND_BOUNDS`] values of one `Value` variant, strictly ascending in `Value` order
    /// (the order [`Bands::new`] checks). Every list `new` accepts is accepted. The typed rules
    /// (a bandable type, values it admits) stay with the catalog's check of the decoded
    /// definition ([`IndexDef::validate`](crate::IndexDef::validate), with [`Bands::admits`]).
    /// Public because the decoders live in other crates.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` naming the broken rule; a decoder maps it to its corruption error.
    pub fn from_decoded(bounds: Vec<Value>) -> Result<Self> {
        let bands = Self { bounds };
        bands.check_count()?;
        let first = core::mem::discriminant(&bands.bounds[0]);
        if let Some(b) = bands
            .bounds
            .iter()
            .find(|b| core::mem::discriminant(*b) != first)
        {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "band bounds must be of one variant: {:?} then {b:?}",
                    bands.bounds[0]
                ),
            });
        }
        bands.check_ascending()?;
        Ok(bands)
    }

    /// The bounds, ascending.
    pub fn bounds(&self) -> &[Value] {
        &self.bounds
    }

    /// The number of bounds, so the bands are `0..=len()`.
    pub fn len(&self) -> usize {
        self.bounds.len()
    }

    /// Never true (one bound at least, by [`Bands::new`] and [`Bands::from_decoded`]).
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
        // At most 255 bounds, by both constructors.
        u8::try_from(band).unwrap_or(u8::MAX)
    }

    /// The band of `v` as the `Value` a banded position stores (`Value::Int64`).
    pub fn band_value(&self, v: &Value) -> Value {
        Value::Int64(i64::from(self.band_of(v)))
    }

    fn check(&self, ty: DataType) -> Result<()> {
        let invalid = |message: String| {
            Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message,
            })
        };
        if !ty.is_bandable() {
            return invalid(format!(
                "a banded column must be Int64, Decimal, Date or Timestamp, not {ty:?}"
            ));
        }
        self.check_count()?;
        if let Some(b) = self.bounds.iter().find(|b| !ty.admits(b)) {
            return invalid(format!("band bound {b:?} is not a value of {ty:?}"));
        }
        self.check_ascending()
    }

    fn check_count(&self) -> Result<()> {
        if self.bounds.is_empty() || self.bounds.len() > MAX_BAND_BOUNDS {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "bands have 1 to {MAX_BAND_BOUNDS} bounds, not {}",
                    self.bounds.len()
                ),
            });
        }
        Ok(())
    }

    fn check_ascending(&self) -> Result<()> {
        if let Some(w) = self.bounds.windows(2).find(|w| w[0] >= w[1]) {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "band bounds must be strictly ascending: {:?} then {:?}",
                    w[0], w[1]
                ),
            });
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
            Err(Error::InvalidSchema { message, .. }) => message,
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
        let d = |units: i128, scale: u8| Value::decimal(units, scale).unwrap();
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
    }

    /// Decoded bounds are 1 to 255 strictly ascending values of one variant; the typed rules
    /// stay with [`Bands::admits`].
    #[test]
    fn from_decoded_checks_count_order_and_variant() {
        let all: Vec<i64> = (0..256).collect();
        for bad in [
            Vec::new(),
            ints(&all),
            ints(&[3, 1]),
            ints(&[1, 1]),
            ints(&[1, 2, 2]),
            vec![Value::Int64(1), Value::text("a")],
            vec![Value::Null, Value::Int64(1)],
            vec![Value::Int64(1), Value::date_days(2).unwrap()],
        ] {
            assert!(Bands::from_decoded(bad.clone()).is_err(), "{bad:?}");
        }
        assert!(message(Bands::from_decoded(Vec::new())).contains("1 to 255"));
        assert!(message(Bands::from_decoded(ints(&all))).contains("1 to 255"));
        assert!(message(Bands::from_decoded(ints(&[1, 1]))).contains("ascending"));
        let mixed = vec![Value::Int64(1), Value::text("a")];
        assert!(message(Bands::from_decoded(mixed)).contains("one variant"));
        assert_eq!(
            Bands::from_decoded(ints(&all[..255])).unwrap(),
            Bands::new(DataType::Int64, ints(&all[..255])).unwrap()
        );
        // Type-free: a list of one variant that no bandable column admits decodes, and the
        // catalog's typed check refuses it.
        let text = Bands::from_decoded(vec![Value::text("a"), Value::text("b")]).unwrap();
        assert!(!text.admits(DataType::Int64));
        let money = |units: i128, scale: u8| Value::decimal(units, scale).unwrap();
        let scales = Bands::from_decoded(vec![money(1, 1), money(2, 2)]).unwrap();
        assert!(!scales.admits(DataType::decimal(9, 2).unwrap()));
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
        let d = |units: i128| Value::decimal(units, 2).unwrap();
        let prices = Bands::new(money, vec![d(1_000), d(2_000)]).unwrap();
        assert_eq!(
            [-1, 999, 1_000, 1_999, 2_000].map(|u| prices.band_of(&d(u))),
            [0, 0, 1, 1, 2]
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]
        /// `band_of` equals a linear count of the bounds `≤ v`, for each bandable type.
        #[test]
        fn band_of_equals_a_linear_search(
            mut raw in proptest::collection::btree_set(-1_000i64..1_000, 1..40),
            probes in proptest::collection::vec(-1_100i64..1_100, 1..40),
            kind in 0u8..4,
        ) {
            // A `BTreeSet` iterates in ascending order.
            let sorted: Vec<i64> = core::mem::take(&mut raw).into_iter().collect();
            let (ty, of): (DataType, fn(i64) -> Value) = match kind {
                0 => (DataType::Int64, Value::Int64),
                1 => (DataType::decimal(9, 3).unwrap(), |u| Value::decimal(i128::from(u), 3).unwrap()),
                2 => (DataType::Date, |d| Value::date_days(i32::try_from(d).unwrap()).unwrap()),
                _ => (DataType::Timestamp, |m| Value::timestamp_micros(m).unwrap()),
            };
            let bands = Bands::new(ty, sorted.iter().map(|v| of(*v)).collect()).unwrap();
            // Every list the checked constructor accepts decodes to the same bands.
            prop_assert_eq!(&Bands::from_decoded(bands.bounds().to_vec()).unwrap(), &bands);
            for p in probes {
                let linear = sorted.iter().filter(|b| **b <= p).count();
                prop_assert_eq!(usize::from(bands.band_of(&of(p))), linear);
            }
        }
    }
}
