//! Key encodings of the two trees (Phase 13b spec, "Entries and key encoding").
//!
//! An entry is `(key bytes, commit_ts) → value`; entries sort by key bytes ascending, then
//! `commit_ts` descending. The row tree's key is a `RowId.sequence` as 8 bytes
//! big-endian; the key tree's key is the primary key in an order-preserving encoding, so byte
//! order equals `Value` order. Both are persisted formats.

use std::cmp::Ordering;

use nexdb_core::{DataType, Physical, PhysicalType, Timestamp, Value};

/// The row tree's key of `RowId.sequence`: 8 bytes big-endian.
pub fn row_key(sequence: u64) -> [u8; 8] {
    sequence.to_be_bytes()
}

/// The sequence of a row-tree key; `None` if it is not 8 bytes.
pub fn row_sequence(key: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(key.try_into().ok()?))
}

/// The order-preserving encoding of a primary-key value (one table has one PK type, so no
/// type tag), one rule per physical type (ADR 0026): the integer of an `I64` type (`Int64`,
/// decimal units, days, microseconds) as 8 bytes big-endian of `(v as u64) ^ (1 << 63)`,
/// `Bool` as one byte 0 or 1, `Text` as its UTF-8 bytes (byte order is code-point order,
/// `Value`'s text order, ADR 0010). For two values of one PK type, byte comparison of the
/// encodings equals `Value` comparison (physical order is logical order; a decimal column has
/// one scale).
///
/// # Panics
///
/// Panics on a value that cannot be a primary key (`NULL`, `Float64`, `Json`): the schema rule
/// admits only non-null key columns of key types (`DataType::is_key_type`), and rows are
/// checked against it before they reach a tree.
pub fn encode_pk(value: &Value) -> Vec<u8> {
    match value.physical() {
        Physical::I64(v) => (u64::from_ne_bytes(v.to_ne_bytes()) ^ (1 << 63))
            .to_be_bytes()
            .to_vec(),
        Physical::Bool(b) => vec![u8::from(b)],
        Physical::Text(s) => s.as_bytes().to_vec(),
        Physical::Null | Physical::F64(_) | Physical::Json(_) => {
            panic!("{value:?} cannot be a primary key (ADR 0010)")
        }
    }
}

/// Decodes [`encode_pk`] for a key column of type `t`; `None` if the bytes are not an encoding
/// of a value of that type (an integer out of a decimal's precision or a date's range
/// included).
pub fn decode_pk(bytes: &[u8], t: DataType) -> Option<Value> {
    match t.physical() {
        PhysicalType::I64 => {
            let raw = u64::from_be_bytes(bytes.try_into().ok()?) ^ (1 << 63);
            Value::try_from_physical(t, Physical::I64(i64::from_ne_bytes(raw.to_ne_bytes())))
        }
        PhysicalType::Bool => match bytes {
            [0] => Some(Value::Bool(false)),
            [1] => Some(Value::Bool(true)),
            _ => None,
        },
        PhysicalType::Text => Some(Value::text(std::str::from_utf8(bytes).ok()?)),
        PhysicalType::F64 | PhysicalType::Json => None,
    }
}

/// Entry order: key ascending, then `commit_ts` descending (newest first), so "the newest
/// entry of `k` at or below `T`" is the first entry at or after the position `(k, T)`.
pub fn entry_cmp(a: (&[u8], Timestamp), b: (&[u8], Timestamp)) -> Ordering {
    a.0.cmp(b.0).then(b.1.cmp(&a.1))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use nexdb_core::{Date, TimestampMicros};

    fn pk(t: DataType) -> BoxedStrategy<Value> {
        match t {
            DataType::Int64 => prop_oneof![
                any::<i64>(),
                Just(i64::MIN),
                Just(i64::MAX),
                Just(0),
                Just(-1)
            ]
            .prop_map(Value::Int64)
            .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Decimal { scale, .. } => {
                prop_oneof![-999_999_999_999i64..=999_999_999_999, Just(0), Just(-1)]
                    .prop_map(move |u| Value::decimal(u, scale).unwrap())
                    .boxed()
            }
            DataType::Date => prop_oneof![
                Just(Date::MIN.days()),
                Just(Date::MAX.days()),
                -1i32..=1,
                Date::MIN.days()..=Date::MAX.days()
            ]
            .prop_map(|d| Value::date_days(d).unwrap())
            .boxed(),
            DataType::Timestamp => prop_oneof![
                Just(TimestampMicros::MIN.micros()),
                Just(TimestampMicros::MAX.micros()),
                -1i64..=1,
                TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros()
            ]
            .prop_map(|us| Value::timestamp_micros(us).unwrap())
            .boxed(),
            _ => prop_oneof![".{0,6}", "[a\u{0}\u{7f}\u{80}\u{ffff}\u{10ffff}]{0,4}"]
                .prop_map(|s| Value::text(&s))
                .boxed(),
        }
    }

    fn pairs() -> impl Strategy<Value = (DataType, Value, Value)> {
        prop_oneof![
            Just(DataType::Int64),
            Just(DataType::Bool),
            Just(DataType::Text),
            Just(DataType::decimal(12, 2).unwrap()),
            Just(DataType::Date),
            Just(DataType::Timestamp),
        ]
        .prop_flat_map(|t| (Just(t), pk(t), pk(t)))
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..nexdb_model::seed::proptest_config() })]

        /// Byte order of the encodings equals `Value` order, and the encoding round-trips.
        #[test]
        fn pk_encoding_preserves_order((t, a, b) in pairs()) {
            let (ea, eb) = (encode_pk(&a), encode_pk(&b));
            prop_assert_eq!(ea.cmp(&eb), a.cmp(&b), "{:?} vs {:?}", a, b);
            prop_assert_eq!(decode_pk(&ea, t), Some(a));
        }

        /// Row keys sort like sequences and round-trip.
        #[test]
        fn row_keys_preserve_order(a in any::<u64>(), b in any::<u64>()) {
            prop_assert_eq!(row_key(a).cmp(&row_key(b)), a.cmp(&b));
            prop_assert_eq!(row_sequence(&row_key(a)), Some(a));
        }
    }

    #[test]
    fn fixed_encodings() {
        assert_eq!(encode_pk(&Value::Int64(0)), [0x80, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            encode_pk(&Value::Int64(-1)),
            [0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
        );
        assert_eq!(encode_pk(&Value::Int64(i64::MIN)), [0; 8]);
        assert_eq!(encode_pk(&Value::Bool(true)), [1]);
        assert_eq!(encode_pk(&Value::text("ab")), *b"ab");
        assert_eq!(row_key(1), [0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(row_sequence(b"short"), None);
        assert_eq!(decode_pk(&[2], DataType::Bool), None);
        assert_eq!(decode_pk(&[0xff], DataType::Text), None);
        assert_eq!(decode_pk(&[1; 7], DataType::Int64), None);
        // The new types share the `I64` encoding; out-of-range integers do not decode.
        let date = Value::date_days(-1).unwrap();
        assert_eq!(encode_pk(&date), encode_pk(&Value::Int64(-1)));
        assert_eq!(decode_pk(&encode_pk(&date), DataType::Date), Some(date));
        let d = DataType::decimal(3, 1).unwrap();
        assert_eq!(
            decode_pk(&encode_pk(&Value::Int64(999)), d),
            Value::decimal(999, 1).ok()
        );
        assert_eq!(decode_pk(&encode_pk(&Value::Int64(1000)), d), None);
        assert_eq!(
            decode_pk(&encode_pk(&Value::Int64(i64::MAX)), DataType::Date),
            None
        );
        assert_eq!(
            decode_pk(&encode_pk(&Value::Int64(i64::MAX)), DataType::Timestamp),
            None
        );
        let t = Timestamp::new;
        assert_eq!(entry_cmp((b"a", t(5)), (b"a", t(3))), Ordering::Less);
        assert_eq!(entry_cmp((b"a", t(1)), (b"b", t(9))), Ordering::Less);
        assert_eq!(entry_cmp((b"a", t(1)), (b"a", t(1))), Ordering::Equal);
    }

    #[test]
    #[should_panic(expected = "cannot be a primary key")]
    fn null_is_not_a_key() {
        encode_pk(&Value::Null);
    }
}
