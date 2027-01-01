//! Exhaustive `#![no_std]` sample type registry and deterministic value generator for
//! [`DataType`] (shared by property tests, Kani harnesses, and core parser fuzzing).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::{
    ArrayElemType, DataType, Date, MAX_DECIMAL_PRECISION, POW10, TimeMicros, TimestampMicros,
};
use crate::value::{Json, Value};

impl DataType {
    /// Number of distinct [`DataType`] enum variants.
    pub const VARIANT_COUNT: usize = 18;

    /// Exhaustive `0..VARIANT_COUNT` variant ordinal (zero `_ =>` wildcards so adding a new
    /// [`DataType`] variant fails compilation until [`Self::SCALAR_SAMPLE_TYPES`] /
    /// [`Self::all_sample_data_types`] are updated).
    #[inline]
    #[must_use]
    pub const fn variant_ordinal(self) -> usize {
        match self {
            Self::Int16 => 0,
            Self::Int32 => 1,
            Self::Int64 => 2,
            Self::Float32 => 3,
            Self::Float64 => 4,
            Self::Bool => 5,
            Self::Text => 6,
            Self::Json => 7,
            Self::Decimal { .. } => 8,
            Self::Date => 9,
            Self::Timestamp => 10,
            Self::Bytes => 11,
            Self::Uuid => 12,
            Self::Timestamptz => 13,
            Self::Interval => 14,
            Self::Time => 15,
            Self::Enum(_) => 16,
            Self::Array(_) => 17,
        }
    }

    /// One representative sample of every scalar [`DataType`] variant (compile-time verified
    /// exhaustive for all non-`Array` variants of [`DataType`]).
    pub const SCALAR_SAMPLE_TYPES: [Self; ArrayElemType::VARIANT_COUNT] = [
        Self::Int16,
        Self::Int32,
        Self::Int64,
        Self::Float32,
        Self::Float64,
        Self::Bool,
        Self::Text,
        Self::Json,
        Self::Decimal {
            precision: 18,
            scale: 4,
        },
        Self::Date,
        Self::Timestamp,
        Self::Bytes,
        Self::Uuid,
        Self::Timestamptz,
        Self::Interval,
        Self::Time,
        Self::Enum(crate::ids::EnumTypeId::new(1)),
    ];

    /// Exhaustive sample list covering every scalar [`DataType`] variant (plus narrow and wide
    /// `Decimal` shapes) and every `DataType::Array(elem)` across
    /// [`ArrayElemType::SAMPLE_VARIANTS`].
    #[must_use]
    pub fn all_sample_data_types() -> Vec<Self> {
        let mut out = Vec::with_capacity(
            Self::SCALAR_SAMPLE_TYPES.len() + ArrayElemType::SAMPLE_VARIANTS.len() + 3,
        );
        out.extend_from_slice(&Self::SCALAR_SAMPLE_TYPES);
        out.push(Self::Decimal {
            precision: 12,
            scale: 2,
        });
        out.push(Self::Decimal {
            precision: 25,
            scale: 5,
        });
        out.push(Self::Decimal {
            precision: 38,
            scale: 10,
        });
        for elem in ArrayElemType::SAMPLE_VARIANTS {
            out.push(Self::Array(elem));
        }
        out
    }

    /// Deterministically produces a non-NULL [`Value`] admitted by `self` from `seed`, covering
    /// boundary values, colliding [`super::Interval`] representations (`'1 mon'`, `'30 days'`,
    /// `'720:00:00'`), extreme spans, and arrays (exhaustive over all [`DataType`] variants).
    #[must_use]
    pub fn sample_admitted_value_from_seed(self, seed: u64) -> Value {
        let mix = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17);
        match self {
            Self::Bool => Value::Bool(seed & 1 == 1),
            Self::Int16 => match seed % 6 {
                0 => Value::Int16(i16::MIN),
                1 => Value::Int16(i16::MAX),
                2 => Value::Int16(0),
                3 => Value::Int16(-1),
                4 => Value::Int16(1),
                _ => Value::Int16(mix as i16),
            },
            Self::Int32 => match seed % 6 {
                0 => Value::Int32(i32::MIN),
                1 => Value::Int32(i32::MAX),
                2 => Value::Int32(0),
                3 => Value::Int32(-1),
                4 => Value::Int32(1),
                _ => Value::Int32(mix as i32),
            },
            Self::Int64 => match seed % 6 {
                0 => Value::Int64(i64::MIN),
                1 => Value::Int64(i64::MAX),
                2 => Value::Int64(0),
                3 => Value::Int64(-1),
                4 => Value::Int64(1),
                _ => Value::Int64(mix as i64),
            },
            Self::Float32 => Value::float32(match seed % 9 {
                0 => 0.0,
                1 => -0.0,
                2 => f32::INFINITY,
                3 => f32::NEG_INFINITY,
                4 => f32::NAN,
                5 => f32::MIN,
                6 => f32::MAX,
                7 => f32::MIN_POSITIVE / 2.0,
                _ => (mix as i16) as f32 / 8.0,
            }),
            Self::Float64 => Value::float(match seed % 9 {
                0 => 0.0,
                1 => -0.0,
                2 => f64::INFINITY,
                3 => f64::NEG_INFINITY,
                4 => f64::NAN,
                5 => f64::MIN,
                6 => f64::MAX,
                7 => f64::MIN_POSITIVE / 2.0,
                _ => (mix as i32) as f64 / 16.0,
            }),
            Self::Text => match seed % 6 {
                0 => Value::text(""),
                1 => Value::text("a"),
                2 => Value::text("a\0"),
                3 => Value::text("a\0b"),
                4 => Value::text("\u{ff}\u{10ffff}"),
                _ => Value::text(&format!("s{mix:x}")),
            },
            Self::Bytes => match seed % 4 {
                0 => Value::bytes(&[][..]),
                1 => Value::bytes(&[0u8][..]),
                2 => Value::bytes(&[0u8, 0xFF, 0x01][..]),
                _ => Value::bytes(&mix.to_le_bytes()[..4]),
            },
            Self::Json => match seed % 4 {
                0 => Value::Json(Json::parse("null").expect("valid")),
                1 => Value::Json(Json::parse("1").expect("valid")),
                2 => Value::Json(Json::parse("{\"a\":1}").expect("valid")),
                _ => Value::Json(Json::parse(&format!("[{}]", seed % 97)).expect("valid")),
            },
            Self::Decimal { precision, scale } => {
                let p = precision.clamp(1, MAX_DECIMAL_PRECISION);
                let s = scale.min(p);
                let max = POW10[p as usize] - 1;
                let units = match seed % 6 {
                    0 => 0,
                    1 => -1,
                    2 => 1,
                    3 => max,
                    4 => -max,
                    _ => ((mix as i128) % max).clamp(-max, max),
                };
                Value::decimal(units, s).expect("within precision")
            }
            Self::Date => {
                let days = match seed % 5 {
                    0 => Date::MIN.days(),
                    1 => Date::MAX.days(),
                    2 => 0,
                    3 => -1,
                    _ => {
                        let span = i64::from(Date::MAX.days()) - i64::from(Date::MIN.days()) + 1;
                        (i64::from(Date::MIN.days()) + (mix as i64).rem_euclid(span)) as i32
                    }
                };
                Value::date_days(days).expect("valid date")
            }
            Self::Timestamp | Self::Timestamptz => {
                let us = match seed % 5 {
                    0 => TimestampMicros::MIN.micros(),
                    1 => TimestampMicros::MAX.micros(),
                    2 => 0,
                    3 => -1,
                    _ => {
                        let span = i128::from(TimestampMicros::MAX.micros())
                            - i128::from(TimestampMicros::MIN.micros())
                            + 1;
                        (i128::from(TimestampMicros::MIN.micros()) + (mix as i128).rem_euclid(span))
                            as i64
                    }
                };
                if matches!(self, Self::Timestamp) {
                    Value::timestamp_micros(us).expect("valid timestamp")
                } else {
                    Value::timestamptz_micros(us).expect("valid timestamptz")
                }
            }
            Self::Time => {
                let us = match seed % 5 {
                    0 => TimeMicros::MIN.micros(),
                    1 => TimeMicros::MAX.micros(),
                    2 => 1,
                    3 => TimeMicros::MAX.micros() - 1,
                    _ => (mix % (TimeMicros::MAX.micros() as u64 + 1)) as i64,
                };
                Value::time_micros(us).expect("valid time")
            }
            Self::Interval => match seed % 11 {
                0 => Value::interval(0, 0, 0),
                1 => Value::interval(1, 0, 0),  // '1 mon'
                2 => Value::interval(0, 30, 0), // '30 days'
                3 => Value::interval(0, 0, 720 * 3_600_000_000), // '720:00:00'
                4 => Value::interval(1, -30, 0), // span == 0, non-zero components
                5 => Value::interval(-1, 0, 0), // '-1 mon'
                6 => Value::interval(0, -30, 0), // '-30 days'
                7 => Value::interval(i32::MIN, i32::MIN, i64::MIN),
                8 => Value::interval(i32::MAX, i32::MAX, i64::MAX),
                9 => Value::interval(i32::MAX, i32::MIN, i64::MIN),
                _ => Value::interval(
                    (mix as i32) % 120,
                    ((mix >> 16) as i32) % 90,
                    ((mix >> 32) as i64) * 1_000_000,
                ),
            },
            Self::Uuid => {
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&seed.to_be_bytes());
                bytes[8..].copy_from_slice(&mix.to_be_bytes());
                Value::Uuid(bytes)
            }
            Self::Enum(id) => Value::enum_val(
                id,
                match seed % 5 {
                    0 => i64::MIN,
                    1 => i64::MAX,
                    2 => 0,
                    3 => 1000,
                    _ => mix as i64,
                },
            ),
            Self::Array(elem) => {
                let elem_dt = elem.to_data_type();
                let len = (seed % 4) as usize;
                let mut elems = Vec::with_capacity(len);
                for i in 0..len {
                    let sub_seed = seed.wrapping_mul(31).wrapping_add(i as u64 + 1);
                    if sub_seed.is_multiple_of(5) {
                        elems.push(Value::Null);
                    } else {
                        elems.push(elem_dt.sample_admitted_value_from_seed(sub_seed));
                    }
                }
                Value::Array(crate::ArrayVal::from_1d(elem, &elems).expect("valid sample array"))
            }
        }
    }
}

const _: () = {
    let mut seen = 0u32;
    let mut i = 0;
    while i < DataType::SCALAR_SAMPLE_TYPES.len() {
        let ord = DataType::SCALAR_SAMPLE_TYPES[i].variant_ordinal();
        assert!(ord < DataType::VARIANT_COUNT);
        let bit = 1u32 << ord;
        assert!(seen & bit == 0);
        seen |= bit;
        i += 1;
    }
    let arr_bit = 1u32 << DataType::Array(ArrayElemType::Int64).variant_ordinal();
    assert!(seen & arr_bit == 0);
    seen |= arr_bit;
    assert!(seen == (1u32 << DataType::VARIANT_COUNT) - 1);
};
