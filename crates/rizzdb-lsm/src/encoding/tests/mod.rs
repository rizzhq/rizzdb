//! Encoding tests: round trips and random access against the decoded column, gather and select
//! against decode-then-filter, the writer's choice, one case per rule and mode, a fuzz of the
//! structural check, the trust boundary of a gather-only read, and golden bytes per encoding.
//! Per-entry DICT `select`, RLE, and the fused check across a scan's slices are tested with
//! their respective suites.

use super::for_pack::{bias, seal};
use super::*;
use crate::colblock::pack;
use proptest::prelude::*;
use rizzdb_core::{Decimal, Json, TextFilter, ValueRange, json_extract_typed};
use std::ops::Bound;

fn spec(data_type: DataType, nullable: bool) -> ColumnSpec {
    ColumnSpec {
        data_type,
        nullable,
    }
}

fn column(t: DataType, values: &[Value]) -> Column {
    let mut c = Column::with_capacity(t, values.len());
    for v in values {
        c.push(v);
    }
    c
}

fn encode(s: ColumnSpec, values: &[Value]) -> (Encoding, Arc<[u8]>) {
    let mut out = Vec::new();
    let e = encode_slot(s, &column(s.data_type, values), &mut out);
    (e, out.into())
}

fn decoded(c: &ValueChunk) -> Vec<Value> {
    let mut col = Column::with_capacity(c.spec.data_type, c.len());
    c.decode_range(0..c.len(), &mut col, None).unwrap();
    (0..col.len()).map(|i| col.get(i)).collect()
}

/// A chunk with its CRC recomputed after `edit` changed its body.
fn resealed(bytes: &[u8], edit: impl FnOnce(&mut Vec<u8>)) -> Arc<[u8]> {
    let mut body = bytes[..bytes.len() - 4].to_vec();
    edit(&mut body);
    let crc = rizzdb_log::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    body.into()
}

/// The types the property tests cover, with a value generator each (`k`: a small seed, so
/// repeats give dictionaries).
const TYPES: [DataType; 9] = [
    DataType::Int64,
    DataType::Decimal {
        precision: 9,
        scale: 2,
    },
    DataType::Date,
    DataType::Time,
    DataType::Interval,
    DataType::Float64,
    DataType::Bool,
    DataType::Text,
    DataType::Json,
];

fn value_of(t: DataType, k: u32, wide: bool) -> Value {
    let n = if wide {
        i64::from(k).wrapping_mul(1_000_003) - 7_000_000
    } else {
        i64::from(k % 5)
    };
    match t {
        DataType::Int64 => Value::Int64(if wide && k.is_multiple_of(7) {
            i64::MIN + i64::from(k)
        } else {
            n
        }),
        DataType::Decimal { scale, .. } => {
            Value::Decimal(Decimal::new(i128::from(n % 999_999_999), scale).unwrap())
        }
        DataType::Date => Value::date_days(i32::try_from(n % 100_000).unwrap()).unwrap(),
        DataType::Time => {
            Value::Time(rizzdb_core::TimeMicros::from_micros(n.rem_euclid(86_400_000_001)).unwrap())
        }
        DataType::Interval => Value::Interval(rizzdb_core::Interval::new(
            (n % 24) as i32,
            (n % 60) as i32,
            n.saturating_mul(1_000),
        )),
        DataType::Float64 => Value::Float64(F64::new(n as f64 / 3.0)),
        DataType::Bool => Value::Bool(k.is_multiple_of(3)),
        DataType::Text => Value::text(&format!("v{}{}", n, "é".repeat((k % 3) as usize))),
        DataType::Json => Value::Json(Json::parse(&format!("{{\"a\":{n}}}")).unwrap()),
        _ => unreachable!(),
    }
}

fn values_strategy() -> impl Strategy<Value = (usize, Vec<Option<u32>>, bool)> {
    (
        0..TYPES.len(),
        proptest::collection::vec(proptest::option::weighted(0.8, 0u32..40), 0..300),
        any::<bool>(),
    )
}

fn materialize(t: DataType, seeds: &[Option<u32>], wide: bool) -> Vec<Value> {
    seeds
        .iter()
        .map(|s| s.map_or(Value::Null, |k| value_of(t, k, wide)))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]

    /// Every encoding round-trips through a full check, per physical type, with NULL patterns
    /// and `q = 0`.
    #[test]
    fn round_trip_every_encoding((ty, seeds, wide) in values_strategy()) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (e, bytes) = encode(s, &values);
        let c = ValueChunk::full(bytes, s, u32::try_from(values.len()).unwrap()).unwrap();
        prop_assert_eq!(c.encoding(), e);
        prop_assert_eq!(c.checked(), Checked::Full);
        prop_assert_eq!(decoded(&c), values.clone());
        let nonnull: Vec<&Value> = values.iter().filter(|v| **v != Value::Null).collect();
        let zone = crate::colblock::zoned(t)
            .then(|| Zone::of(&nonnull, u32::try_from(values.len() - nonnull.len()).unwrap()));
        c.check_zone(zone.as_ref()).unwrap();
        // The fused check over slices of 1, 7 and the rest equals the full check.
        let mut f = FusedCheck::new(&c);
        let mut col = Column::with_capacity(t, values.len());
        let n = values.len();
        let cuts = [0, 1.min(n), 8.min(n), n];
        for w in cuts.windows(2) {
            c.decode_range(w[0]..w[1], &mut col, Some(&mut f)).unwrap();
        }
        prop_assert!(f.complete(&c));
        f.finish(&c, zone.as_ref()).unwrap();
    }

    /// `get(i)` equals `decode_range(0..n)[i]` on a structural chunk.
    #[test]
    fn random_access_equals_decode((ty, seeds, wide) in values_strategy()) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (_, bytes) = encode(s, &values);
        let c = ValueChunk::structural(bytes, s, u32::try_from(values.len()).unwrap()).unwrap();
        let all = decoded(&c);
        for (i, v) in all.iter().enumerate() {
            prop_assert_eq!(&c.get(i).unwrap(), v);
            prop_assert_eq!(c.is_valid(i), *v != Value::Null);
        }
    }

    /// `gather(sel)` equals decode-then-gather.
    #[test]
    fn gather_equals_decode_then_gather(
        (ty, seeds, wide) in values_strategy(),
        mask in proptest::collection::vec(any::<bool>(), 300),
    ) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (_, bytes) = encode(s, &values);
        let c = ValueChunk::structural(bytes, s, u32::try_from(values.len()).unwrap()).unwrap();
        let sel: Vec<u32> = (0..values.len()).filter(|i| mask[*i]).map(|i| i as u32).collect();
        let mut col = Column::with_capacity(t, sel.len());
        c.gather(&sel, &mut col).unwrap();
        let got: Vec<Value> = (0..col.len()).map(|i| col.get(i)).collect();
        let want: Vec<Value> = sel.iter().map(|i| values[*i as usize].clone()).collect();
        prop_assert_eq!(got, want);
    }

    /// `select(range)` equals filtering the decoded values with `ValueRange::matches` (open,
    /// closed and NULL bounds), and counts one evaluation per non-NULL value.
    #[test]
    fn select_equals_matches_on_values(
        (ty, seeds, wide) in values_strategy(),
        lo in proptest::option::of(0u32..40),
        hi in proptest::option::of(0u32..40),
        incl in any::<(bool, bool)>(),
        from in 0usize..300,
    ) {
        let t = TYPES[ty];
        if t == DataType::Json {
            return Ok(()); // no ranges on Json
        }
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (_, bytes) = encode(s, &values);
        let c = ValueChunk::structural(bytes, s, u32::try_from(values.len()).unwrap()).unwrap();
        let bound = |k: Option<u32>, inc: bool| match k {
            None => Bound::Unbounded,
            Some(k) if inc => Bound::Included(value_of(t, k, wide)),
            Some(k) => Bound::Excluded(value_of(t, k, wide)),
        };
        let range = ValueRange {
            column: rizzdb_core::ColumnId::ZERO,
            lower: bound(lo, incl.0),
            upper: bound(hi, incl.1),
        };
        let from = from.min(values.len());
        let mut sel = Vec::new();
        let evals = c.select(&range, from..values.len(), &mut sel, None).unwrap();
        let want: Vec<u32> = (from..values.len())
            .filter(|i| values[*i] != Value::Null && range.matches(&values[*i]))
            .map(|i| i as u32)
            .collect();
        prop_assert_eq!(sel, want);
        let nonnull = values[from..].iter().filter(|v| **v != Value::Null).count() as u64;
        prop_assert_eq!(evals, nonnull);
    }

    /// The writer picks the smallest admissible encoding, ties FOR, FLOAT, BOOL < DICT < PLAIN.
    #[test]
    fn writer_chooses_the_smallest_encoding((ty, seeds, wide) in values_strategy()) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let col = column(t, &values);
        let lengths = candidate_lengths(s, &col);
        let rank = |e: Encoding| match e {
            Encoding::For
            | Encoding::Float32
            | Encoding::Float
            | Encoding::Bool
            | Encoding::Int128
            | Encoding::Interval => 0,
            Encoding::Rle | Encoding::JsonShredded => 1,
            Encoding::Delta2 | Encoding::FloatXor => 2,
            Encoding::Dict => 3,
            Encoding::DictFsst => 4,
            Encoding::Fsst => 5,
            Encoding::Plain => 6,
            Encoding::BlobMixed => 7,
        };
        let best = lengths.iter().min_by_key(|(e, l)| (*l, rank(*e))).unwrap().0;
        let mut out = Vec::new();
        prop_assert_eq!(encode_slot(s, &col, &mut out), best);
        if values.iter().all(|v| *v == Value::Null) {
            prop_assert_eq!(best, Encoding::base_of(t.physical()));
        }
    }

    /// The same over valid chunks with one byte changed (and the CRC recomputed), which
    /// reaches the deeper rules.
    #[test]
    fn structural_check_bounds_every_mutated_access(
        (ty, seeds, wide) in values_strategy(),
        at in any::<usize>(),
        byte in any::<u8>(),
    ) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (_, bytes) = encode(s, &values);
        let at = at % (bytes.len() - 4);
        let bad = resealed(&bytes, |b| b[at] = byte);
        let puts = u32::try_from(values.len()).unwrap();
        if let Ok(c) = ValueChunk::structural(bad.clone(), s, puts) {
            for i in 0..c.len() {
                let _ = c.get(i);
            }
            let mut f = FusedCheck::new(&c);
            let _ = c.decode_range(0..c.len(), &mut Column::with_capacity(t, c.len()), Some(&mut f));
            let _ = f.finish(&c, None);
        }
        let _ = ValueChunk::full(bad, s, puts);
    }

    /// The one-pass check of a cache insert (`full_zoned`) accepts exactly what the full check
    /// followed by `check_zone` accepts: for a valid chunk with its own zone, with another
    /// chunk's zone and with the zone's presence flipped, and for the chunk with one byte
    /// changed under a recomputed CRC. A chunk both reject, they reject for G13 together.
    #[test]
    fn the_one_pass_check_equals_the_full_check_and_the_zone(
        (ty, seeds, wide) in values_strategy(),
        other in proptest::collection::vec(proptest::option::weighted(0.8, 0u32..40), 0..40),
        at in any::<usize>(),
        byte in any::<u8>(),
    ) {
        let t = TYPES[ty];
        let values = materialize(t, &seeds, wide);
        let s = spec(t, true);
        let (_, bytes) = encode(s, &values);
        let puts = u32::try_from(values.len()).unwrap();
        let own = zone_of(t, &values);
        let foreign = zone_of(t, &materialize(t, &other, wide));
        let flipped = if own.is_some() { None } else { foreign.clone().or(zone_of(DataType::Int64, &[])) };
        let at = at % (bytes.len() - 4);
        let bad = resealed(&bytes, |b| b[at] = byte);
        for chunk in [bytes.clone(), bad] {
            for zone in [&own, &foreign, &flipped] {
                let two = ValueChunk::full(chunk.clone(), s, puts)
                    .map_err(rizzdb_core::DecodeError::from)
                    .and_then(|c| c.check_zone(zone.as_ref()).map(|()| c));
                let one = ValueChunk::full_zoned(chunk.clone(), s, puts, zone.as_ref());
                prop_assert_eq!(one.is_ok(), two.is_ok(), "{:?} / {:?}", one.as_ref().err(), two.as_ref().err());
                match (one, two) {
                    (Ok(a), Ok(b)) => {
                        prop_assert_eq!(a.checked(), Checked::Full);
                        prop_assert_eq!(decoded(&a), decoded(&b));
                    }
                    (Err(a), Err(b)) => {
                        prop_assert_eq!(a.to_string().starts_with("G13"), b.to_string().starts_with("G13"), "{} / {}", a, b);
                    }
                    _ => unreachable!(),
                }
            }
        }
        prop_assert!(ValueChunk::full_zoned(bytes, s, puts, own.as_ref()).is_ok());
    }

    /// A fuzz test: random bytes under a valid CRC never panic or read out of bounds, whatever
    /// the structural check answers, and nothing a structural chunk hands out panics.
    #[test]
    fn structural_check_bounds_every_access(
        ty in 0..TYPES.len(),
        body in proptest::collection::vec(any::<u8>(), 0..120),
        head in (0u8..8, 0u8..3),
        puts in 0u32..40,
    ) {
        let mut body = body;
        body.insert(0, head.1);
        body.insert(0, head.0);
        let crc = rizzdb_log::crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let t = TYPES[ty];
        if let Ok(c) = ValueChunk::structural(body.into(), spec(t, true), puts) {
            let n = c.len();
            for i in 0..n {
                let _ = c.get(i);
            }
            let mut col = Column::with_capacity(t, n);
            let mut f = FusedCheck::new(&c);
            let _ = c.decode_range(0..n, &mut col, Some(&mut f));
            let _ = f.finish(&c, None);
            let sel: Vec<u32> = (0..n as u32).step_by(2).collect();
            let _ = c.gather(&sel, &mut Column::with_capacity(t, n));
            if t != DataType::Json {
                let r = ValueRange { column: rizzdb_core::ColumnId::ZERO, lower: Bound::Unbounded, upper: Bound::Unbounded };
                let _ = c.select(&r, 0..n, &mut Vec::new(), None);
            }
        }
    }
}

fn i(v: i64) -> Value {
    Value::Int64(v)
}

fn le(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// Golden bytes per encoding, written by hand (bodies; the CRC is `crc32c` of the body).
#[test]
fn golden_bytes_per_encoding() {
    let check = |s: ColumnSpec, values: &[Value], want_enc: Encoding, body: &[u8]| {
        let (e, bytes) = encode(s, values);
        assert_eq!(e, want_enc, "{values:?}");
        assert_eq!(&bytes[..bytes.len() - 4], body, "{values:?}");
        let crc = rizzdb_log::crc32c(body).to_le_bytes();
        assert_eq!(&bytes[bytes.len() - 4..], &crc);
        let c = ValueChunk::full(bytes, s, u32::try_from(values.len()).unwrap()).unwrap();
        assert_eq!(decoded(&c), values);
    };
    // FOR: [5, 7] → bias(5) as base, width 2, deltas 0 and 2 → 0b1000.
    let mut b = vec![1, 0];
    b.extend_from_slice(&le(5 ^ BIAS));
    b.extend_from_slice(&[2, 0x08]);
    check(
        spec(DataType::Int64, false),
        &[i(5), i(7)],
        Encoding::For,
        &b,
    );
    // FOR with a NULL: [5, NULL, 6] → nulls 1, validity 0b101, base bias(5), width 1, 0b10.
    let mut b = vec![1, 1, 0b101];
    b.extend_from_slice(&le(5 ^ BIAS));
    b.extend_from_slice(&[1, 0b10]);
    check(
        spec(DataType::Int64, true),
        &[i(5), Value::Null, i(6)],
        Encoding::For,
        &b,
    );
    // q = 0: all NULL → FOR with base 0, width 0.
    let mut b = vec![1, 1, 0b00];
    b.extend_from_slice(&le(0));
    b.push(0);
    check(
        spec(DataType::Int64, true),
        &[Value::Null, Value::Null],
        Encoding::For,
        &b,
    );
    // FLOAT: [1.5].
    let mut b = vec![2, 0];
    b.extend_from_slice(&le(1.5f64.to_bits()));
    check(
        spec(DataType::Float64, false),
        &[Value::Float64(F64::new(1.5))],
        Encoding::Float,
        &b,
    );
    // BOOL: [true, false, true] → 0b101.
    check(
        spec(DataType::Bool, false),
        &[Value::Bool(true), Value::Bool(false), Value::Bool(true)],
        Encoding::Bool,
        &[3, 0, 0b101],
    );
    // DICT I64: [0, 1e9] × 4 → k 2, entries FOR [bias 0, bias 1e9] (width 30, 8 bytes), code
    // width 1, codes 0b10101010.
    let mut vals = Vec::new();
    for _ in 0..4 {
        vals.push(i(0));
        vals.push(i(1_000_000_000));
    }
    let mut b = vec![4, 0, 2, 0, 0, 0];
    b.extend_from_slice(&le(BIAS));
    b.push(30);
    let mut packed = Vec::new();
    pack([0u64, 1_000_000_000], 30, &mut packed);
    b.extend_from_slice(&packed);
    b.extend_from_slice(&[1, 0b1010_1010]);
    check(spec(DataType::Int64, false), &vals, Encoding::Dict, &b);
    // PLAIN Text: ["a", "bc"] → offsets FOR [0, 1, 3] (base 0, width 2, 0b11_01_00), "abc".
    let mut b = vec![5, 0];
    b.extend_from_slice(&le(0));
    b.extend_from_slice(&[2, 0b11_01_00]);
    b.extend_from_slice(b"abc");
    check(
        spec(DataType::Text, false),
        &[Value::text("a"), Value::text("bc")],
        Encoding::Plain,
        &b,
    );
    // DICT Text: "xyz" × 8 → k 1, offsets FOR [0, 3] (width 2, 0b1100), "xyz", width 0.
    let vals: Vec<Value> = (0..8).map(|_| Value::text("xyz")).collect();
    let mut b = vec![4, 0, 1, 0, 0, 0];
    b.extend_from_slice(&le(0));
    b.extend_from_slice(&[2, 0b1100]);
    b.extend_from_slice(b"xyz");
    b.push(0);
    check(spec(DataType::Text, false), &vals, Encoding::Dict, &b);
    // PLAIN Json: [{"a":1}] → offsets [0, 7], the normalized text.
    let j = Value::Json(Json::parse("{\"a\": 1}").unwrap());
    let mut b = vec![5, 0];
    b.extend_from_slice(&le(0));
    b.extend_from_slice(&[3, 0b111_000]);
    b.extend_from_slice(br#"{"a":1}"#);
    check(spec(DataType::Json, false), &[j], Encoding::Plain, &b);
}

/// G16 (finding R2-L4): a planted overflowing base is G7 on every read, not a panic or a
/// wrapped value.
#[test]
fn structural_reads_use_checked_addition() {
    let s = spec(DataType::Int64, false);
    let (_, bytes) = encode(s, &[i(0), i(3)]);
    // base u64::MAX - 1 with deltas 0 and 3: the second overflows.
    let bad = resealed(&bytes, |b| b[2..10].copy_from_slice(&le(u64::MAX - 1)));
    let c = ValueChunk::structural(bad.clone(), s, 2).unwrap();
    assert!(c.get(0).is_ok());
    assert!(c.get(1).unwrap_err().to_string().starts_with("G7"));
    let mut col = Column::with_capacity(DataType::Int64, 2);
    assert!(
        c.decode_range(0..2, &mut col, None)
            .unwrap_err()
            .to_string()
            .starts_with("G7")
    );
    assert!(
        c.gather(&[1], &mut Column::empty(DataType::Int64))
            .unwrap_err()
            .to_string()
            .starts_with("G7")
    );
    assert!(
        ValueChunk::full(bad, s, 2)
            .unwrap_err()
            .to_string()
            .starts_with("G7")
    );
}

/// The trust boundary (finding H4): a non-minimal FOR base under a valid CRC. A gather-only
/// read accepts it and hands out the right values; a full check and a completed fused check
/// reject it with G7.
#[test]
fn gather_only_read_trusts_the_base_under_the_crc() {
    let s = spec(DataType::Int64, false);
    let (_, bytes) = encode(s, &[i(10), i(11), i(13)]);
    // Base one below the minimum, deltas 1, 2, 4 at width 3: the same values.
    let bad = resealed(&bytes, |b| {
        b.truncate(2);
        b.extend_from_slice(&le(9 ^ BIAS));
        b.push(3);
        pack([1u64, 2, 4], 3, b);
    });
    let c = ValueChunk::structural(bad.clone(), s, 3).unwrap();
    let mut col = Column::empty(DataType::Int64);
    c.gather(&[0, 2], &mut col).unwrap();
    assert_eq!((col.get(0), col.get(1)), (i(10), i(13)));
    assert!(
        ValueChunk::full(bad.clone(), s, 3)
            .unwrap_err()
            .to_string()
            .starts_with("G7")
    );
    let mut f = FusedCheck::new(&c);
    let mut col = Column::empty(DataType::Int64);
    c.decode_range(0..1, &mut col, Some(&mut f)).unwrap();
    c.decode_range(1..3, &mut col, Some(&mut f)).unwrap();
    assert!(
        f.finish(&c, None)
            .unwrap_err()
            .to_string()
            .starts_with("G7")
    );
    // A gap abandons the fused check.
    let mut f = FusedCheck::new(&c);
    c.decode_range(1..3, &mut Column::empty(DataType::Int64), Some(&mut f))
        .unwrap();
    assert!(!f.alive());
}

/// One case per rule G1, G6–G9 and G11–G14 and its mode (structural at construction, full at
/// `full`, value at the access, fused at `finish`). G10 (RLE) is item A8's.
#[test]
#[allow(clippy::too_many_lines)]
fn check_modes() {
    let ints = spec(DataType::Int64, false);
    let text = spec(DataType::Text, false);
    let structural = |b: Arc<[u8]>, s: ColumnSpec, puts: u32, rule: &str| {
        let e = ValueChunk::structural(b, s, puts).unwrap_err().to_string();
        assert!(e.starts_with(rule), "{rule}: {e}");
    };
    let full_only = |b: Arc<[u8]>, s: ColumnSpec, puts: u32, rule: &str| {
        let c = ValueChunk::structural(b.clone(), s, puts).expect("structurally sound");
        let e = ValueChunk::full(b, s, puts).unwrap_err().to_string();
        assert!(e.starts_with(rule), "{rule}: {e}");
        c
    };
    // G1: a flipped bit.
    let (_, good) = encode(ints, &[i(1), i(2)]);
    let mut flipped = good.to_vec();
    flipped[3] ^= 1;
    structural(flipped.into(), ints, 2, "G1");
    // G6: an unknown byte; FOR for Text; DICT/RLE where q = 0 needs the base encoding;
    // RLE on Text; FSST/DictFsst on Int64.
    structural(resealed(&good, |b| b[0] = 9), ints, 2, "G6");
    structural(resealed(&good, |b| b[0] = 1), text, 2, "G6");
    let nulls = spec(DataType::Int64, true);
    structural(
        resealed(&encode(nulls, &[Value::Null]).1, |b| b[0] = 4),
        nulls,
        1,
        "G6",
    );
    structural(
        resealed(&encode(nulls, &[Value::Null]).1, |b| b[0] = 6),
        nulls,
        1,
        "G6",
    );
    structural(resealed(&good, |b| b[0] = 6), text, 2, "G6");
    structural(resealed(&good, |b| b[0] = 7), ints, 2, "G6");
    structural(resealed(&good, |b| b[0] = 8), ints, 2, "G6");
    // G7 S: width 65; F: a non-minimal width.
    structural(resealed(&good, |b| b[10] = 65), ints, 2, "G7");
    let wide = resealed(&good, |b| {
        b.truncate(10);
        b.push(9);
        pack([0u64, 1], 9, b);
    });
    full_only(wide, ints, 2, "G7");
    // G8 S: k = 0, k > q; F: an unused entry, unsorted entries, a wrong code width; V: a code
    // ≥ k.
    let vals: Vec<Value> = (0..8)
        .map(|k| i(if k % 2 == 0 { 0 } else { 1_000_000_000 }))
        .collect();
    let (e, dict) = encode(ints, &vals);
    assert_eq!(e, Encoding::Dict);
    structural(resealed(&dict, |b| b[2] = 0), ints, 8, "G8");
    structural(resealed(&dict, |b| b[2] = 9), ints, 8, "G8");
    let codes_at = dict.len() - 4 - 1;
    full_only(resealed(&dict, |b| b[codes_at] = 0), ints, 8, "G8"); // entry 1 unused
    let swapped = resealed(&dict, |b| {
        // Entries [1e9, 0] stored as base 0 with deltas reversed: unsorted.
        let mut p = Vec::new();
        pack([1_000_000_000u64, 0], 30, &mut p);
        b[6 + 9..6 + 9 + 8].copy_from_slice(&p);
        b[codes_at] = 0b0101_0101;
    });
    full_only(swapped, ints, 8, "G8");
    let k3 = resealed(&dict, |b| b[2] = 3); // k = 3 needs 3 entries: lengths off → structural
    assert!(ValueChunk::structural(k3, ints, 8).is_err());
    let width2 = resealed(&dict, |b| {
        b[codes_at - 1] = 2;
        b.truncate(codes_at);
        pack([0u64, 1, 0, 1, 0, 1, 0, 1], 2, b);
    });
    full_only(width2, ints, 8, "G8");
    // V: k = 1 with a code of 3 at width 2 (the structure is sound, the code is not).
    let mut b = vec![4, 0, 1, 0, 0, 0];
    b.extend_from_slice(&le(7 ^ BIAS));
    b.push(0);
    b.push(2);
    b.push(0b11_00);
    let bad_code = resealed(&[b, vec![0; 4]].concat(), |_| {});
    let c = ValueChunk::structural(bad_code, ints, 2).unwrap();
    assert!(c.get(0).is_ok());
    assert!(c.get(1).unwrap_err().to_string().starts_with("G8"));
    // G9 S: a first offset that is not 0, a last beyond the chunk; V: decreasing offsets.
    let (_, plain) = encode(text, &[Value::text("ab"), Value::text("c")]);
    structural(resealed(&plain, |b| b[2] = 1), text, 2, "G9");
    structural(resealed(&plain, |b| b.truncate(b.len() - 1)), text, 2, "G9");
    // V: offsets [0, 4, 3] over "abc": the ends are sound, the middle pairs are not.
    let mut b = vec![5, 0];
    b.extend_from_slice(&le(0));
    b.push(3);
    pack([0u64, 4, 3], 3, &mut b);
    b.extend_from_slice(b"abc");
    let c = ValueChunk::structural(resealed(&[b, vec![0; 4]].concat(), |_| {}), text, 2).unwrap();
    assert!(c.get(0).unwrap_err().to_string().starts_with("G9"));
    assert!(c.get(1).unwrap_err().to_string().starts_with("G9"));
    let mut col = Column::empty(DataType::Text);
    assert!(
        c.decode_range(0..2, &mut col, None)
            .unwrap_err()
            .to_string()
            .starts_with("G9")
    );
    // G11: a nulls byte 2; NULLs in a NOT NULL column; a bitmap with every bit set; padding.
    let (_, n) = encode(nulls, &[i(1), Value::Null, i(2)]);
    structural(resealed(&n, |b| b[1] = 2), nulls, 3, "G11");
    structural(n.clone(), ints, 3, "G11");
    structural(resealed(&n, |b| b[2] = 0b111), nulls, 3, "G11");
    structural(resealed(&n, |b| b[2] = 0b1101), nulls, 3, "G11");
    // G12 V: a date out of range; invalid UTF-8; JSON not normalized; a non-canonical float.
    let dates = spec(DataType::Date, false);
    let (_, d) = encode(dates, &[Value::date_days(1).unwrap()]);
    let far = resealed(&d, |b| {
        b[2..10].copy_from_slice(&le((i64::MAX as u64) ^ BIAS))
    });
    let c = ValueChunk::structural(far.clone(), dates, 1).unwrap();
    assert!(c.get(0).unwrap_err().to_string().starts_with("G12"));
    assert!(
        ValueChunk::full(far, dates, 1)
            .unwrap_err()
            .to_string()
            .starts_with("G12")
    );
    let utf = resealed(&plain, |b| {
        let n = b.len();
        b[n - 1] = 0xFF;
    });
    let c = ValueChunk::structural(utf, text, 2).unwrap();
    assert!(c.get(1).unwrap_err().to_string().starts_with("G12"));
    let json = spec(DataType::Json, false);
    let (_, jb) = encode(json, &[Value::Json(Json::parse("1").unwrap())]);
    let spaced = resealed(&jb, |b| {
        let n = b.len();
        b[n - 1] = b' ';
    });
    let c = ValueChunk::structural(spaced, json, 1).unwrap();
    assert!(c.get(0).unwrap_err().to_string().starts_with("G12"));
    let floats = spec(DataType::Float64, false);
    let (_, fb) = encode(floats, &[Value::Float64(F64::new(0.0))]);
    let negzero = resealed(&fb, |b| b[2..10].copy_from_slice(&le((-0.0f64).to_bits())));
    let c = ValueChunk::structural(negzero, floats, 1).unwrap();
    if F64::new(-0.0).get().to_bits() != (-0.0f64).to_bits() {
        assert!(c.get(0).unwrap_err().to_string().starts_with("G12"));
    }
    // G13 F: a zone that is not tight (full check and fused finish).
    let (_, z) = encode(ints, &[i(1), i(5)]);
    let c = ValueChunk::full(z, ints, 2).unwrap();
    let loose = Zone::of(&[&i(0), &i(5)], 0);
    assert!(
        c.check_zone(Some(&loose))
            .unwrap_err()
            .to_string()
            .starts_with("G13")
    );
    let mut f = FusedCheck::new(&c);
    c.decode_range(0..2, &mut Column::empty(DataType::Int64), Some(&mut f))
        .unwrap();
    assert!(
        f.finish(&c, Some(&loose))
            .unwrap_err()
            .to_string()
            .starts_with("G13")
    );
    // G14: trailing bytes.
    structural(resealed(&good, |b| b.push(0)), ints, 2, "G14");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]

    /// Review of A3–A4 (L3): `PackedU64::gallop` from any start equals `partition_point` on
    /// the decoded values, for any non-decreasing array (repeats, one value, wide gaps).
    #[test]
    fn gallop_equals_partition_point(
        mut values in proptest::collection::vec(
            prop_oneof![0u64..8, 0u64..1_000, any::<u64>()],
            0..300,
        ),
        from_seed in any::<usize>(),
        probes in proptest::collection::vec(any::<u64>(), 1..8),
    ) {
        values.sort_unstable();
        let mut bytes = Vec::new();
        PackedU64::encode(&values, &mut bytes);
        let k = PackedU64::full(bytes.into(), values.len()).unwrap();
        prop_assert_eq!(&k.to_vec().unwrap(), &values);
        let from = from_seed % (values.len() + 1);
        let mut targets = probes;
        targets.extend(values.iter().copied());
        targets.extend(values.iter().map(|v| v.saturating_add(1)));
        for v in targets {
            let want = from + values[from..].partition_point(|x| *x < v);
            prop_assert_eq!(k.gallop(from, v).unwrap(), want, "from {} v {}", from, v);
        }
    }
}

/// Review of A3–A4 (L4): PLAIN offsets at a width above the byte count's are G7 at the full
/// check and at the fused `finish`, and accepted structurally (the values are the same).
#[test]
fn plain_offsets_need_the_minimal_width() {
    let text = spec(DataType::Text, false);
    let values = [Value::text("a"), Value::text("bc")];
    let (e, good) = encode(text, &values);
    assert_eq!(e, Encoding::Plain);
    // Offsets [0, 1, 3] at width 3 (minimal is 2): 9 bits, two bytes instead of one.
    let wide = resealed(&good, |b| {
        b.truncate(2);
        b.extend_from_slice(&le(0));
        b.push(3);
        pack([0u64, 1, 3], 3, b);
        b.extend_from_slice(b"abc");
    });
    let c = ValueChunk::structural(wide.clone(), text, 2).unwrap();
    assert_eq!(decoded(&c), values);
    let e = ValueChunk::full(wide, text, 2).unwrap_err().to_string();
    assert!(e.starts_with("G7") && e.contains("not minimal"), "{e}");
    let mut f = FusedCheck::new(&c);
    c.decode_range(0..2, &mut Column::empty(DataType::Text), Some(&mut f))
        .unwrap();
    let e = f.finish(&c, None).unwrap_err().to_string();
    assert!(e.starts_with("G7"), "{e}");
}

/// Review of A3–A4 (L4): when DICT and PLAIN encode to the same length, the writer chooses
/// DICT (ties FOR, FLOAT, BOOL < RLE < DICT < PLAIN).
#[test]
fn dict_wins_a_tie_with_plain() {
    let text = spec(DataType::Text, false);
    let mut found = None;
    'search: for k in 1..6usize {
        for len in 1..12usize {
            for reps in 1..12usize {
                let values: Vec<Value> = (0..k * reps)
                    .map(|j| {
                        Value::text(&format!("{}", (b'a' + (j % k) as u8) as char).repeat(len))
                    })
                    .collect();
                let lens = candidate_lengths(text, &column(DataType::Text, &values));
                let of = |e: Encoding| lens.iter().find(|(x, _)| *x == e).map(|(_, l)| *l);
                if of(Encoding::Dict).is_some() && of(Encoding::Dict) == of(Encoding::Plain) {
                    found = Some(values);
                    break 'search;
                }
            }
        }
    }
    let values = found.expect("a DICT/PLAIN tie in the searched shapes");
    let (e, bytes) = encode(text, &values);
    assert_eq!(e, Encoding::Dict, "{values:?}");
    let c = ValueChunk::full(bytes, text, u32::try_from(values.len()).unwrap()).unwrap();
    assert_eq!(decoded(&c), values);
}

fn text(k: u32) -> Value {
    Value::Text(format!("v{k:05}").into())
}

/// The values of a column, whatever its representation.
fn values_of(col: &Column) -> Vec<Value> {
    (0..col.len()).map(|i| col.get(i)).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

    /// `decode_codes` over any slices of a DICT Text chunk gives the values `decode_range`
    /// gives, with and without NULLs (whole blocks of codes and single slots), and its fused
    /// check equals the full one.
    #[test]
    fn slow_codes_decoded_by_blocks_equal_the_values(
        seeds in proptest::collection::vec(0u32..600, 8..3000),
        distinct in 1u32..600,
        nulls in any::<bool>(),
        cuts in proptest::collection::vec(0usize..3000, 0..6),
    ) {
        let cap = (u32::try_from(seeds.len()).unwrap() / 2).max(1);
        let distinct = distinct.min(cap);
        let values: Vec<Value> = seeds
            .iter()
            .enumerate()
            .map(|(i, k)| if nulls && i % 11 == 3 { Value::Null } else { text(k % distinct) })
            .collect();
        let s = spec(DataType::Text, nulls);
        let (e, bytes) = encode(s, &values);
        prop_assume!(matches!(e, Encoding::Dict | Encoding::DictFsst));
        let n = values.len();
        let c = ValueChunk::structural(bytes, s, u32::try_from(n).unwrap()).unwrap();
        let dict = c.text_dict().unwrap().expect("a sorted dictionary");
        let mut cuts: Vec<usize> = cuts.into_iter().map(|c| c.min(n)).chain([0, n]).collect();
        cuts.sort_unstable();
        let mut f = FusedCheck::new(&c);
        let mut col = dict.column(n);
        for w in cuts.windows(2) {
            c.decode_codes(w[0]..w[1], &dict, &mut col, Some(&mut f)).unwrap();
        }
        prop_assert!(matches!(col.data(), ColumnVec::Dict(_)));
        prop_assert_eq!(values_of(&col), values);
        prop_assert!(f.complete(&c));
        f.finish(&c, None).unwrap();
    }
}

/// The directory zone of a slot holding `values`.
fn zone_of(t: DataType, values: &[Value]) -> Option<Zone> {
    let present: Vec<&Value> = values.iter().filter(|v| **v != Value::Null).collect();
    let nulls = u32::try_from(values.len() - present.len()).unwrap();
    crate::colblock::zoned(t).then(|| Zone::of(&present, nulls))
}

fn decoded_of(col: &Column) -> Vec<Value> {
    (0..col.len()).map(|j| col.get(j)).collect()
}

mod codecs_and_json;
mod fused_select;
