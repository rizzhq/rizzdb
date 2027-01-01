use super::decimal::{div_rem_u256_by_u128, mul_u128_wide, u256_add};
use super::temporal::MICROS_PER_DAY;
use super::*;
use crate::value::Json;
use proptest::prelude::*;

fn dec(p: u8, s: u8) -> DataType {
    DataType::decimal(p, s).unwrap()
}

#[test]
fn decimal_type_bounds() {
    assert!(matches!(
        DataType::decimal(0, 0),
        Err(Error::InvalidParameterValue { .. })
    ));
    assert!(matches!(
        DataType::decimal(39, 0),
        Err(Error::InvalidParameterValue { .. })
    ));
    assert!(matches!(
        DataType::decimal(4, 5),
        Err(Error::InvalidParameterValue { .. })
    ));
    assert_eq!(
        dec(18, 18),
        DataType::Decimal {
            precision: 18,
            scale: 18
        }
    );
    assert_eq!(dec(18, 18).physical(), PhysicalType::I64);
    assert_eq!(dec(19, 0).physical(), PhysicalType::I128);
    assert_eq!(dec(38, 38).physical(), PhysicalType::I128);
    assert!(
        !DataType::Decimal {
            precision: 3,
            scale: 4
        }
        .is_valid()
    );
    assert!(
        !DataType::Decimal {
            precision: 39,
            scale: 0
        }
        .is_valid()
    );
    assert_eq!(std::mem::size_of::<Decimal>(), 17);
    assert_eq!(std::mem::size_of::<Value>(), 24);
    assert!(DataType::Date.is_valid() && dec(1, 0).is_valid() && dec(38, 10).is_valid());
}

/// A decimal of a scale above 38 (which only `Value::from_physical` builds, unchecked in
/// release, for a hand-built invalid type) displays instead of indexing `POW10` out of bounds;
/// its integer part is 0, as every `i128` is below `10^39`. In a release build the value is
/// read back through `from_physical` too (a debug build refuses it there).
#[test]
fn a_decimal_of_a_scale_above_38_displays() {
    let at = |units: i128, scale| Decimal::from_raw(scale, units).to_string();
    assert_eq!(at(5, 39), format!("0.{}5", "0".repeat(38)));
    assert_eq!(at(-5, 39), format!("-0.{}5", "0".repeat(38)));
    assert_eq!(
        at(i128::MIN, 39),
        "-0.170141183460469231731687303715884105728"
    );
    assert_eq!(at(0, 40), format!("0.{}", "0".repeat(40)));
    assert_eq!(at(7, 255), format!("0.{}7", "0".repeat(254)));
    // Valid scales are unchanged.
    assert_eq!(at(-123_456, 3), "-123.456");
    assert_eq!(at(i128::from(MAX_NARROW_UNITS), 18), "0.999999999999999999");
    assert_eq!(at(MAX_UNITS, 38), format!("0.{}", "9".repeat(38)));
    if !cfg!(debug_assertions) {
        let t = DataType::Decimal {
            precision: 39,
            scale: 39,
        };
        let Value::Decimal(d) = Value::from_physical(t, Physical::I128(5)) else {
            panic!("not a decimal")
        };
        assert_eq!(d.to_string(), format!("0.{}5", "0".repeat(38)));
    }
}

/// A `Decimal` type built by hand outside `1 ≤ p ≤ 38`, `s ≤ p` (the variant's fields are
/// public) admits no value and has no integer range, and the public functions over it return
/// their errors instead of indexing `POW10` out of bounds.
#[test]
fn an_invalid_decimal_type_panics_nowhere() {
    use crate::{Bands, Column, ColumnId, Key, ValueRange};
    use std::ops::Bound;
    let invalid = |precision, scale| DataType::Decimal { precision, scale };
    // The `f64` path of an invalid scale.
    assert!((invalid(39, 39).avg_finish(10, 2) - 5e-39).abs() < 1e-53);
    for t in [
        invalid(39, 0),
        invalid(255, 255),
        invalid(0, 0),
        invalid(4, 5),
    ] {
        let DataType::Decimal { scale, .. } = t else {
            unreachable!()
        };
        let v = Value::decimal(0, scale.min(MAX_DECIMAL_PRECISION)).unwrap();
        assert!(!t.is_valid() && !t.admits(&v), "{t:?}");
        assert_eq!(t.i64_range(), None, "{t:?}");
        assert_eq!(t.i128_range(), None, "{t:?}");
        assert_eq!(Value::try_from_physical(t, Physical::I64(0)), None);
        assert_eq!(Value::try_from_physical(t, Physical::I128(0)), None);
        assert!(matches!(
            Key::encode_typed(&[t], std::slice::from_ref(&v)),
            Err(Error::TypeMismatch { .. })
        ));
        assert!(Bands::new(t, vec![v.clone()]).is_err(), "{t:?}");
        let range = ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(v.clone()),
            upper: Bound::Unbounded,
        };
        assert!(range.validate(t).is_err(), "{t:?}");
        assert_eq!(range.i64_bounds(t), None, "{t:?}");
        assert_eq!(range.i128_bounds(t), None, "{t:?}");
        assert!(t.avg_finish(10, 2).is_finite(), "{t:?}");
        // `Column::push` keeps its documented debug check of the value against the type.
        let mut column = Column::empty(t);
        column.push(&Value::Null);
        let push = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| column.push(&v)));
        if cfg!(debug_assertions) {
            let message = push.unwrap_err();
            let message = message.downcast_ref::<String>().unwrap();
            assert!(message.contains("is not a Decimal"), "{message}");
        } else {
            assert!(push.is_ok());
        }
    }
}

#[test]
fn admits_boundaries() {
    let t = dec(4, 2);
    assert!(t.admits(&Value::decimal(9_999, 2).unwrap()));
    assert!(t.admits(&Value::decimal(-9_999, 2).unwrap()));
    assert!(!t.admits(&Value::decimal(10_000, 2).unwrap()));
    assert!(!t.admits(&Value::decimal(-10_000, 2).unwrap()));
    assert!(!t.admits(&Value::decimal(1, 3).unwrap()), "scale mismatch");
    assert!(!t.admits(&Value::Int64(1)));
    assert!(!t.admits(&Value::Null));
    let narrow_max = i128::from(MAX_NARROW_UNITS);
    assert!(dec(18, 0).admits(&Value::decimal(narrow_max, 0).unwrap()));
    assert!(!dec(18, 0).admits(&Value::decimal(narrow_max + 1, 0).unwrap()));
    assert!(dec(19, 0).admits(&Value::decimal(narrow_max + 1, 0).unwrap()));
    let max = MAX_UNITS;
    assert!(dec(38, 0).admits(&Value::decimal(max, 0).unwrap()));
    assert!(dec(38, 0).admits(&Value::decimal(-max, 0).unwrap()));
    assert!(Value::decimal(max + 1, 0).is_err());
    assert!(Value::decimal(-max - 1, 0).is_err());
    assert!(Value::decimal(0, 39).is_err());
    assert!(DataType::Date.admits(&Value::Date(Date::MIN)));
    assert!(DataType::Date.admits(&Value::Date(Date::MAX)));
    assert!(Value::date_days(Date::MIN.days() - 1).is_err());
    assert!(Value::date_days(Date::MAX.days() + 1).is_err());
    assert!(Value::timestamp_micros(TimestampMicros::MIN.micros() - 1).is_err());
    assert!(Value::timestamp_micros(TimestampMicros::MAX.micros() + 1).is_err());
    assert!(DataType::Timestamp.admits(&Value::Timestamp(TimestampMicros::MAX)));
    assert!(!DataType::Timestamp.admits(&Value::Date(Date::MAX)));
    assert!(!DataType::Int64.admits(&Value::Date(Date::MAX)));
}

#[test]
fn known_dates() {
    for (y, m, d, days) in [
        (1970, 1, 1, 0),
        (1969, 12, 31, -1),
        (2000, 2, 29, 11_016),
        (2000, 3, 1, 11_017),
        (1900, 3, 1, -25_508),
        (2024, 10, 4, 20_000),
        (1, 1, 1, -719_162),
        (9999, 12, 31, 2_932_896),
    ] {
        let date = Date::from_ymd(y, m, d).unwrap();
        assert_eq!(date.days(), days, "{y}-{m}-{d}");
        assert_eq!(date.ymd(), (y, m, d));
    }
    assert!(
        Date::from_ymd(1900, 2, 29).is_err(),
        "1900 is not a leap year"
    );
    assert!(Date::from_ymd(2023, 2, 29).is_err());
    assert!(Date::from_ymd(2024, 2, 29).is_ok());
    assert!(Date::from_ymd(2024, 4, 31).is_err());
    assert!(Date::from_ymd(0, 12, 31).is_err());
    assert!(Date::from_ymd(10_000, 1, 1).is_err());
    assert!(Date::from_ymd(2024, 13, 1).is_err());
    assert!(Date::from_ymd(2024, 1, 0).is_err());
}

#[test]
fn display_and_parse() {
    for (text, scale, units) in [
        ("12.50", 2, 1_250i128),
        ("-12.50", 2, -1_250),
        ("0.05", 2, 5),
        ("-0.05", 2, -5),
        ("7", 0, 7),
        ("0.000000000000000001", 18, 1),
        (
            "12345678901234567890.12345",
            5,
            1_234_567_890_123_456_789_012_345,
        ),
        (
            "-1234567890123456789012345678.0123456789",
            10,
            -12_345_678_901_234_567_890_123_456_780_123_456_789,
        ),
        ("0.00000000000000000000000000000000000001", 38, 1),
    ] {
        let d = Decimal::parse(text, scale).unwrap();
        assert_eq!((d.units(), d.scale()), (units, scale));
        assert_eq!(d.to_string(), text);
    }
    assert_eq!(Decimal::parse("12.5", 2).unwrap().units(), 1_250);
    assert_eq!(Decimal::parse("+3", 1).unwrap().units(), 30);
    assert_eq!(Decimal::parse(".5", 1).unwrap().units(), 5);
    assert_eq!(Decimal::parse("1e3", 2).unwrap().units(), 100_000);
    for bad in [
        "", "-", ".", "1.", "1.234", "1e", "1e+a", "--1", " 1", "1,5",
    ] {
        assert!(Decimal::parse(bad, 2).is_err(), "{bad:?}");
    }
    // 19 digits succeeds now; 39 digits fails.
    assert_eq!(
        Decimal::parse("1000000000000000000", 0).unwrap().units(),
        1_000_000_000_000_000_000
    );
    assert!(
        Decimal::parse(&format!("1{}", "0".repeat(38)), 0).is_err(),
        "39 digits"
    );
    assert_eq!(dec(4, 2).parse_value("12.50"), Value::decimal(1_250, 2));
    assert!(
        dec(3, 2).parse_value("12.50").is_err(),
        "above the precision"
    );
    assert_eq!(
        dec(25, 5).parse_value("12345678901234567890.12345"),
        Value::decimal(1_234_567_890_123_456_789_012_345, 5)
    );
    assert_eq!(
        DataType::Date.parse_value("2024-10-04"),
        Value::date_days(20_000)
    );
    let ts = DataType::Timestamp
        .parse_value("2024-10-04T12:00:00.000001")
        .unwrap();
    assert_eq!(
        ts,
        Value::timestamp_micros(20_000 * MICROS_PER_DAY + 12 * 3_600_000_000 + 1).unwrap()
    );
    let Value::Timestamp(t) = ts else { panic!() };
    assert_eq!(t.to_string(), "2024-10-04T12:00:00.000001");
    assert_eq!(
        TimestampMicros::parse("2024-10-04T12:00:00.5")
            .unwrap()
            .micros()
            % 1_000_000,
        500_000
    );
    assert_eq!(TimestampMicros::MIN.to_string(), "0001-01-01T00:00:00");
    assert_eq!(
        TimestampMicros::MAX.to_string(),
        "9999-12-31T23:59:59.999999"
    );
    assert_eq!(Date::MIN.to_string(), "0001-01-01");
    assert_eq!(
        TimestampMicros::parse("2024-10-04 12:00:00").unwrap(),
        TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
    );
    assert_eq!(
        TimestampMicros::parse("2024-10-04T12:00:00.5Z").unwrap(),
        TimestampMicros::parse("2024-10-04T12:00:00.5").unwrap()
    );
    assert_eq!(
        TimestampMicros::parse("2024-10-04 12:00:00+00:00").unwrap(),
        TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
    );
    assert_eq!(
        TimestampMicros::parse("2024-10-04 12:00:00+00").unwrap(),
        TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
    );
    for bad in [
        "2024-10-04",
        "2024-10-04T24:00:00",
        "2024-10-04T12:60:00",
        "2024-10-04T12:00:00.",
        "2024-10-04T12:00:00.1234567",
        "2024-10-04T12:00:00+02:00",
        "2024-10-04X12:00:00",
    ] {
        assert!(TimestampMicros::parse(bad).is_err(), "{bad:?}");
    }
    for bad in ["2024-1-04", "2024/10/04", "+024-10-04", "2024-10-4x"] {
        assert!(Date::parse(bad).is_err(), "{bad:?}");
    }
    assert_eq!(DataType::Int64.parse_value("-3"), Ok(Value::Int64(-3)));
    assert_eq!(DataType::Bool.parse_value("true"), Ok(Value::Bool(true)));
    assert!(DataType::Bool.parse_value("yes").is_err());
    assert_eq!(DataType::Text.parse_value("x"), Ok(Value::text("x")));
}

#[test]
fn predicates_and_comparability() {
    let all = [
        DataType::Int64,
        DataType::Float64,
        DataType::Bool,
        DataType::Text,
        DataType::Json,
        dec(12, 2),
        dec(25, 5),
        DataType::Date,
        DataType::Timestamp,
    ];
    let keys: Vec<_> = all.iter().filter(|t| t.is_key_type()).collect();
    assert_eq!(keys.len(), 7);
    assert!(all.iter().all(|t| t.is_key_type() == t.is_index_type()));
    assert_eq!(all.iter().filter(|t| t.is_orderable()).count(), 8);
    assert!(DataType::comparable(dec(12, 2), dec(14, 2)));
    assert!(DataType::comparable(dec(12, 2), dec(25, 2)));
    assert!(!DataType::comparable(dec(12, 2), dec(12, 3)));
    assert!(DataType::comparable(
        dec(12, 2),
        DataType::of_literal(&Value::decimal(5, 2).unwrap()).unwrap()
    ));
    assert!(!DataType::comparable(DataType::Date, DataType::Timestamp));
    assert!(!DataType::comparable(DataType::Int64, DataType::Date));
    assert_eq!(DataType::of_literal(&Value::Null), None);
    assert_eq!(
        DataType::of_literal(&Value::Int64(1)),
        Some(DataType::Int64)
    );
    assert_eq!(
        DataType::of_literal(&Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap()),
        Some(dec(38, 5))
    );
    for t in all {
        match t {
            DataType::Decimal { precision, .. } if precision > MAX_NARROW_DECIMAL_PRECISION => {
                assert_eq!(t.physical(), PhysicalType::I128);
            }
            DataType::Int64 | DataType::Decimal { .. } | DataType::Date | DataType::Timestamp => {
                assert_eq!(t.physical(), PhysicalType::I64)
            }
            _ => assert!(!matches!(
                t.physical(),
                PhysicalType::I64 | PhysicalType::I128
            )),
        }
    }
}

#[test]
fn aggregate_types_and_finishers() {
    assert_eq!(dec(4, 2).sum_type(), Some(dec(18, 2)));
    assert_eq!(dec(25, 5).sum_type(), Some(dec(38, 5)));
    assert_eq!(dec(4, 2).avg_type(), Some(dec(38, 16)));
    assert_eq!(dec(30, 2).avg_type(), Some(dec(38, 10)));
    assert_eq!(dec(38, 20).avg_type(), Some(dec(38, 20)));
    assert_eq!(dec(25, 5).avg_type(), Some(dec(38, 16)));
    assert_eq!(DataType::Date.sum_type(), None);
    assert_eq!(DataType::Timestamp.avg_type(), None);
    assert_eq!(DataType::Int64.sum_type(), Some(DataType::Int64));
    assert_eq!(DataType::Text.avg_type(), None);
    assert_eq!(
        dec(4, 2).sum_finish(1_250),
        Ok(Value::decimal(1_250, 2).unwrap())
    );
    assert_eq!(
        dec(4, 2).sum_finish(i128::from(MAX_NARROW_UNITS) + 1),
        Err(Error::NumericOverflow)
    );
    assert_eq!(
        dec(25, 5).sum_finish(MAX_UNITS),
        Ok(Value::decimal(MAX_UNITS, 5).unwrap())
    );
    assert_eq!(
        dec(25, 5).sum_finish(MAX_UNITS + 1),
        Err(Error::NumericOverflow)
    );
    assert_eq!(
        DataType::Int64.sum_finish(i128::from(i64::MAX) + 1),
        Err(Error::NumericOverflow)
    );
    assert_eq!(DataType::Int64.sum_finish(-3), Ok(Value::Int64(-3)));
    assert!((dec(4, 2).avg_finish(1_000, 4) - 2.5).abs() < 1e-12);
    assert!((dec(38, 38).avg_finish(POW10[38] - 1, 2) - 0.5).abs() < 1e-12);
    assert!((DataType::Int64.avg_finish(7, 2) - 3.5).abs() < 1e-12);
    let avg_col = dec(38, 2)
        .avg_finish_column_i192([(900_719_925_474_099_301_u128, 0, 1, true)])
        .unwrap();
    assert_eq!(
        avg_col.get(0).format_text().as_deref(),
        Some("9007199254740993.01")
    );
    // A narrower input: `max(s, 16)` places, whatever the values.
    let avg_col = dec(18, 2)
        .avg_finish_column_i128([(1_000, 3), (900, 1)])
        .unwrap();
    assert_eq!(avg_col.data_type(), dec(38, 16));
    assert_eq!(
        avg_col.get(0).format_text().as_deref(),
        Some("3.3333333333333333")
    );
    assert_eq!(
        avg_col.get(1).format_text().as_deref(),
        Some("9.0000000000000000")
    );
    let mut avg_acc = AvgAcc::default();
    avg_acc
        .push(&Value::Decimal(
            Decimal::parse("9007199254740993.01", 2).unwrap(),
        ))
        .unwrap();
    assert_eq!(
        avg_acc
            .finish(Some(dec(18, 2)))
            .unwrap()
            .format_text()
            .as_deref(),
        Some("9007199254740993.0100000000000000")
    );
    let a = Decimal::new(5, 2).unwrap();
    assert_eq!(a.checked_add(a), Decimal::new(10, 2).ok());
    assert_eq!(a.checked_add(Decimal::new(5, 1).unwrap()), None);
    let max = Decimal::new(MAX_UNITS, 2).unwrap();
    assert_eq!(max.checked_add(a), None);
}

fn typed_value() -> impl Strategy<Value = (DataType, Value)> {
    prop_oneof![
        (1u8..=38, 0u8..=38, any::<i128>()).prop_map(|(p, s, u)| {
            let s = s.min(p);
            let t = dec(p, s);
            let units = u % POW10[usize::from(p)];
            (t, Value::decimal(units, s).unwrap())
        }),
        (Date::MIN.days()..=Date::MAX.days())
            .prop_map(|d| (DataType::Date, Value::date_days(d).unwrap())),
        (TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros())
            .prop_map(|t| (DataType::Timestamp, Value::timestamp_micros(t).unwrap())),
        any::<i64>().prop_map(|n| (DataType::Int64, Value::Int64(n))),
        any::<bool>().prop_map(|b| (DataType::Bool, Value::Bool(b))),
        "[a-z]{0,4}".prop_map(|s| (DataType::Text, Value::text(&s))),
    ]
}

fn text_of(v: &Value) -> String {
    match v {
        Value::Decimal(d) => d.to_string(),
        Value::Date(d) => d.to_string(),
        Value::Timestamp(t) => t.to_string(),
        Value::Int64(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Text(s) => s.to_string(),
        other => panic!("{other:?}"),
    }
}

/// The limits of `try_from_physical`.
#[test]
fn try_from_physical_limits() {
    let d = dec(3, 1);
    let i = Physical::I64;
    assert_eq!(
        Value::try_from_physical(d, i(999)),
        Value::decimal(999, 1).ok()
    );
    assert_eq!(Value::try_from_physical(d, i(-1000)), None);
    assert_eq!(Value::try_from_physical(d, Physical::I128(999)), None);
    let wide = dec(25, 5);
    assert_eq!(
        Value::try_from_physical(wide, Physical::I128(1_234_567_890_123_456_789_012_345)),
        Value::decimal(1_234_567_890_123_456_789_012_345, 5).ok()
    );
    assert_eq!(
        Value::try_from_physical(wide, Physical::I128(POW10[25])),
        None
    );
    assert_eq!(Value::try_from_physical(wide, i(0)), None);
    let (lo, hi) = (i64::from(Date::MIN.days()), i64::from(Date::MAX.days()));
    assert!(Value::try_from_physical(DataType::Date, i(lo)).is_some());
    assert!(Value::try_from_physical(DataType::Date, i(hi)).is_some());
    assert_eq!(Value::try_from_physical(DataType::Date, i(lo - 1)), None);
    assert_eq!(Value::try_from_physical(DataType::Date, i(hi + 1)), None);
    let (lo, hi) = (TimestampMicros::MIN.micros(), TimestampMicros::MAX.micros());
    assert!(Value::try_from_physical(DataType::Timestamp, i(hi)).is_some());
    assert_eq!(
        Value::try_from_physical(DataType::Timestamp, i(hi + 1)),
        None
    );
    assert_eq!(
        Value::try_from_physical(DataType::Timestamp, i(lo - 1)),
        None
    );
    assert_eq!(
        Value::try_from_physical(DataType::Int64, i(i64::MIN)),
        Some(Value::Int64(i64::MIN))
    );
    assert_eq!(Value::try_from_physical(DataType::Bool, i(1)), None);
    assert_eq!(
        Value::try_from_physical(DataType::Text, Physical::Text("a")),
        Some(Value::text("a"))
    );
    assert_eq!(
        Value::try_from_physical(DataType::Date, Physical::Null),
        Some(Value::Null)
    );
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    #[test]
    fn physical_round_trip((t, v) in typed_value()) {
        prop_assert!(t.admits(&v));
        let p = v.physical_for(t);
        prop_assert_eq!(Value::from_physical(t, p), v.clone());
        prop_assert_eq!(Value::try_from_physical(t, p), Some(v.clone()));
        prop_assert_eq!(t.parse_value(&text_of(&v)), Ok(v));
    }

    /// `try_from_physical` admits exactly the integers that are values of the type (the
    /// storage decoders' check).
    #[test]
    fn try_from_physical_checks_the_range((t, _) in typed_value(), n in any::<i64>(), w in any::<i128>()) {
        let got64 = Value::try_from_physical(t, Physical::I64(n));
        if t.physical() == PhysicalType::I64 {
            prop_assert_eq!(got64.as_ref().is_some_and(|v| t.admits(v)), got64.is_some());
            prop_assert!(got64.is_none_or(|v| v.physical_for(t) == Physical::I64(n)));
        } else {
            prop_assert_eq!(got64, None);
        }
        let got128 = Value::try_from_physical(t, Physical::I128(w));
        if t.physical() == PhysicalType::I128 {
            prop_assert_eq!(got128.as_ref().is_some_and(|v| t.admits(v)), got128.is_some());
            prop_assert!(got128.is_none_or(|v| v.physical_for(t) == Physical::I128(w)));
        } else {
            prop_assert_eq!(got128, None);
        }
    }

    /// Within one type the internal order is the numeric (physical) order.
    #[test]
    fn order_is_numeric((t, a) in typed_value(), b in any::<i128>()) {
        let b = match (t, &a) {
            (DataType::Decimal { precision, scale }, _) => {
                Value::decimal(b % POW10[usize::from(precision)], scale).unwrap()
            }
            (DataType::Date, _) => Value::date_days(
                i32::try_from(
                    b.rem_euclid(i128::from(Date::MAX.days() - Date::MIN.days())),
                )
                .unwrap()
                    + Date::MIN.days(),
            )
            .unwrap(),
            (DataType::Timestamp, _) => Value::timestamp_micros(
                i64::try_from(b.rem_euclid(i128::from(TimestampMicros::MAX.micros()))).unwrap(),
            )
            .unwrap(),
            _ => return Ok(()),
        };
        match (a.physical_for(t), b.physical_for(t)) {
            (Physical::I64(x), Physical::I64(y)) => prop_assert_eq!(a.cmp(&b), x.cmp(&y)),
            (Physical::I128(x), Physical::I128(y)) => prop_assert_eq!(a.cmp(&b), x.cmp(&y)),
            other => panic!("unexpected physical pair: {other:?}"),
        }
        prop_assert!(a.same_type(&b));
    }

    #[test]
    fn date_civil_round_trip(days in Date::MIN.days()..=Date::MAX.days()) {
        let d = Date::from_days(days).unwrap();
        let (y, m, dd) = d.ymd();
        prop_assert_eq!(Date::from_ymd(y, m, dd), Ok(d));
        prop_assert_eq!(Date::parse(&d.to_string()), Ok(d));
    }

    /// Exact 256-bit multiply-then-divide identity: `(a * b + r) / b == a` with remainder `r`.
    #[test]
    fn u256_mul_div_round_trip(a in any::<u128>(), b in 1u128..=u128::MAX, r_raw in any::<u128>()) {
        let r = r_raw % b;
        let prod = mul_u128_wide(a, b);
        let sum = u256_add(prod, (0, r));
        let (q_hi, q_lo, rem) = div_rem_u256_by_u128(sum.0, sum.1, b);
        prop_assert_eq!(q_hi, 0);
        prop_assert_eq!(q_lo, a);
        prop_assert_eq!(rem, r);
    }
}

#[test]
fn decimal_arithmetic_and_rounding() {
    let d = |s: &str, sc: u8| Decimal::parse(s, sc).unwrap();
    assert_eq!(
        d("12.50", 2)
            .checked_add_mixed(d("0.125", 3))
            .unwrap()
            .to_string(),
        "12.625"
    );
    assert_eq!(
        d("12.50", 2)
            .checked_sub_mixed(d("20.0", 1))
            .unwrap()
            .to_string(),
        "-7.50"
    );
    assert_eq!(
        d("0.10", 2)
            .checked_mul_mixed(d("0.20", 2))
            .unwrap()
            .to_string(),
        "0.0200"
    );
    // Scale sum 20 <= 38 is exact; scale sum > 38 rounds half away from zero to 38 digits.
    assert_eq!(
        d("0.1234567890", 10)
            .checked_mul_mixed(d("0.1234567890", 10))
            .unwrap()
            .to_string(),
        "0.01524157875019052100"
    );
    assert_eq!(
        d("0.00000000000000000005", 20)
            .checked_mul_mixed(d("0.00000000000000000010", 20))
            .unwrap()
            .to_string(),
        "0.00000000000000000000000000000000000001"
    );
    // 25-digit and 38-digit exact arithmetic.
    assert_eq!(
        d("12345678901234567890.12345", 5)
            .checked_add_mixed(d("0.87655", 5))
            .unwrap()
            .to_string(),
        "12345678901234567891.00000"
    );
    assert_eq!(
        d("10000000000000000000", 0)
            .checked_mul_mixed(d("1000000000000000000", 0))
            .unwrap()
            .to_string(),
        "10000000000000000000000000000000000000"
    );
    // PG select_div_scale: large integer quotient keeps dividend scale (2).
    assert_eq!(
        d("100000000000000000000000000000.00", 2)
            .checked_div_mixed(d("4", 0))
            .unwrap()
            .to_string(),
        "25000000000000000000000000000.00"
    );
    // Exact cmp_mixed at 38-digit extremes without intermediate overflow.
    assert_eq!(
        d(&"9".repeat(38), 0).cmp_mixed(d(&format!("0.{}", "9".repeat(38)), 38)),
        std::cmp::Ordering::Greater
    );
    assert_eq!(
        d("12345678901234567890.12345", 5).cmp_mixed(d("12345678901234567890.1234500000", 10)),
        std::cmp::Ordering::Equal
    );
    // PG select_div_scale division scales: 10.00/3 -> scale 16, 2.00/3 -> scale 20.
    assert_eq!(
        d("10.00", 2)
            .checked_div_mixed(d("3", 0))
            .unwrap()
            .to_string(),
        "3.3333333333333333"
    );
    assert_eq!(
        d("2.00", 2)
            .checked_div_mixed(d("3", 0))
            .unwrap()
            .to_string(),
        "0.66666666666666666667"
    );
    assert_eq!(
        d("-2.00", 2)
            .checked_div_mixed(d("3", 0))
            .unwrap()
            .to_string(),
        "-0.66666666666666666667"
    );
    assert_eq!(
        d("1.00", 2)
            .checked_div_mixed(d("3", 0))
            .unwrap()
            .checked_mul_mixed(d("30000", 0))
            .unwrap()
            .round_to_scale(2)
            .unwrap()
            .to_string(),
        "10000.00"
    );
    // Assignment rounding half away from zero + 22003 overflow on integer carry.
    assert_eq!(
        Decimal::parse_rounded("1.005", 6, 2).unwrap().to_string(),
        "1.01"
    );
    assert_eq!(
        Decimal::parse_rounded("-1.005", 6, 2).unwrap().to_string(),
        "-1.01"
    );
    assert_eq!(
        Decimal::parse_rounded("0.005", 6, 2).unwrap().to_string(),
        "0.01"
    );
    assert_eq!(
        Decimal::parse_rounded("-0.005", 6, 2).unwrap().to_string(),
        "-0.01"
    );
    assert_eq!(
        Decimal::parse_rounded("1.004999999999999", 6, 2)
            .unwrap()
            .to_string(),
        "1.00"
    );
    assert_eq!(
        Decimal::parse_rounded("9.995", 3, 2),
        Err(Error::NumericOverflow)
    );
    assert_eq!(
        Decimal::parse_rounded("-9.995", 3, 2),
        Err(Error::NumericOverflow)
    );
    // Scientific-notation Decimal parsing (e.g. Python Decimal('1E-7'), Decimal('4E+8')).
    assert_eq!(
        Decimal::parse_untyped("1E-7").unwrap().to_string(),
        "0.0000001"
    );
    assert_eq!(
        Decimal::parse_untyped("6.96E-12").unwrap().to_string(),
        "0.00000000000696"
    );
    assert_eq!(
        Decimal::parse_untyped("4E+8").unwrap().to_string(),
        "400000000"
    );
    assert_eq!(
        Decimal::parse_untyped("-1.521E+15").unwrap().to_string(),
        "-1521000000000000"
    );
    assert_eq!(
        Decimal::parse_rounded("1E-500", 10, 2).unwrap().to_string(),
        "0.00"
    );
    assert_eq!(
        Decimal::parse_rounded("0E+999999", 10, 2)
            .unwrap()
            .to_string(),
        "0.00"
    );
    assert_eq!(
        Decimal::parse_rounded("1E+500", 38, 2),
        Err(Error::NumericOverflow)
    );
    assert!(Decimal::parse_untyped("1E").is_err());
    assert!(Decimal::parse_untyped("1E2E3").is_err());
    assert_eq!(
        d("10.50", 2)
            .checked_rem_mixed(d("3", 0))
            .unwrap()
            .to_string(),
        "1.50"
    );
    assert!(d("1", 0).checked_div_mixed(d("0", 0)).is_err());
    assert!(d("1", 0).checked_rem_mixed(d("0", 0)).is_err());
    assert!(matches!(
        Decimal::new(MAX_UNITS, 0)
            .unwrap()
            .checked_add_mixed(d("1", 0)),
        Err(Error::NumericOverflow)
    ));
    // ROUND half away from zero, FLOOR, CEIL.
    assert_eq!(d("2.50", 2).round(0).unwrap().to_string(), "3");
    assert_eq!(d("-2.50", 2).round(0).unwrap().to_string(), "-3");
    assert_eq!(d("123.456", 3).round(2).unwrap().to_string(), "123.46");
    assert_eq!(d("125.4", 1).round(-1).unwrap().to_string(), "130");
    assert_eq!(d("1.23", 2).round(i64::MIN).unwrap().to_string(), "0");
    assert_eq!(d("12.50", 2).floor().unwrap().to_string(), "12");
    assert_eq!(d("-12.50", 2).floor().unwrap().to_string(), "-13");
    assert_eq!(d("12.50", 2).ceil().unwrap().to_string(), "13");
    assert_eq!(d("-12.50", 2).ceil().unwrap().to_string(), "-12");
}

#[test]
fn mixed_numeric_cmp_and_coercion() {
    use std::cmp::Ordering;
    // Exact i64 vs f64 near 2^53 and i64 extremes.
    assert_eq!(
        Value::Int64(9_007_199_254_740_993)
            .sql_cmp_mixed(&Value::float(9_007_199_254_740_992.0))
            .unwrap(),
        Some(Ordering::Greater)
    );
    assert_eq!(
        Value::Int64(1).sql_cmp_mixed(&Value::float(1.5)).unwrap(),
        Some(Ordering::Less)
    );
    assert_eq!(
        Value::Int64(-1).sql_cmp_mixed(&Value::float(-1.5)).unwrap(),
        Some(Ordering::Greater)
    );
    assert_eq!(
        Value::Int64(i64::MIN)
            .sql_cmp_mixed(&Value::float(i64::MIN as f64))
            .unwrap(),
        Some(Ordering::Equal)
    );
    assert_eq!(
        Value::Int64(i64::MAX)
            .sql_cmp_mixed(&Value::float(9_223_372_036_854_775_808.0))
            .unwrap(),
        Some(Ordering::Less)
    );
    // Exact i64 vs Decimal.
    assert_eq!(
        Value::Int64(10)
            .sql_cmp_mixed(&Value::decimal(1000, 2).unwrap())
            .unwrap(),
        Some(Ordering::Equal)
    );
    assert_eq!(
        Value::Int64(10)
            .sql_cmp_mixed(&Value::decimal(1001, 2).unwrap())
            .unwrap(),
        Some(Ordering::Less)
    );
    // Decimal vs Float64.
    assert_eq!(
        Value::decimal(1010, 2)
            .unwrap()
            .sql_cmp_mixed(&Value::float(10.1))
            .unwrap(),
        Some(Ordering::Equal)
    );
    // Numeric promotion lattice in common_type and coerce_to_type.
    assert_eq!(DataType::Int64.common_type(dec(10, 2)), Some(dec(38, 2)));
    assert!(Value::Int64(i64::MAX).coerce_to_type(dec(38, 2)).is_ok());
    assert_eq!(DataType::Int64.common_type(dec(25, 5)), Some(dec(38, 5)));
    assert_eq!(dec(18, 2).common_type(dec(18, 10)), Some(dec(38, 10)));
    assert_eq!(
        DataType::Int64.common_type(DataType::Float64),
        Some(DataType::Float64)
    );
    assert_eq!(
        dec(10, 2).common_type(DataType::Float64),
        Some(DataType::Float64)
    );
    assert_eq!(
        Value::Int64(42).coerce_to_type(dec(10, 2)).unwrap(),
        Value::decimal(4_200, 2).unwrap()
    );
    assert_eq!(
        Value::Int64(42).coerce_to_type(DataType::Float64).unwrap(),
        Value::float(42.0)
    );
    assert_eq!(
        Value::decimal(125, 2)
            .unwrap()
            .coerce_to_type(DataType::Float64)
            .unwrap(),
        Value::float(1.25)
    );
    // Lossless cmp literal coercion preserves pushdown for float_col > 0 and rejects int_col > 1.5.
    assert_eq!(
        Value::Int64(0).try_coerce_cmp_literal(DataType::Float64),
        Some(Value::float(0.0))
    );
    assert_eq!(
        Value::float(1.5).try_coerce_cmp_literal(DataType::Int64),
        None
    );
    assert_eq!(
        Value::float(2.0).try_coerce_cmp_literal(DataType::Int64),
        Some(Value::Int64(2))
    );
    assert_eq!(
        Value::Int64(9_007_199_254_740_993).try_coerce_cmp_literal(DataType::Float64),
        None
    );
}

#[test]
fn date_trunc_and_extract_fields() {
    let ts = TimestampMicros::parse("2024-10-04 15:23:45.123456").unwrap();
    assert_eq!(
        ts.date_trunc("year").unwrap().to_string(),
        "2024-01-01T00:00:00"
    );
    assert_eq!(
        ts.date_trunc("quarter").unwrap().to_string(),
        "2024-10-01T00:00:00"
    );
    assert_eq!(
        ts.date_trunc("month").unwrap().to_string(),
        "2024-10-01T00:00:00"
    );
    // 2024-10-04 is Friday -> ISO week Monday is 2024-09-30.
    assert_eq!(
        ts.date_trunc("week").unwrap().to_string(),
        "2024-09-30T00:00:00"
    );
    assert_eq!(
        ts.date_trunc("hour").unwrap().to_string(),
        "2024-10-04T15:00:00"
    );
    assert_eq!(
        ts.date_trunc("minute").unwrap().to_string(),
        "2024-10-04T15:23:00"
    );
    assert_eq!(ts.extract_field("year").unwrap(), 2024.0);
    assert_eq!(ts.extract_field("quarter").unwrap(), 4.0);
    assert_eq!(ts.extract_field("month").unwrap(), 10.0);
    assert_eq!(ts.extract_field("day").unwrap(), 4.0);
    assert_eq!(ts.extract_field("dow").unwrap(), 5.0);
    assert_eq!(ts.extract_field("isodow").unwrap(), 5.0);
    assert_eq!(ts.extract_field("week").unwrap(), 40.0);
    assert_eq!(ts.extract_field("hour").unwrap(), 15.0);
    assert_eq!(ts.extract_field("minute").unwrap(), 23.0);
    assert!((ts.extract_field("second").unwrap() - 45.123456).abs() < 1e-9);
    assert!(ts.date_trunc("bogus").is_err());
    assert!(ts.extract_field("bogus").is_err());
}

#[test]
fn decimal_parse_untyped_and_cmp_literal_coercion() {
    let d = Decimal::parse_untyped("90071992547409.92").unwrap();
    assert_eq!(d.units(), 9_007_199_254_740_992);
    assert_eq!(d.scale(), 2);

    let d_neg = Decimal::parse_untyped_signed("90071992547409.93", true).unwrap();
    assert_eq!(d_neg.units(), -9_007_199_254_740_993);
    assert_eq!(d_neg.scale(), 2);

    // Leading integer zeros and excess trailing fractional zeros trim losslessly to fit 38 digits.
    let lead = Decimal::parse_untyped(&format!("{}1.50", "0".repeat(40))).unwrap();
    assert_eq!(lead, Decimal::new(150, 2).unwrap());
    let trail = Decimal::parse_untyped(&format!(
        "123456789012345678901234567890.12{}",
        "0".repeat(12)
    ))
    .unwrap();
    assert_eq!(
        trail,
        Decimal::new(12_345_678_901_234_567_890_123_456_789_012_000_000, 8).unwrap()
    );

    // 38-digit positive and negative boundaries succeed; 39 significant digits fail cleanly.
    assert_eq!(
        Decimal::parse_untyped(&format!("{}.99", "9".repeat(36))).unwrap(),
        Decimal::new(MAX_UNITS, 2).unwrap()
    );
    assert_eq!(
        Decimal::parse_untyped(&format!("-{}.99", "9".repeat(36))).unwrap(),
        Decimal::new(-MAX_UNITS, 2).unwrap()
    );
    assert!(Decimal::parse_untyped(&format!("{}.991", "9".repeat(36))).is_err());
    assert!(Decimal::parse_untyped("10.").is_err());

    // Comparison literal coercion: exact Decimal rescaling, lossy returns None, Float64 promotes.
    let dec18_2 = DataType::decimal(18, 2).unwrap();
    assert_eq!(
        Value::decimal(15, 1)
            .unwrap()
            .try_coerce_cmp_literal(dec18_2),
        Some(Value::decimal(150, 2).unwrap())
    );
    assert_eq!(
        Value::decimal(90_071_992_547_409_925, 3)
            .unwrap()
            .try_coerce_cmp_literal(dec18_2),
        None
    );
    assert_eq!(
        Value::decimal(150, 2)
            .unwrap()
            .try_coerce_cmp_literal(DataType::Float64),
        Some(Value::float(1.5))
    );
    assert_eq!(
        Value::decimal(200, 2)
            .unwrap()
            .try_coerce_cmp_literal(DataType::Int64),
        Some(Value::Int64(2))
    );
    assert_eq!(
        Value::decimal(250, 2)
            .unwrap()
            .try_coerce_cmp_literal(DataType::Int64),
        None
    );
}

#[test]
fn value_to_sql_literal_formats_all_types() {
    assert_eq!(Value::Null.to_sql_literal(), "NULL");
    assert_eq!(Value::Bool(true).to_sql_literal(), "TRUE");
    assert_eq!(Value::Bool(false).to_sql_literal(), "FALSE");
    assert_eq!(Value::Int64(42).to_sql_literal(), "42");
    assert_eq!(Value::Int64(-7).to_sql_literal(), "-7");
    assert_eq!(
        Value::Int64(i64::MIN).to_sql_literal(),
        "-9223372036854775808"
    );
    assert_eq!(Value::float(1.5).to_sql_literal(), "1.5e0");
    assert_eq!(Value::float(f64::NAN).to_sql_literal(), "'NaN'");
    assert_eq!(Value::float(f64::INFINITY).to_sql_literal(), "'inf'");
    assert_eq!(Value::float(f64::NEG_INFINITY).to_sql_literal(), "'-inf'");
    assert_eq!(Value::text("it's ok").to_sql_literal(), "'it''s ok'");
    assert_eq!(
        Value::Json(Json::parse("{\"a\":\"b'c\"}").unwrap()).to_sql_literal(),
        "'{\"a\":\"b''c\"}'"
    );
    assert_eq!(Value::decimal(-150, 2).unwrap().to_sql_literal(), "-1.50");
    assert_eq!(
        Value::Date(Date::parse("2026-12-11").unwrap()).to_sql_literal(),
        "'2026-12-11'"
    );
    assert_eq!(
        Value::Timestamp(TimestampMicros::parse("2026-12-11 01:02:03").unwrap()).to_sql_literal(),
        "'2026-12-11T01:02:03'"
    );
    assert_eq!(Value::bytes([0x0a, 0xff]).to_sql_literal(), "'\\x0aff'");
}

#[test]
fn decimal_pg_binary_wire_roundtrip_and_golden_bytes() {
    // Golden PostgreSQL v3 binary NUMERIC encodings verified against PG 16:
    // 12345.67 -> ndigits=3, weight=1, sign=0x0000, dscale=2, digits=[1, 2345, 6700]
    let d = Decimal::parse("12345.67", 2).unwrap();
    let mut wire = Vec::new();
    d.write_pg_binary(&mut wire);
    assert_eq!(
        wire,
        [
            0, 3, // ndigits = 3
            0, 1, // weight = 1
            0, 0, // sign = POS
            0, 2, // dscale = 2
            0, 1, // 1 * 10000^1
            9, 41, // 2345 * 10000^0
            26, 44, // 6700 * 10000^-1
        ]
    );
    assert_eq!(Decimal::decode_pg_binary(&wire).unwrap(), d);

    // 0.00 -> ndigits=0, weight=0, sign=0, dscale=2
    let z = Decimal::parse("0.00", 2).unwrap();
    let mut zw = Vec::new();
    z.write_pg_binary(&mut zw);
    assert_eq!(zw, [0, 0, 0, 0, 0, 0, 0, 2]);
    assert_eq!(Decimal::decode_pg_binary(&zw).unwrap(), z);

    // -10000.00 -> ndigits=1, weight=1, sign=0x4000, dscale=2, digits=[1]
    let neg_t = Decimal::parse("-10000.00", 2).unwrap();
    let mut nw = Vec::new();
    neg_t.write_pg_binary(&mut nw);
    assert_eq!(nw, [0, 1, 0, 1, 0x40, 0, 0, 2, 0, 1]);
    assert_eq!(Decimal::decode_pg_binary(&nw).unwrap(), neg_t);

    // 0.00005 -> ndigits=1, weight=-2, sign=0, dscale=5, digits=[5000]
    let tiny = Decimal::parse("0.00005", 5).unwrap();
    let mut tw = Vec::new();
    tiny.write_pg_binary(&mut tw);
    assert_eq!(tw, [0, 1, 0xFF, 0xFE, 0, 0, 0, 5, 0x13, 0x88]);
    assert_eq!(Decimal::decode_pg_binary(&tw).unwrap(), tiny);

    // Full round-trip across narrow, negative, fractional, and 38-digit extrema.
    for s in [
        "0",
        "0.0000",
        "1",
        "-1",
        "0.1",
        "-0.00000001",
        "12345.67",
        "-90071992547409.92",
        "12345678901234567890.12345",
        "-9876543210987654321098765432.1234567890",
        "99999999999999999999999999999999999999",
        "-99999999999999999999999999999999999999",
        "0.99999999999999999999999999999999999999",
        "-0.00000000000000000000000000000000000001",
    ] {
        let scale = s.split_once('.').map_or(0, |(_, f)| f.len() as u8);
        let dec = Decimal::parse(s, scale).unwrap();
        let v = Value::Decimal(dec);
        let bytes = v.pg_binary().unwrap();
        let mut streamed = Vec::new();
        assert!(v.write_pg_binary(&mut streamed));
        assert_eq!(bytes, streamed);
        assert_eq!(
            DataType::decode_pg_binary_oid(1700, &bytes)
                .unwrap()
                .unwrap(),
            v,
            "OID 1700 roundtrip failed for {s}"
        );
        assert_eq!(
            DataType::decimal(38, dec.scale())
                .unwrap()
                .decode_pg_binary(&bytes)
                .unwrap(),
            v,
            "DataType::Decimal roundtrip failed for {s}"
        );
    }

    // Malformed / non-finite / overflow binary payloads fail cleanly.
    assert!(Decimal::decode_pg_binary(&[0, 0, 0]).is_err()); // truncated
    assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xC0, 0, 0, 0]).is_err()); // NaN
    assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xD0, 0, 0, 0]).is_err()); // +Inf
    assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xF0, 0, 0, 0]).is_err()); // -Inf
    assert!(Decimal::decode_pg_binary(&[0, 1, 0, 0, 0, 0, 0, 0, 0x27, 0x10]).is_err()); // digit 10000
    assert!(matches!(
        Decimal::decode_pg_binary(&[0, 1, 0, 10, 0, 0, 0, 0, 0, 1]),
        Err(Error::NumericOverflow)
    )); // 10^40 > 38 digits
    assert!(matches!(
        Decimal::decode_pg_binary(&[0, 1, 0, 0, 0, 0, 0, 39, 0, 1]),
        Err(Error::NumericOverflow)
    )); // dscale > 38
}

#[test]
fn parse_pg_bool_and_datetime_error_classification() {
    for ok_true in [
        "t", "tr", "tru", "true", "TRUE", " y ", "ye", "yes", "on", "1",
    ] {
        assert!(DataType::parse_pg_bool(ok_true).unwrap(), "{ok_true}");
    }
    for ok_false in [
        "f",
        "fa",
        "fal",
        "fals",
        "false",
        "  FALSE  ",
        "n",
        "no",
        "of",
        "off",
        "0",
    ] {
        assert!(!DataType::parse_pg_bool(ok_false).unwrap(), "{ok_false}");
    }
    for bad in ["", "o", "on_", "off_", "11", "000", "yeah", "nay", "tru e"] {
        assert!(
            matches!(
                DataType::parse_pg_bool(bad),
                Err(Error::InvalidValue { .. })
            ),
            "expected InvalidValue for {bad:?}"
        );
    }

    // Calendar/clock range errors return DatetimeFieldOverflow (22008);
    // syntactic mismatches return InvalidDatetimeFormat (22007).
    assert!(matches!(
        Date::parse("1995-02-29"),
        Err(Error::DatetimeFieldOverflow { .. })
    ));
    assert!(matches!(
        Date::parse("2023-13-01"),
        Err(Error::DatetimeFieldOverflow { .. })
    ));
    assert!(matches!(
        Date::parse("not-a-date"),
        Err(Error::InvalidDatetimeFormat { .. })
    ));
    assert!(matches!(
        TimestampMicros::parse("2023-01-01 25:00:00"),
        Err(Error::DatetimeFieldOverflow { .. })
    ));
    assert!(matches!(
        TimestampMicros::parse("2023-02-29 12:00:00"),
        Err(Error::DatetimeFieldOverflow { .. })
    ));
    assert!(matches!(
        TimestampMicros::parse("garbage"),
        Err(Error::InvalidDatetimeFormat { .. })
    ));
}

#[test]
fn decimal_canonical_key_and_pg_bytea_parsing() {
    let d_zero_0 = Decimal::parse("0", 0).unwrap();
    let d_zero_2 = Decimal::parse("0.00", 2).unwrap();
    assert_eq!(d_zero_0.canonical_key(), (0, 0));
    assert_eq!(d_zero_2.canonical_key(), (0, 0));

    let d_one_0 = Decimal::parse("1", 0).unwrap();
    let d_one_1 = Decimal::parse("1.0", 1).unwrap();
    let d_one_2 = Decimal::parse("1.00", 2).unwrap();
    assert_eq!(d_one_0.canonical_key(), d_one_1.canonical_key());
    assert_eq!(d_one_1.canonical_key(), d_one_2.canonical_key());

    let d_neg_1 = Decimal::parse("-1.5", 1).unwrap();
    let d_neg_3 = Decimal::parse("-1.500", 3).unwrap();
    assert_eq!(d_neg_1.canonical_key(), d_neg_3.canonical_key());
    assert_ne!(
        Decimal::parse("10", 0).unwrap().canonical_key(),
        d_one_0.canonical_key()
    );
    assert_ne!(
        Decimal::parse("1.05", 2).unwrap().canonical_key(),
        Decimal::parse("1.5", 1).unwrap().canonical_key()
    );

    assert_eq!(
        DataType::parse_pg_bytea("\\xdead00ff").unwrap(),
        Value::bytes(vec![0xde, 0xad, 0x00, 0xff])
    );
    assert_eq!(
        DataType::parse_pg_bytea("\\xDEADBEEF").unwrap(),
        Value::bytes(vec![0xde, 0xad, 0xbe, 0xef])
    );
    assert_eq!(
        DataType::parse_pg_bytea("\\x").unwrap(),
        Value::bytes(Vec::new())
    );
    assert_eq!(
        DataType::parse_pg_bytea("a\\\\b\\000c\\377").unwrap(),
        Value::bytes(vec![b'a', b'\\', b'b', 0, b'c', 0xff])
    );
    assert_eq!(
        DataType::parse_pg_bytea("hello").unwrap(),
        Value::bytes(b"hello".to_vec())
    );
    for bad in ["\\x1", "\\xzz", "\\xde ad"] {
        assert!(
            matches!(
                DataType::parse_pg_bytea(bad),
                Err(Error::InvalidParameterValue { .. })
            ),
            "expected InvalidParameterValue (22023) for {bad:?}"
        );
    }
    for bad in ["\\", "\\q", "\\400", "\\00"] {
        assert!(
            matches!(
                DataType::parse_pg_bytea(bad),
                Err(Error::InvalidValue { .. })
            ),
            "expected InvalidValue (22P02) for {bad:?}"
        );
    }
}

#[test]
fn decimal_f64_exact_set_eq_transitivity_and_hash_consistency() {
    use std::cmp::Ordering;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hasher;

    let set_hash = |v: &Value| -> u64 {
        let mut h = DefaultHasher::new();
        v.sql_set_hash(&mut h);
        h.finish()
    };

    // Concrete Round 13 non-transitivity triple: A = 2^53 + 1 (Int64), B = 2^53 + 1 (Decimal),
    // C = 2^53 (Float64). Must satisfy A == B, B != C, A != C and A > C, B > C.
    let a = Value::Int64(9_007_199_254_740_993);
    let b = Value::decimal(9_007_199_254_740_993, 0).unwrap();
    let c = Value::float(9_007_199_254_740_992.0);
    assert!(a.sql_set_eq(&b));
    assert!(!b.sql_set_eq(&c));
    assert!(!a.sql_set_eq(&c));
    assert_eq!(a.sql_order_cmp(&b), Ordering::Equal);
    assert_eq!(b.sql_order_cmp(&c), Ordering::Greater);
    assert_eq!(a.sql_order_cmp(&c), Ordering::Greater);

    // Wide decimal equal to an exact dyadic binary fraction `(2^53 - 1) / 2^20`:
    // 9007199254740991 / 1048576 = 8589934591.99999904632568359375 (exact f64!).
    let exact_dyadic_f = 9_007_199_254_740_991.0_f64 / 1_048_576.0_f64;
    let exact_dyadic_d =
        Value::Decimal(Decimal::parse("8589934591.99999904632568359375", 20).unwrap());
    let exact_dyadic_fv = Value::float(exact_dyadic_f);
    assert!(exact_dyadic_d.sql_set_eq(&exact_dyadic_fv));
    assert_eq!(set_hash(&exact_dyadic_d), set_hash(&exact_dyadic_fv));

    let values = vec![
        Value::float(f64::NEG_INFINITY),
        Value::Decimal(Decimal::parse("-99999999999999999999999999999999999999", 0).unwrap()),
        Value::Int64(i64::MIN),
        Value::float(i64::MIN as f64),
        Value::Int64(-9_007_199_254_740_993),
        Value::decimal(-9_007_199_254_740_993, 0).unwrap(),
        Value::float(-9_007_199_254_740_992.0),
        Value::decimal(-50, 2).unwrap(),
        Value::float(-0.5),
        Value::float(-f64::from_bits(1)),
        Value::float(-0.0),
        Value::Int64(0),
        Value::decimal(0, 4).unwrap(),
        Value::float(0.0),
        Value::float(f64::from_bits(1)),
        Value::Decimal(Decimal::parse("0.00000000000000000000000000000000000001", 38).unwrap()),
        Value::decimal(1, 1).unwrap(),
        Value::float(0.1),
        Value::decimal(5, 1).unwrap(),
        Value::float(0.5),
        Value::decimal(1010, 2).unwrap(),
        Value::float(10.1),
        exact_dyadic_d,
        exact_dyadic_fv,
        Value::Int64(9_007_199_254_740_992),
        Value::decimal(900_719_925_474_099_200, 2).unwrap(),
        c,
        a,
        b,
        Value::Int64(i64::MAX),
        Value::float(9_223_372_036_854_775_808.0),
        Value::Decimal(Decimal::parse("99999999999999999999999999999999999999", 0).unwrap()),
        Value::float(1e39),
        Value::float(f64::INFINITY),
        Value::float(f64::NAN),
    ];

    // Verify reflexivity, symmetry, hash/eq consistency, and total preorder transitivity on
    // every triple.
    for x in &values {
        assert!(x.sql_set_eq(x), "reflexivity failed for {x:?}");
        assert_eq!(x.sql_order_cmp(x), Ordering::Equal);
        for y in &values {
            let eq_xy = x.sql_set_eq(y);
            assert_eq!(eq_xy, y.sql_set_eq(x), "symmetry failed for {x:?}, {y:?}");
            if eq_xy {
                assert_eq!(
                    set_hash(x),
                    set_hash(y),
                    "hash/eq mismatch for {x:?} and {y:?}"
                );
            }
            let ord_xy = x.sql_order_cmp(y);
            assert_eq!(
                ord_xy,
                y.sql_order_cmp(x).reverse(),
                "antisymmetry failed for {x:?}, {y:?}"
            );
            assert_eq!(
                eq_xy,
                ord_xy == Ordering::Equal,
                "sql_set_eq / sql_order_cmp disagreement for {x:?}, {y:?}"
            );
            for z in &values {
                let ord_yz = y.sql_order_cmp(z);
                let ord_xz = x.sql_order_cmp(z);
                if ord_xy != Ordering::Greater && ord_yz != Ordering::Greater {
                    assert_ne!(
                        ord_xz,
                        Ordering::Greater,
                        "transitivity failed for {x:?} <= {y:?} <= {z:?}"
                    );
                }
                if eq_xy && y.sql_set_eq(z) {
                    assert!(
                        x.sql_set_eq(z),
                        "sql_set_eq transitivity failed for {x:?}, {y:?}, {z:?}"
                    );
                }
            }
        }
    }

    // Sorting reversed slice with `sql_order_cmp` must never panic under total-order checks.
    let mut sorted = values;
    sorted.reverse();
    sorted.sort_by(Value::sql_order_cmp);
    for w in sorted.windows(2) {
        assert_ne!(w[0].sql_order_cmp(&w[1]), Ordering::Greater);
    }
}

#[test]
fn interval_and_time_parse_format_wire_and_arithmetic() {
    use crate::{ArrayElemType, ArrayVal, Interval, IntervalFields, TimeMicros};

    // TimeMicros parsing, boundaries (including 24:00:00), formatting, binary wire roundtrip.
    let t0 = TimeMicros::parse("00:00:00").unwrap();
    let t1 = TimeMicros::parse("15:36:39.123456").unwrap();
    let t24 = TimeMicros::parse("24:00:00").unwrap();
    assert_eq!(t0.format_pg(), "00:00:00");
    assert_eq!(t1.format_pg(), "15:36:39.123456");
    assert_eq!(t24.format_pg(), "24:00:00");
    assert!(TimeMicros::parse("24:00:00.000001").is_err());
    assert!(TimeMicros::parse("25:00:00").is_err());
    let mut buf = Vec::new();
    Value::Time(t1).write_pg_binary(&mut buf);
    assert_eq!(
        DataType::Time.decode_pg_binary(&buf).unwrap(),
        Value::Time(t1)
    );

    // Interval parsing (PG verbose, SQL standard, ISO-8601), PG INTSTYLE_POSTGRES formatting.
    let iv = Interval::parse("1 year 2 mons 3 days 04:05:06.5").unwrap();
    assert_eq!(iv.format_pg(), "1 year 2 mons 3 days 04:05:06.5");
    let iv_neg1 = Interval::parse("-1 year -1 mon -1 day -01:02:03").unwrap();
    assert_eq!(iv_neg1.format_pg(), "-1 years -1 mons -1 days -01:02:03");
    let iv_mixed = Interval::parse("-1 day 02:00:00").unwrap();
    assert_eq!(iv_mixed.format_pg(), "-1 days +02:00:00");
    assert_eq!(
        Interval::parse("P1Y2M3DT4H5M6.5S").unwrap().format_pg(),
        "1 year 2 mons 3 days 04:05:06.5"
    );
    assert_eq!(
        Interval::parse_with_fields("5", Some(IntervalFields::Day)).unwrap(),
        Interval::new(0, 5, 0)
    );
    assert_eq!(
        Interval::parse_with_fields("1-2", Some(IntervalFields::YearToMonth)).unwrap(),
        Interval::new(14, 0, 0)
    );

    // Binary wire roundtrip (micros BE i64, days BE i32, months BE i32).
    buf.clear();
    Value::Interval(iv).write_pg_binary(&mut buf);
    assert_eq!(buf.len(), 16);
    assert_eq!(
        DataType::Interval.decode_pg_binary(&buf).unwrap(),
        Value::Interval(iv)
    );

    // Non-injective equality and hashing: 1 month == 30 days == 720 hours.
    let mon = Interval::new(1, 0, 0);
    let d30 = Interval::new(0, 30, 0);
    let h720 = Interval::new(0, 0, 720 * 3_600_000_000);
    assert_eq!(mon, d30);
    assert_eq!(d30, h720);
    assert!(!mon.exact_eq(d30));
    let a1 = ArrayVal::from_1d(ArrayElemType::Interval, &[Value::Interval(mon)]).unwrap();
    let a2 = ArrayVal::from_1d(ArrayElemType::Interval, &[Value::Interval(d30)]).unwrap();
    assert_eq!(a1, a2);

    // Calendar clamping and date_bin pre-origin flooring.
    let jan31 = TimestampMicros::parse("2024-01-31 12:00:00").unwrap();
    assert_eq!(
        mon.add_to_timestamp(jan31).unwrap(),
        TimestampMicros::parse("2024-02-29 12:00:00").unwrap()
    );
    let stride = Interval::parse("15 minutes").unwrap();
    let origin = TimestampMicros::parse("2026-06-15 00:00:00").unwrap();
    let before = TimestampMicros::parse("2026-06-14 23:55:00").unwrap();
    assert_eq!(
        Interval::date_bin(stride, before, origin).unwrap(),
        TimestampMicros::parse("2026-06-14 23:45:00").unwrap()
    );
    assert!(Interval::date_bin(mon, before, origin).is_err());
    assert!(Interval::date_bin(Interval::ZERO, before, origin).is_err());
}

#[test]
fn session_timezone_iana_posix_dst_and_casts() {
    use crate::TimeZone;

    // Case-insensitive IANA lookup, fixed abbreviations, POSIX sign, and ISO offsets.
    let prague = TimeZone::parse("europe/prague").unwrap();
    assert_eq!(prague.name(), "Europe/Prague");
    let ny = TimeZone::parse("America/New_York").unwrap();
    let kolkata = TimeZone::parse("Asia/Kolkata").unwrap();
    let chatham = TimeZone::parse("Pacific/Chatham").unwrap();
    let etc_plus5 = TimeZone::parse("Etc/GMT+5").unwrap();
    let posix_plus5 = TimeZone::parse("UTC+5").unwrap();
    let iso_minus5 = TimeZone::from_iso_offset_secs(-5 * 3600).unwrap();

    // Winter vs summer offsets in Europe/Prague (+01:00 vs +02:00) and future POSIX year 2090.
    let win2026 = TimestampMicros::parse_pg_tz("2026-01-15 12:00:00+00").unwrap();
    let sum2026 = TimestampMicros::parse_pg_tz("2026-07-15 12:00:00+00").unwrap();
    let win2090 = TimestampMicros::parse_pg_tz("2090-01-15 12:00:00+00").unwrap();
    let sum2090 = TimestampMicros::parse_pg_tz("2090-07-15 12:00:00+00").unwrap();
    assert_eq!(
        prague.offset_at_utc(win2026.micros().div_euclid(1_000_000)),
        (3600, false)
    );
    assert_eq!(
        prague.offset_at_utc(sum2026.micros().div_euclid(1_000_000)),
        (7200, true)
    );
    assert_eq!(
        prague.offset_at_utc(win2090.micros().div_euclid(1_000_000)),
        (3600, false)
    );
    assert_eq!(
        prague.offset_at_utc(sum2090.micros().div_euclid(1_000_000)),
        (7200, true)
    );

    // Sub-hour zones: Asia/Kolkata (+05:30), Pacific/Chatham (+13:45 summer / +12:45 winter).
    assert_eq!(
        kolkata
            .offset_at_utc(sum2026.micros().div_euclid(1_000_000))
            .0,
        5 * 3600 + 1800
    );
    assert_eq!(
        chatham
            .offset_at_utc(win2026.micros().div_euclid(1_000_000))
            .0,
        13 * 3600 + 2700
    );
    assert_eq!(
        chatham
            .offset_at_utc(sum2026.micros().div_euclid(1_000_000))
            .0,
        12 * 3600 + 2700
    );

    // POSIX sign convention (+ is west of UTC) matches ISO -05:00.
    assert_eq!(
        etc_plus5
            .offset_at_utc(sum2026.micros().div_euclid(1_000_000))
            .0,
        -5 * 3600
    );
    assert_eq!(
        posix_plus5
            .offset_at_utc(sum2026.micros().div_euclid(1_000_000))
            .0,
        -5 * 3600
    );
    assert_eq!(
        iso_minus5
            .offset_at_utc(sum2026.micros().div_euclid(1_000_000))
            .0,
        -5 * 3600
    );

    // Spring-forward gap (2026-03-08 02:30 in America/New_York -> 03:30 EDT = 07:30Z)
    // and fall-back fold (2026-11-01 01:30 -> standard time EST = 06:30Z).
    let gap = TimestampMicros::parse_pg_tz_in("2026-03-08 02:30:00", &ny).unwrap();
    assert_eq!(gap.format_pg_tz_in(&ny), "2026-03-08 03:30:00-04");
    let fold = TimestampMicros::parse_pg_tz_in("2026-11-01 01:30:00", &ny).unwrap();
    assert_eq!(fold.format_pg_tz_in(&ny), "2026-11-01 01:30:00-05");

    // DATE_TRUNC fold rule: hour preserves input instant's offset; day re-resolves midnight.
    let first_0130 = TimestampMicros::parse_pg_tz("2026-11-01 05:30:00+00").unwrap(); // 01:30-04
    let second_0130 = TimestampMicros::parse_pg_tz("2026-11-01 06:30:00+00").unwrap(); // 01:30-05
    assert_eq!(
        first_0130
            .date_trunc_in_tz("hour", &ny)
            .unwrap()
            .format_pg_tz_in(&ny),
        "2026-11-01 01:00:00-04"
    );
    assert_eq!(
        second_0130
            .date_trunc_in_tz("hour", &ny)
            .unwrap()
            .format_pg_tz_in(&ny),
        "2026-11-01 01:00:00-05"
    );
    assert_eq!(
        second_0130
            .date_trunc_in_tz("day", &ny)
            .unwrap()
            .format_pg_tz_in(&ny),
        "2026-11-01 00:00:00-04"
    );

    // DST wall-clock arithmetic: +1 day across spring-forward is 23h; +24 hours is 24h.
    let spring_mid = TimestampMicros::parse_pg_tz("2026-03-08 00:00:00-05").unwrap();
    let plus_1d =
        super::timezone::add_interval_to_timestamptz(spring_mid, Interval::new(0, 1, 0), &ny)
            .unwrap();
    let plus_24h = super::timezone::add_interval_to_timestamptz(
        spring_mid,
        Interval::new(0, 0, 24 * 3_600_000_000),
        &ny,
    )
    .unwrap();
    assert_eq!(plus_1d.format_pg_tz_in(&ny), "2026-03-09 00:00:00-04");
    assert_eq!(plus_24h.format_pg_tz_in(&ny), "2026-03-09 01:00:00-04");
    assert_eq!(plus_1d.micros() - spring_mid.micros(), 23 * 3_600_000_000);

    // AT TIME ZONE both directions.
    let at_ts =
        Value::eval_at_time_zone(&Value::Timestamptz(sum2026), &Value::text("Europe/Prague"))
            .unwrap();
    assert_eq!(
        at_ts,
        Value::Timestamp(TimestampMicros::parse("2026-07-15 14:00:00").unwrap())
    );
    let back_tstz = Value::eval_at_time_zone(&at_ts, &Value::text("Europe/Prague")).unwrap();
    assert_eq!(back_tstz, Value::Timestamptz(sum2026));

    // EXTRACT timezone/timezone_hour/timezone_minute/hour in Asia/Kolkata (+05:30).
    assert_eq!(
        sum2026.extract_field_in_tz("timezone", &kolkata).unwrap(),
        (5 * 3600 + 1800) as f64
    );
    assert_eq!(
        sum2026
            .extract_field_in_tz("timezone_hour", &kolkata)
            .unwrap(),
        5.0
    );
    assert_eq!(
        sum2026
            .extract_field_in_tz("timezone_minute", &kolkata)
            .unwrap(),
        30.0
    );

    // Cast pushdown soundness: Date/Timestamp <-> Timestamptz are NOT session-invariant
    // order-preserving casts; Date -> Timestamp remains order-preserving.
    assert!(DataType::is_lossless_order_preserving_cast(
        DataType::Date,
        DataType::Timestamp
    ));
    assert!(!DataType::is_lossless_order_preserving_cast(
        DataType::Date,
        DataType::Timestamptz
    ));
    assert!(!DataType::is_lossless_order_preserving_cast(
        DataType::Timestamp,
        DataType::Timestamptz
    ));
    assert!(!DataType::is_lossless_order_preserving_cast(
        DataType::Timestamptz,
        DataType::Timestamp
    ));
    assert!(TimeZone::parse("Mars/Olympus_Mons").is_err());
}

#[test]
fn enum_type_value_wire_isolation_and_key_roundtrip() {
    use crate::key::{IndexColumn, Key};
    use crate::{ENUM_OID_BASE, ENUM_SORT_STEP, EnumTypeId, Physical, PhysicalType};

    // Value remains 24 bytes and DataType remains Copy.
    assert_eq!(core::mem::size_of::<Value>(), 24);
    fn assert_copy<T: Copy>() {}
    assert_copy::<DataType>();

    let e1 = EnumTypeId::new(1);
    let e2 = EnumTypeId::new(2);
    let dt1 = DataType::Enum(e1);
    let dt2 = DataType::Enum(e2);
    let arr1 = DataType::Array(ArrayElemType::Enum(e1));
    let arr2 = DataType::Array(ArrayElemType::Enum(e2));

    // Deterministic PG wire OIDs round-trip cleanly for scalar and array enums.
    assert_eq!(dt1.pg_oid(), ENUM_OID_BASE + 2);
    assert_eq!(arr1.pg_oid(), ENUM_OID_BASE + 3);
    assert_eq!(DataType::from_pg_oid(dt1.pg_oid()), Some(dt1));
    assert_eq!(DataType::from_pg_oid(arr1.pg_oid()), Some(arr1));
    assert_eq!(dt1.physical(), PhysicalType::I64);
    assert!(dt1.is_key_type());
    assert!(dt1.is_ordered_index_type());
    assert!(dt1.is_orderable());

    let v_neg = Value::enum_val(e1, -ENUM_SORT_STEP);
    let v_pos = Value::enum_val(e1, ENUM_SORT_STEP);
    let v_other = Value::enum_val(e2, ENUM_SORT_STEP);

    // Physical::I64 round-trip.
    assert_eq!(v_neg.physical(), Physical::I64(-ENUM_SORT_STEP));
    assert_eq!(
        Value::from_physical(dt1, Physical::I64(-ENUM_SORT_STEP)),
        v_neg
    );
    assert_eq!(
        Value::try_from_physical(dt1, Physical::I64(ENUM_SORT_STEP)),
        Some(v_pos.clone())
    );

    // Strict type isolation: admits, comparable, sql_cmp_mixed, sql_set_eq.
    assert!(dt1.admits(&v_pos));
    assert!(!dt1.admits(&v_other));
    assert!(!dt1.admits(&Value::Int64(ENUM_SORT_STEP)));
    assert!(DataType::comparable(dt1, dt1));
    assert!(!DataType::comparable(dt1, dt2));
    assert!(DataType::comparable(arr1, arr1));
    assert!(!DataType::comparable(arr1, arr2));
    assert_eq!(
        v_neg.sql_cmp_mixed(&v_pos).unwrap(),
        Some(core::cmp::Ordering::Less)
    );
    assert!(v_pos.sql_cmp_mixed(&v_other).is_err());
    assert!(v_pos.sql_cmp_mixed(&Value::Int64(ENUM_SORT_STEP)).is_err());
    assert!(!v_pos.sql_set_eq(&v_other));
    assert!(!v_pos.sql_set_eq(&Value::Int64(ENUM_SORT_STEP)));

    // Primary key & ordered index key encoding preserve signed sort_order (negative < positive).
    let k_neg = Key::encode_typed(&[dt1], core::slice::from_ref(&v_neg)).unwrap();
    let k_pos = Key::encode_typed(&[dt1], core::slice::from_ref(&v_pos)).unwrap();
    assert!(k_neg < k_pos);
    assert_eq!(k_neg.decode_typed(&[dt1]).unwrap(), vec![v_neg.clone()]);
    assert_eq!(k_pos.decode_typed(&[dt1]).unwrap(), vec![v_pos.clone()]);

    let asc_col = [IndexColumn {
        data_type: dt1,
        nullable: true,
        desc: false,
    }];
    let desc_col = [IndexColumn {
        data_type: dt1,
        nullable: true,
        desc: true,
    }];
    let ik_neg = Key::encode_index_prefix(&asc_col, core::slice::from_ref(&v_neg)).unwrap();
    let ik_pos = Key::encode_index_prefix(&asc_col, core::slice::from_ref(&v_pos)).unwrap();
    assert!(ik_neg < ik_pos);
    assert_eq!(
        ik_neg.decode_index_prefix(&asc_col).unwrap(),
        vec![v_neg.clone()]
    );
    let dk_neg = Key::encode_index_prefix(&desc_col, core::slice::from_ref(&v_neg)).unwrap();
    let dk_pos = Key::encode_index_prefix(&desc_col, core::slice::from_ref(&v_pos)).unwrap();
    assert!(dk_pos < dk_neg);
    assert_eq!(dk_neg.decode_index_prefix(&desc_col).unwrap(), vec![v_neg]);
}

#[test]
fn pg_text_param_and_coerce_for_param_preserve_pg_inputs_and_numeric_scale() {
    use crate::{ArrayElemType, ArrayVal, QueryErrorKind, TimeZone};

    let utc = TimeZone::UTC;
    let no_enums = |_: crate::EnumTypeId| None;

    // 1. PG boolean shorthands, whitespace trimming, and ambiguous rejection in parse_pg_text_param_in_tz.
    for (s, want) in [
        ("t", true),
        ("f", false),
        ("TRUE", true),
        ("yes", true),
        ("no", false),
        ("on", true),
        ("off", false),
        ("1", true),
        ("0", false),
        ("  true  ", true),
        ("tru", true),
        ("fals", false),
    ] {
        assert_eq!(
            DataType::Bool.parse_pg_text_param_in_tz(s, &utc).unwrap(),
            Value::Bool(want),
            "parse_pg_text_param_in_tz({s:?})"
        );
        assert_eq!(
            DataType::decode_pg_text_oid_in_tz(16, s, &utc)
                .unwrap()
                .unwrap(),
            Value::Bool(want),
            "decode_pg_text_oid_in_tz(16, {s:?})"
        );
    }
    assert!(DataType::Bool.parse_pg_text_param_in_tz("o", &utc).is_err());

    // 2. Trimmed integers & 22003 overflow via parse_pg_text_param_in_tz and decode_pg_text_oid_in_tz.
    assert_eq!(
        DataType::Int16
            .parse_pg_text_param_in_tz("  42  ", &utc)
            .unwrap(),
        Value::Int16(42)
    );
    assert_eq!(
        DataType::Int32
            .parse_pg_text_param_in_tz("  42  ", &utc)
            .unwrap(),
        Value::Int32(42)
    );
    assert_eq!(
        DataType::Int64
            .parse_pg_text_param_in_tz("  42  ", &utc)
            .unwrap(),
        Value::Int64(42)
    );
    assert_eq!(
        DataType::Int16
            .parse_pg_text_param_in_tz("99999", &utc)
            .unwrap_err()
            .sqlstate(),
        "22003"
    );
    assert_eq!(
        DataType::decode_pg_text_oid_in_tz(23, "3000000000", &utc)
            .unwrap()
            .unwrap_err()
            .sqlstate(),
        "22003"
    );

    // 3. PG timestamp input formats and untyped decimal / decimal[] scale preservation.
    assert_eq!(
        DataType::Timestamp
            .parse_pg_text_param_in_tz("2025-07-04", &utc)
            .unwrap(),
        Value::Timestamp(TimestampMicros::parse("2025-07-04 00:00:00").unwrap())
    );
    assert_eq!(
        DataType::Timestamp
            .parse_pg_text_param_in_tz("  2025-07-04 12:30:00  ", &utc)
            .unwrap(),
        Value::Timestamp(TimestampMicros::parse("2025-07-04 12:30:00").unwrap())
    );
    assert_eq!(
        DataType::Timestamp
            .parse_pg_text_param_in_tz("2025-07-04 12:30:00+02", &utc)
            .unwrap(),
        Value::Timestamp(TimestampMicros::parse("2025-07-04 12:30:00").unwrap())
    );
    let fmt = |v: &Value| match v {
        Value::Decimal(d) => d.to_string(),
        Value::Array(a) => a.format_pg_text(),
        other => panic!("unexpected value: {other:?}"),
    };
    let dec_dt = DataType::Decimal {
        precision: 38,
        scale: 6,
    };
    assert_eq!(
        fmt(&dec_dt
            .parse_pg_text_param_in_tz(" 1.2345678 ", &utc)
            .unwrap()),
        "1.2345678"
    );
    assert_eq!(
        fmt(
            &DataType::decode_pg_text_oid_in_tz(1700, " 1.2345678 ", &utc)
                .unwrap()
                .unwrap()
        ),
        "1.2345678"
    );
    let dec_arr_dt = DataType::Array(ArrayElemType::Decimal {
        precision: 38,
        scale: 6,
    });
    assert_eq!(
        fmt(&dec_arr_dt
            .parse_pg_text_param_in_tz("{1.2345678, 2.5}", &utc)
            .unwrap()),
        "{1.2345678,2.5}"
    );

    // 4. coerce_for_param_with_enums preserves float/array -> numeric precision and rejects non-numeric.
    for (v, want) in [
        (Value::float(0.0000001), "0.0000001"),
        (Value::float32(0.0000001_f32), "0.0000001"),
        (Value::float(1.2345678), "1.2345678"),
        (Value::float(1.5), "1.5"),
        (Value::float(1e15), "1000000000000000"),
        (Value::float(-0.0), "0"),
    ] {
        let got = v
            .coerce_for_param_with_enums(dec_dt, &utc, &no_enums)
            .unwrap();
        assert_eq!(fmt(&got), want);
    }
    assert_eq!(
        Value::float(f64::NAN)
            .coerce_for_param_with_enums(dec_dt, &utc, &no_enums)
            .unwrap_err()
            .sqlstate(),
        "22P02"
    );
    assert_eq!(
        Value::float(f64::INFINITY)
            .coerce_for_param_with_enums(dec_dt, &utc, &no_enums)
            .unwrap_err()
            .sqlstate(),
        "22P02"
    );
    for bad in [Value::text("1.23"), Value::Bool(true)] {
        let err = bad
            .coerce_for_param_with_enums(dec_dt, &utc, &no_enums)
            .unwrap_err();
        assert_eq!(err.sqlstate(), "42804");
        assert!(matches!(
            err,
            Error::InvalidQuery {
                kind: QueryErrorKind::DatatypeMismatch,
                ..
            }
        ));
    }

    // Numeric arrays coerce element-wise without scale-6 rounding; empty/all-NULL non-numeric reject 42804.
    let i_arr = Value::Array(
        ArrayVal::from_1d(ArrayElemType::Int32, &[Value::Int32(1), Value::Int32(2)]).unwrap(),
    );
    assert_eq!(
        fmt(&i_arr
            .coerce_for_param_with_enums(dec_arr_dt, &utc, &no_enums)
            .unwrap()),
        "{1,2}"
    );
    let f_arr = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Float64,
            &[
                Value::float(1.2345678),
                Value::Null,
                Value::float(0.0000001),
            ],
        )
        .unwrap(),
    );
    assert_eq!(
        fmt(&f_arr
            .coerce_for_param_with_enums(dec_arr_dt, &utc, &no_enums)
            .unwrap()),
        "{1.2345678,NULL,0.0000001}"
    );
    let empty_i_arr = Value::Array(ArrayVal::from_1d(ArrayElemType::Int32, &[]).unwrap());
    assert_eq!(
        fmt(&empty_i_arr
            .coerce_for_param_with_enums(dec_arr_dt, &utc, &no_enums)
            .unwrap()),
        "{}"
    );
    for bad_arr in [
        ArrayVal::from_1d(ArrayElemType::Bool, &[]).unwrap(),
        ArrayVal::from_1d(ArrayElemType::Bool, &[Value::Null]).unwrap(),
        ArrayVal::from_1d(ArrayElemType::Text, &[Value::text("1.23")]).unwrap(),
        ArrayVal::from_1d(ArrayElemType::Text, &[]).unwrap(),
    ] {
        let err = Value::Array(bad_arr)
            .coerce_for_param_with_enums(dec_arr_dt, &utc, &no_enums)
            .unwrap_err();
        assert_eq!(err.sqlstate(), "42804");
    }
}

#[test]
fn enum_formatting_fails_closed_without_catalog_lookup_and_qualifies_sql_names() {
    use crate::array_val::ArrayVal;
    use crate::json::value_to_json_with_enums;
    use crate::schema::EnumDef;
    use crate::semantics::CastRegistry;
    use crate::types::ArrayElemType;
    use crate::{EnumTypeId, TimeZone};
    use alloc::sync::Arc;

    let id = EnumTypeId::new(11);
    let def = Arc::new(
        EnumDef::new(id, crate::ObjectName::in_public("mood"), &["sad", "happy"]).unwrap(),
    );
    let happy = def.parse_value("happy").unwrap();
    let arr = Value::Array(
        ArrayVal::from_1d(ArrayElemType::Enum(id), core::slice::from_ref(&happy)).unwrap(),
    );
    let no_enums = |_id: EnumTypeId| None;
    let with_enums = |eid: EnumTypeId| (eid == id).then(|| Arc::clone(&def));

    // Without catalog lookup, all SQL/JSON/wire/param-bind formatters fail closed instead of
    // fabricating `"enum(id:ord)"`.
    assert!(matches!(
        happy.try_format_text_with_enums(&TimeZone::UTC, &no_enums),
        Err(Error::InvalidValue { .. })
    ));
    assert!(matches!(
        arr.try_format_text_with_enums(&TimeZone::UTC, &no_enums),
        Err(Error::InvalidValue { .. })
    ));
    assert!(matches!(
        CastRegistry::cast_scalar_with_enums(happy.clone(), DataType::Text, &TimeZone::UTC, None),
        Err(Error::InvalidValue { .. })
    ));
    assert!(matches!(
        value_to_json_with_enums(&happy, &TimeZone::UTC, &no_enums),
        Err(Error::InvalidValue { .. })
    ));
    assert!(matches!(
        DataType::Text.bind_param_value(happy.clone()),
        Err(Error::InvalidValue { .. })
    ));
    let mut bin = Vec::new();
    assert!(matches!(
        DataType::Enum(id).write_pg_binary_value(&happy, &mut bin),
        Err(Error::InvalidValue { .. })
    ));
    let mut txt = Vec::new();
    assert!(matches!(
        DataType::Enum(id).write_pg_text_value_with_enums(
            &happy,
            &TimeZone::UTC,
            &no_enums,
            &mut txt
        ),
        Err(Error::InvalidValue { .. })
    ));
    assert!(
        DataType::Enum(id)
            .write_pg_text_value_with_enums(&happy, &TimeZone::UTC, &with_enums, &mut txt)
            .unwrap()
    );
    assert_eq!(txt, b"happy");

    // With catalog lookup, all paths resolve the real label.
    assert_eq!(
        happy
            .try_format_text_with_enums(&TimeZone::UTC, &with_enums)
            .unwrap()
            .as_deref(),
        Some("happy")
    );
    assert_eq!(
        arr.try_format_text_with_enums(&TimeZone::UTC, &with_enums)
            .unwrap()
            .as_deref(),
        Some("{happy}")
    );
    assert_eq!(
        DataType::Text
            .bind_param_value_with_ctx(happy.clone(), &TimeZone::UTC, &with_enums)
            .unwrap(),
        Value::text("happy")
    );
    assert_eq!(
        value_to_json_with_enums(&happy, &TimeZone::UTC, &with_enums)
            .unwrap()
            .as_str(),
        "\"happy\""
    );

    // Unconditional schema qualification (including `public.mood`) for internal SQL deparsing.
    assert_eq!(def.qualified_sql_name(), "public.mood");
    let mut ty_sql = String::new();
    DataType::Enum(id).write_sql_type_with_enums(&with_enums, &mut ty_sql);
    assert_eq!(ty_sql, "public.mood");
    let mut lit_sql = String::new();
    happy.write_sql_literal_with_enums(&mut lit_sql, &with_enums);
    assert_eq!(lit_sql, "'happy'::public.mood");
    let mut arr_lit_sql = String::new();
    arr.write_sql_literal_with_enums(&mut arr_lit_sql, &with_enums);
    assert_eq!(arr_lit_sql, "'{happy}'::public.mood[]");
}
