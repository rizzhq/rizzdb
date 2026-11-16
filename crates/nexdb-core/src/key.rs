//! Encoded keys (ADR 0025): the memcomparable encoding of one value per key column.
//!
//! A component is encoded by its physical type (ADR 0026 decision 2), with no type tag (the
//! table's definition fixes each column's type) and no NULL marker (key columns are NOT NULL):
//!
//! - `I64` (`Int64`, decimal units, days, microseconds): 8 bytes big-endian of
//!   `(v as u64) ^ (1 << 63)`;
//! - `Bool`: one byte, `0x00` or `0x01`;
//! - `Text`: the UTF-8 bytes with every `0x00` written as `0x00 0xFF`, then the terminator
//!   `0x00 0x00` (every text component is terminated, the last one too).
//!
//! Every component's encoding is prefix-free, so byte order of two keys over one list of types
//! equals the lexicographic order of their value tuples under `Value`'s order, and the encoding
//! of a tuple prefix is a byte prefix of the encoding of every tuple extending it.

use std::fmt;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::ids::ColumnId;
use crate::schema::{Row, TableDef};
use crate::types::{DataType, Physical, PhysicalType};
use crate::value::Value;

/// The escape of a `0x00` byte inside a text component is `0x00 ESCAPE`.
const ESCAPE: u8 = 0xFF;
/// The second byte of a text component's terminator `0x00 TERMINATOR`.
const TERMINATOR: u8 = 0x00;
/// The sign-bit flip of the `I64` encoding.
const SIGN: u64 = 1 << 63;

/// An encoded key: the memcomparable encoding of one value per key column (ADR 0025).
/// Byte order equals tuple order under `Value`'s order for keys of one table.
/// One allocation per encoded key; clones share it (Phase 22 spec, decision 16).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key(Arc<[u8]>);

impl Ord for Key {
    /// Byte order (ADR 0025). Keys of eight bytes or more compare their first eight as one
    /// big-endian integer first (an `Int64` key in one comparison; Phase 22 measurement:
    /// ordered maps of keys compare many times per lookup), then the rest.
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let (a, b) = (&*self.0, &*other.0);
        if let (Some(x), Some(y)) = (a.first_chunk::<8>(), b.first_chunk::<8>()) {
            let o = u64::from_be_bytes(*x).cmp(&u64::from_be_bytes(*y));
            if o.is_ne() {
                return o;
            }
            return a[8..].cmp(&b[8..]);
        }
        a.cmp(b)
    }
}

impl PartialOrd for Key {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Key {
    /// The key of `values`, one per entry of `types` (the key columns' types, in key order).
    ///
    /// # Errors
    ///
    /// `ArityMismatch` unless `values.len() == types.len()`; `NullViolation` for NULL and
    /// `TypeMismatch` for a value its type does not admit (or a type that is no key type,
    /// [`DataType::is_key_type`]). Both name the component's **position** as the column
    /// (`ColumnId::new(i)` for component `i`); the `TableDef` form names the key column.
    pub fn encode_typed(types: &[DataType], values: &[Value]) -> Result<Key> {
        if values.len() != types.len() {
            return Err(Error::ArityMismatch {
                expected: types.len(),
                actual: values.len(),
            });
        }
        Key::encode_checked(types.iter().copied(), values)
    }

    /// [`Key::encode_typed`] over the key columns' types as an iterator (no vector of them),
    /// encoded through a stack buffer into one allocation (Phase 22 measurement: a point read
    /// allocated the type vector, the byte vector and the `Arc`).
    fn encode_checked(types: impl Iterator<Item = DataType>, values: &[Value]) -> Result<Key> {
        let mut out = KeyBuf::new();
        for (i, (t, v)) in types.zip(values).enumerate() {
            let column = ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX));
            if matches!(v, Value::Null) {
                return Err(Error::NullViolation { column });
            }
            if !t.is_key_type() || !t.admits(v) {
                return Err(Error::TypeMismatch { column });
            }
            push_component(&mut out, v);
        }
        Ok(out.into_key())
    }

    /// The key's values for the key columns' `types`; `None` if the bytes are not exactly the
    /// encoding of one value of each type (corruption reporting). Total: never panics.
    pub fn decode_typed(&self, types: &[DataType]) -> Option<Vec<Value>> {
        let mut rest: &[u8] = &self.0;
        let mut out = Vec::with_capacity(types.len());
        for &t in types {
            let (v, tail) = decode_component(rest, t)?;
            out.push(v);
            rest = tail;
        }
        rest.is_empty().then_some(out)
    }

    /// The key of `values`, one per key column of `def` (in key order).
    ///
    /// # Errors
    ///
    /// `ArityMismatch` unless `values.len() == def.primary_key.len()`; `TypeMismatch` (naming
    /// the key column) for a value its column's type does not admit; `NullViolation` (naming
    /// it) for NULL.
    pub fn encode(def: &TableDef, values: &[Value]) -> Result<Key> {
        if values.len() != def.primary_key.len() {
            return Err(Error::ArityMismatch {
                expected: def.primary_key.len(),
                actual: values.len(),
            });
        }
        let types = def
            .primary_key
            .iter()
            .map(|c| def.columns[c.index()].data_type);
        Key::encode_checked(types, values).map_err(|e| key_column_error(def, e))
    }

    /// The key of a row that passed `TableDef::check_row` (no checks beyond `debug_assert`s).
    ///
    /// # Panics
    ///
    /// Panics if the row is shorter than a key column's slot, or for a key slot that holds no
    /// key value (`NULL`, `Float64`, `Json`).
    pub fn of_row(def: &TableDef, row: &Row) -> Key {
        let values = row.values();
        let mut out = KeyBuf::new();
        for c in &def.primary_key {
            let v = &values[c.index()];
            debug_assert!(
                def.columns[c.index()].data_type.admits(v),
                "key column {c} holds {v:?}"
            );
            push_component(&mut out, v);
        }
        out.into_key()
    }

    /// The key's values, one per key column of `def`; `None` if the bytes are not a key of
    /// `def` (corruption reporting).
    pub fn decode(&self, def: &TableDef) -> Option<Vec<Value>> {
        self.decode_typed(&def.key_types())
    }

    /// For messages: [`Key::display_typed`] with `def`'s key types.
    pub fn display(&self, def: &TableDef) -> String {
        self.display_typed(&def.key_types())
    }

    /// The encoded bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// A key from stored bytes (key-tree entries); validity is checked by
    /// [`Key::decode_typed`] where needed.
    pub fn from_bytes(bytes: &[u8]) -> Key {
        Key(Arc::from(bytes))
    }

    /// The shortest byte string above every string that starts with this key's bytes: the
    /// bytes without their trailing `0xFF`s, with the last remaining byte incremented. `None`
    /// if the bytes are all `0xFF` (or empty): no string is above all their extensions.
    pub fn succ(&self) -> Option<Key> {
        let keep = self.0.iter().rposition(|&b| b != 0xFF)?;
        let mut out = self.0[..=keep].to_vec();
        out[keep] += 1;
        Some(Key(Arc::from(out)))
    }

    /// For messages: the decoded tuple for `types` (one value bare, several in parentheses,
    /// each as [`Value::literal_text`]), or the hex bytes if the key does not decode.
    pub fn display_typed(&self, types: &[DataType]) -> String {
        match self.decode_typed(types) {
            Some(values) if values.len() == 1 => values[0].literal_text(),
            Some(values) => {
                let parts: Vec<String> = values.iter().map(Value::literal_text).collect();
                format!("({})", parts.join(", "))
            }
            None => format!("key {}", hex(&self.0)),
        }
    }
}

/// An error of [`Key::encode_typed`] (naming a component's position) naming `def`'s key column
/// at that position instead.
pub(crate) fn key_column_error(def: &TableDef, e: Error) -> Error {
    let column = |c: ColumnId| def.primary_key.get(c.index()).copied().unwrap_or(c);
    match e {
        Error::TypeMismatch { column: c } => Error::TypeMismatch { column: column(c) },
        Error::NullViolation { column: c } => Error::NullViolation { column: column(c) },
        e => e,
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({})", hex(&self.0))
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Key bytes being encoded: on the stack up to [`KeyBuf::STACK`] bytes (every key of
/// fixed-width components up to eight of them, and short texts), so that the key costs one
/// allocation (its `Arc`); longer keys spill to a vector.
struct KeyBuf {
    stack: [u8; KeyBuf::STACK],
    len: usize,
    heap: Option<Vec<u8>>,
}

impl KeyBuf {
    const STACK: usize = 64;

    fn new() -> Self {
        Self {
            stack: [0; Self::STACK],
            len: 0,
            heap: None,
        }
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if let Some(heap) = &mut self.heap {
            heap.extend_from_slice(bytes);
        } else if self.len + bytes.len() <= Self::STACK {
            self.stack[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            let mut heap = Vec::with_capacity(2 * (self.len + bytes.len()));
            heap.extend_from_slice(&self.stack[..self.len]);
            heap.extend_from_slice(bytes);
            self.heap = Some(heap);
        }
    }

    fn push(&mut self, b: u8) {
        self.extend_from_slice(&[b]);
    }

    fn into_key(self) -> Key {
        match self.heap {
            Some(heap) => Key(Arc::from(heap)),
            None => Key(Arc::from(&self.stack[..self.len])),
        }
    }
}

/// Appends the encoding of one key component.
///
/// # Panics
///
/// Panics for a value that cannot be a key component (`NULL`, `Float64`, `Json`).
fn push_component(out: &mut KeyBuf, v: &Value) {
    match v.physical() {
        Physical::I64(n) => {
            out.extend_from_slice(&(u64::from_ne_bytes(n.to_ne_bytes()) ^ SIGN).to_be_bytes());
        }
        Physical::Bool(b) => out.push(u8::from(b)),
        Physical::Text(s) => {
            // Runs between NULs whole, each NUL followed by its escape.
            let mut rest = s.as_bytes();
            while let Some(at) = rest.iter().position(|&b| b == 0) {
                out.extend_from_slice(&rest[..=at]);
                out.push(ESCAPE);
                rest = &rest[at + 1..];
            }
            out.extend_from_slice(rest);
            out.extend_from_slice(&[0, TERMINATOR]);
        }
        Physical::Null | Physical::F64(_) | Physical::Json(_) => {
            panic!("{v:?} cannot be a key component (ADR 0025)")
        }
    }
}

/// Decodes one component of type `t` from the front of `bytes`: the value and the rest.
fn decode_component(bytes: &[u8], t: DataType) -> Option<(Value, &[u8])> {
    match t.physical() {
        PhysicalType::I64 => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = u64::from_be_bytes(*head) ^ SIGN;
            let v =
                Value::try_from_physical(t, Physical::I64(i64::from_ne_bytes(raw.to_ne_bytes())))?;
            Some((v, rest))
        }
        PhysicalType::Bool => match bytes.split_first()? {
            (0, rest) => Some((Value::Bool(false), rest)),
            (1, rest) => Some((Value::Bool(true), rest)),
            _ => None,
        },
        PhysicalType::Text => {
            let mut text = Vec::new();
            let mut i = 0;
            loop {
                match *bytes.get(i)? {
                    0 => match *bytes.get(i + 1)? {
                        TERMINATOR => break,
                        ESCAPE => text.push(0),
                        _ => return None,
                    },
                    b => {
                        text.push(b);
                        i += 1;
                        continue;
                    }
                }
                i += 2;
            }
            let s = std::str::from_utf8(&text).ok()?;
            Some((Value::text(s), &bytes[i + 2..]))
        }
        PhysicalType::F64 | PhysicalType::Json => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cmp::Ordering;

    use proptest::prelude::*;

    use super::*;
    use crate::types::{Date, TimestampMicros};

    /// The key types, two decimal scales among them.
    pub(crate) fn key_type() -> impl Strategy<Value = DataType> {
        prop_oneof![
            Just(DataType::Int64),
            Just(DataType::Bool),
            Just(DataType::Text),
            Just(DataType::decimal(12, 2).unwrap()),
            Just(DataType::decimal(18, 0).unwrap()),
            Just(DataType::Date),
            Just(DataType::Timestamp),
        ]
    }

    /// A value of key type `t`: boundaries, small values (so tuples share prefixes), negative
    /// decimals and dates, and text with embedded NULs, `0xFF`-like code points, shared
    /// prefixes and the empty string.
    pub(crate) fn key_value(t: DataType) -> BoxedStrategy<Value> {
        match t {
            DataType::Int64 => prop_oneof![Just(i64::MIN), Just(i64::MAX), -2i64..=2, any::<i64>()]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Decimal { precision, scale } => {
                let max = 10i64.pow(u32::from(precision)) - 1;
                prop_oneof![Just(-max), Just(max), -150i64..=150, -max..=max]
                    .prop_map(move |u| Value::decimal(u, scale).unwrap())
                    .boxed()
            }
            DataType::Date => prop_oneof![
                Just(Date::MIN.days()),
                Just(Date::MAX.days()),
                -2i32..=2,
                Date::MIN.days()..=Date::MAX.days()
            ]
            .prop_map(|d| Value::date_days(d).unwrap())
            .boxed(),
            DataType::Timestamp => prop_oneof![
                Just(TimestampMicros::MIN.micros()),
                Just(TimestampMicros::MAX.micros()),
                -2i64..=2,
                TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros()
            ]
            .prop_map(|us| Value::timestamp_micros(us).unwrap())
            .boxed(),
            _ => prop_oneof![
                Just(String::new()),
                "[a\u{0}]{0,4}",
                "[ab\u{0}\u{1}\u{ff}\u{7ff}\u{ffff}\u{10ffff}]{0,5}",
                ".{0,6}",
            ]
            .prop_map(|s| Value::text(&s))
            .boxed(),
        }
    }

    /// Key types of arity 1–4 with two tuples of each.
    fn typed_pair() -> impl Strategy<Value = (Vec<DataType>, Vec<Value>, Vec<Value>)> {
        prop::collection::vec(key_type(), 1..=4).prop_flat_map(|types| {
            let tuple = types.iter().map(|t| key_value(*t)).collect::<Vec<_>>();
            (Just(types), tuple.clone(), tuple)
        })
    }

    fn enc(types: &[DataType], values: &[Value]) -> Key {
        Key::encode_typed(types, values).unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 1024, ..nexdb_model::seed::proptest_config() })]

        /// `Key`'s `Ord` (eight-byte head first) is the byte order of its bytes.
        #[test]
        fn key_order_is_byte_order(
            a in proptest::collection::vec(prop_oneof![Just(0u8), Just(0xFF), any::<u8>()], 0..20),
            b in proptest::collection::vec(prop_oneof![Just(0u8), Just(0xFF), any::<u8>()], 0..20),
        ) {
            let (ka, kb) = (Key::from_bytes(&a), Key::from_bytes(&b));
            prop_assert_eq!(ka.cmp(&kb), a.cmp(&b));
            prop_assert_eq!(ka.cmp(&ka), std::cmp::Ordering::Equal);
        }

        /// Exit 1: byte order equals tuple order; prefix encodings are byte prefixes; the
        /// encoding round-trips.
        #[test]
        fn key_order_prefix_and_round_trip((types, a, b) in typed_pair()) {
            let (ka, kb) = (enc(&types, &a), enc(&types, &b));
            prop_assert_eq!(ka.cmp(&kb), a.cmp(&b), "{:?} vs {:?}", a, b);
            prop_assert_eq!(ka == kb, a == b);
            prop_assert_eq!(ka.decode_typed(&types), Some(a.clone()));
            for k in 1..types.len() {
                let p = enc(&types[..k], &a[..k]);
                prop_assert!(ka.as_bytes().starts_with(p.as_bytes()));
                // A prefix compares with a full key as the tuple prefix does: below every
                // extension of itself, otherwise as the first `k` components.
                let expect = a[..k].cmp(&b[..k]).then(Ordering::Less);
                prop_assert_eq!(p.cmp(&kb), expect, "{:?} vs {:?}", &a[..k], b);
            }
            // The successor is above every extension and below every larger prefix.
            if let Some(s) = ka.succ() {
                prop_assert!(s > ka);
                prop_assert_eq!(s.cmp(&kb) == Ordering::Greater, b <= a);
            }
        }

        /// Decoding arbitrary bytes never panics, and whatever decodes re-encodes to the same
        /// bytes (the encoding is canonical).
        #[test]
        fn decoding_arbitrary_bytes(
            types in prop::collection::vec(key_type(), 1..=4),
            bytes in prop::collection::vec(
                prop_oneof![Just(0u8), Just(0xFF), Just(1), Just(0x80), any::<u8>()],
                0..40,
            ),
        ) {
            let key = Key::from_bytes(&bytes);
            if let Some(values) = key.decode_typed(&types) {
                prop_assert_eq!(&enc(&types, &values), &key);
            }
            let _ = key.display_typed(&types);
        }

        /// A key decoded with the wrong arity does not decode.
        #[test]
        fn decoding_needs_the_whole_key((types, a, _b) in typed_pair()) {
            let key = enc(&types, &a);
            prop_assert_eq!(key.decode_typed(&types[..types.len() - 1]), None);
            let mut longer = types.clone();
            longer.push(DataType::Bool);
            prop_assert_eq!(key.decode_typed(&longer), None);
        }
    }

    #[test]
    fn fixed_encodings() {
        let k = |types: &[DataType], values: &[Value]| enc(types, values).as_bytes().to_vec();
        assert_eq!(
            k(&[DataType::Int64], &[Value::Int64(0)]),
            [0x80, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(k(&[DataType::Int64], &[Value::Int64(i64::MAX)]), [0xFF; 8]);
        assert_eq!(k(&[DataType::Int64], &[Value::Int64(i64::MIN)]), [0; 8]);
        assert_eq!(k(&[DataType::Bool], &[Value::Bool(true)]), [1]);
        assert_eq!(k(&[DataType::Text], &[Value::text("")]), [0, 0]);
        assert_eq!(
            k(&[DataType::Text], &[Value::text("a\0b")]),
            [b'a', 0, 0xFF, b'b', 0, 0]
        );
        // `("a", n)` sorts before `("a\0", m)` for every `n`, `m` (the ADR's example).
        let t = [DataType::Text, DataType::Int64];
        let a = enc(&t, &[Value::text("a"), Value::Int64(i64::MAX)]);
        let b = enc(&t, &[Value::text("a\0"), Value::Int64(i64::MIN)]);
        assert!(a < b);
        // Negative decimals and dates order below positive ones.
        let d = DataType::decimal(12, 2).unwrap();
        assert!(
            enc(&[d], &[Value::decimal(-1, 2).unwrap()])
                < enc(&[d], &[Value::decimal(0, 2).unwrap()])
        );
        assert!(
            enc(&[DataType::Date], &[Value::date_days(-1).unwrap()])
                < enc(&[DataType::Date], &[Value::date_days(0).unwrap()])
        );
    }

    #[test]
    fn encode_errors_name_the_component() {
        let t = [DataType::Int64, DataType::Text];
        assert_eq!(
            Key::encode_typed(&t, &[Value::Int64(1)]),
            Err(Error::ArityMismatch {
                expected: 2,
                actual: 1
            })
        );
        assert_eq!(
            Key::encode_typed(&t, &[Value::Int64(1), Value::Null]),
            Err(Error::NullViolation {
                column: ColumnId::new(1)
            })
        );
        assert_eq!(
            Key::encode_typed(&t, &[Value::text("x"), Value::text("x")]),
            Err(Error::TypeMismatch {
                column: ColumnId::ZERO
            })
        );
        // Another decimal scale, a decimal beyond its precision, a non-key type.
        let d = DataType::decimal(3, 1).unwrap();
        for bad in [
            Value::decimal(1, 2).unwrap(),
            Value::decimal(1000, 1).unwrap(),
        ] {
            assert!(matches!(
                Key::encode_typed(&[d], &[bad]),
                Err(Error::TypeMismatch { .. })
            ));
        }
        assert!(matches!(
            Key::encode_typed(&[DataType::Float64], &[Value::float(1.0)]),
            Err(Error::TypeMismatch { .. })
        ));
    }

    #[test]
    fn decode_rejects_non_canonical_bytes() {
        let text = [DataType::Text];
        for bad in [&b""[..], b"a", b"a\0", b"a\0\x01", b"\xff\0\0", b"a\0\0x"] {
            assert_eq!(Key::from_bytes(bad).decode_typed(&text), None, "{bad:?}");
        }
        assert_eq!(Key::from_bytes(&[2]).decode_typed(&[DataType::Bool]), None);
        assert_eq!(
            Key::from_bytes(&[1; 7]).decode_typed(&[DataType::Int64]),
            None
        );
        // An integer out of a decimal's precision or a date's range.
        let big = enc(&[DataType::Int64], &[Value::Int64(1000)]);
        assert_eq!(big.decode_typed(&[DataType::decimal(3, 0).unwrap()]), None);
        assert_eq!(
            big.decode_typed(&[DataType::Date]),
            Some(vec![Value::date_days(1000).unwrap()])
        );
        let max = enc(&[DataType::Int64], &[Value::Int64(i64::MAX)]);
        assert_eq!(max.decode_typed(&[DataType::Date]), None);
        assert_eq!(max.decode_typed(&[DataType::Timestamp]), None);
        assert_eq!(max.decode_typed(&[DataType::Float64]), None);
    }

    #[test]
    fn successor_and_display() {
        let s = |b: &[u8]| Key::from_bytes(b).succ().map(|k| k.as_bytes().to_vec());
        assert_eq!(s(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(s(&[1, 0xFF, 0xFF]), Some(vec![2]));
        assert_eq!(s(&[0xFF; 8]), None);
        assert_eq!(s(&[]), None);
        let t = [DataType::Int64, DataType::Text];
        let k = enc(&t, &[Value::Int64(7), Value::text("a")]);
        assert_eq!(k.display_typed(&t), "(7, 'a')");
        assert_eq!(
            k.display_typed(&t[..1]),
            format!("key {}", hex(k.as_bytes()))
        );
        let d = [DataType::Date];
        assert_eq!(
            enc(&d, &[Value::date_ymd(2024, 10, 4).unwrap()]).display_typed(&d),
            "date'2024-10-04'"
        );
        assert_eq!(format!("{:?}", Key::from_bytes(&[0, 0xab])), "Key(00ab)");
        // A write conflict names the encoded key in hex, a row by its id.
        let conflict = |target| {
            crate::Error::WriteConflict {
                table: crate::TableId::ZERO,
                target,
            }
            .to_string()
        };
        assert_eq!(
            conflict(crate::ConflictTarget::Key(Key::from_bytes(&[0x80, 1]))),
            "write conflict in table 0 on key 8001"
        );
        assert_eq!(
            conflict(crate::ConflictTarget::Row(crate::RowId::new(5))),
            "write conflict in table 0 on row RowId(5)"
        );
    }
}
