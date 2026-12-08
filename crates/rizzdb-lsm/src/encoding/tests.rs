//! Encoding tests (Phase 25 spec, test plan "Encodings", item A3): round trips and random access
//! against the decoded column, gather and select against decode-then-filter, the writer's
//! choice, one case per rule and mode, a fuzz of the structural check, the trust boundary of a
//! gather-only read, and golden bytes per encoding. Per-entry DICT `select` (A7), RLE (A8) and
//! the fused check across a scan's slices (A6b) are tested with their items.

use super::*;
use proptest::prelude::*;
use rizzdb_core::{Decimal, Json};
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
    let crc = crc32c::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    body.into()
}

/// The types the property tests cover, with a value generator each (`k`: a small seed, so
/// repeats give dictionaries).
const TYPES: [DataType; 7] = [
    DataType::Int64,
    DataType::Decimal {
        precision: 9,
        scale: 2,
    },
    DataType::Date,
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
            Value::Decimal(Decimal::new(n % 999_999_999, scale).unwrap())
        }
        DataType::Date => Value::date_days(i32::try_from(n % 100_000).unwrap()).unwrap(),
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
            Encoding::For | Encoding::Float | Encoding::Bool => 0,
            Encoding::Rle | Encoding::JsonShredded => 1,
            Encoding::Dict => 2,
            Encoding::DictFsst => 3,
            Encoding::Fsst => 4,
            Encoding::Plain => 5,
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

    /// Phase 70: the one-pass check of a cache insert (`full_zoned`) accepts exactly what the
    /// full check followed by `check_zone` accepts: for a valid chunk with its own zone, with
    /// another chunk's zone and with the zone's presence flipped, and for the chunk with one
    /// byte changed under a recomputed CRC. A chunk both reject, they reject for G13 together.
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
                    .and_then(|c| c.check_zone(zone.as_ref()).map(|()| c));
                let one = ValueChunk::full_zoned(chunk.clone(), s, puts, zone.as_ref());
                prop_assert_eq!(one.is_ok(), two.is_ok(), "{:?} / {:?}", one.as_ref().err(), two.as_ref().err());
                match (one, two) {
                    (Ok(a), Ok(b)) => {
                        prop_assert_eq!(a.checked(), Checked::Full);
                        prop_assert_eq!(decoded(&a), decoded(&b));
                    }
                    (Err(a), Err(b)) => {
                        prop_assert_eq!(a.starts_with("G13"), b.starts_with("G13"), "{} / {}", a, b);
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
        let crc = crc32c::crc32c(&body);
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
        let crc = crc32c::crc32c(body).to_le_bytes();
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
    assert!(c.get(1).unwrap_err().starts_with("G7"));
    let mut col = Column::with_capacity(DataType::Int64, 2);
    assert!(
        c.decode_range(0..2, &mut col, None)
            .unwrap_err()
            .starts_with("G7")
    );
    assert!(
        c.gather(&[1], &mut Column::empty(DataType::Int64))
            .unwrap_err()
            .starts_with("G7")
    );
    assert!(ValueChunk::full(bad, s, 2).unwrap_err().starts_with("G7"));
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
            .starts_with("G7")
    );
    let mut f = FusedCheck::new(&c);
    let mut col = Column::empty(DataType::Int64);
    c.decode_range(0..1, &mut col, Some(&mut f)).unwrap();
    c.decode_range(1..3, &mut col, Some(&mut f)).unwrap();
    assert!(f.finish(&c, None).unwrap_err().starts_with("G7"));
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
        let e = ValueChunk::structural(b, s, puts).unwrap_err();
        assert!(e.starts_with(rule), "{rule}: {e}");
    };
    let full_only = |b: Arc<[u8]>, s: ColumnSpec, puts: u32, rule: &str| {
        let c = ValueChunk::structural(b.clone(), s, puts).expect("structurally sound");
        let e = ValueChunk::full(b, s, puts).unwrap_err();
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
    assert!(c.get(1).unwrap_err().starts_with("G8"));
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
    assert!(c.get(0).unwrap_err().starts_with("G9"));
    assert!(c.get(1).unwrap_err().starts_with("G9"));
    let mut col = Column::empty(DataType::Text);
    assert!(
        c.decode_range(0..2, &mut col, None)
            .unwrap_err()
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
    assert!(c.get(0).unwrap_err().starts_with("G12"));
    assert!(
        ValueChunk::full(far, dates, 1)
            .unwrap_err()
            .starts_with("G12")
    );
    let utf = resealed(&plain, |b| {
        let n = b.len();
        b[n - 1] = 0xFF;
    });
    let c = ValueChunk::structural(utf, text, 2).unwrap();
    assert!(c.get(1).unwrap_err().starts_with("G12"));
    let json = spec(DataType::Json, false);
    let (_, jb) = encode(json, &[Value::Json(Json::parse("1").unwrap())]);
    let spaced = resealed(&jb, |b| {
        let n = b.len();
        b[n - 1] = b' ';
    });
    let c = ValueChunk::structural(spaced, json, 1).unwrap();
    assert!(c.get(0).unwrap_err().starts_with("G12"));
    let floats = spec(DataType::Float64, false);
    let (_, fb) = encode(floats, &[Value::Float64(F64::new(0.0))]);
    let negzero = resealed(&fb, |b| b[2..10].copy_from_slice(&le((-0.0f64).to_bits())));
    let c = ValueChunk::structural(negzero, floats, 1).unwrap();
    if F64::new(-0.0).get().to_bits() != (-0.0f64).to_bits() {
        assert!(c.get(0).unwrap_err().starts_with("G12"));
    }
    // G13 F: a zone that is not tight (full check and fused finish).
    let (_, z) = encode(ints, &[i(1), i(5)]);
    let c = ValueChunk::full(z, ints, 2).unwrap();
    let loose = Zone::of(&[&i(0), &i(5)], 0);
    assert!(c.check_zone(Some(&loose)).unwrap_err().starts_with("G13"));
    let mut f = FusedCheck::new(&c);
    c.decode_range(0..2, &mut Column::empty(DataType::Int64), Some(&mut f))
        .unwrap();
    assert!(f.finish(&c, Some(&loose)).unwrap_err().starts_with("G13"));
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
    let e = ValueChunk::full(wide, text, 2).unwrap_err();
    assert!(e.starts_with("G7") && e.contains("not minimal"), "{e}");
    let mut f = FusedCheck::new(&c);
    c.decode_range(0..2, &mut Column::empty(DataType::Text), Some(&mut f))
        .unwrap();
    let e = f.finish(&c, None).unwrap_err();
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
    fn codes_decoded_by_blocks_equal_the_values(
        seeds in proptest::collection::vec(0u32..600, 1..3000),
        distinct in 1u32..600,
        nulls in any::<bool>(),
        cuts in proptest::collection::vec(0usize..3000, 0..6),
    ) {
        let values: Vec<Value> = seeds
            .iter()
            .enumerate()
            .map(|(i, k)| if nulls && i % 11 == 3 { Value::Null } else { text(k % distinct) })
            .collect();
        let s = spec(DataType::Text, nulls);
        let (e, bytes) = encode(s, &values);
        prop_assume!(e == Encoding::Dict);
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

/// A chunk whose dictionary bytes equal the last chunk's takes that chunk's entries (one
/// dictionary for the batches of both); another dictionary is built, and its values are its
/// own.
#[test]
fn a_chunk_with_the_last_chunks_dictionary_shares_its_entries() {
    let s = spec(DataType::Text, false);
    let chunk = |values: &[Value]| {
        let (e, bytes) = encode(s, values);
        assert_eq!(e, Encoding::Dict);
        ValueChunk::structural(bytes, s, u32::try_from(values.len()).unwrap()).unwrap()
    };
    let first: Vec<Value> = (0..300).map(|i| text(i % 7)).collect();
    let same: Vec<Value> = (0..200).map(|i| text((i * 3 + 1) % 7)).collect();
    let other: Vec<Value> = (0..200).map(|i| text(i % 7 + 1)).collect();
    let (a, b, c) = (chunk(&first), chunk(&same), chunk(&other));
    let da = a.text_dict().unwrap().unwrap();
    let db = b.text_dict_after(Some(&da.kept())).unwrap().unwrap();
    assert!(Arc::ptr_eq(da.entries(), db.entries()));
    // The second chunk's codes read through the shared entries are its own values.
    let mut col = db.column(200);
    b.decode_codes(0..200, &db, &mut col, None).unwrap();
    assert!(matches!(col.data(), ColumnVec::Dict(_)));
    assert_eq!(values_of(&col), same);
    let dc = c.text_dict_after(Some(&db.kept())).unwrap().unwrap();
    assert!(!Arc::ptr_eq(db.entries(), dc.entries()));
    let mut col = dc.column(200);
    c.decode_codes(0..200, &dc, &mut col, None).unwrap();
    assert_eq!(values_of(&col), other);
    // The same strings cut at other offsets are another dictionary: "ab", "c" and "a", "bc".
    let pairs = |a: &str, b: &str| -> Vec<Value> {
        (0..40)
            .map(|i| Value::Text(if i % 2 == 0 { a } else { b }.into()))
            .collect()
    };
    let x = chunk(&pairs("ab", "c"));
    let y = chunk(&pairs("a", "bc"));
    let dx = x.text_dict().unwrap().unwrap();
    let dy = y.text_dict_after(Some(&dx.kept())).unwrap().unwrap();
    assert_eq!(
        dy.entries().iter().map(|e| &**e).collect::<Vec<_>>(),
        ["a", "bc"]
    );
}

/// A code past the dictionary inside a whole block of codes is the error the per-value decode
/// reports, and the fused check is abandoned.
#[test]
fn a_block_of_codes_with_one_out_of_range_fails_as_the_values_do() {
    let s = spec(DataType::Text, false);
    // Three entries in two bits: code 3 is out of range.
    let values: Vec<Value> = (0..400).map(|i| text(i % 3)).collect();
    let (e, bytes) = encode(s, &values);
    assert_eq!(e, Encoding::Dict);
    let c = ValueChunk::structural(bytes.clone(), s, 400).unwrap();
    let Data::DictText { codes, width, .. } = &c.data else {
        panic!("a DICT Text chunk")
    };
    assert_eq!(*width, 2);
    let at = *codes + 50; // slots 200..204
    let bad = resealed(&bytes, |b| b[at] = 0xff);
    let c = ValueChunk::structural(bad, s, 400).unwrap();
    let by_value = c
        .decode_range(0..400, &mut Column::empty(DataType::Text), None)
        .unwrap_err();
    let dict = c.text_dict().unwrap().expect("a sorted dictionary");
    let mut f = FusedCheck::new(&c);
    let mut col = dict.column(400);
    assert_eq!(
        c.decode_codes(0..400, &dict, &mut col, Some(&mut f))
            .unwrap_err(),
        by_value
    );
    assert!(!f.alive());
}

/// Review of A3–A4 (L6): a slice whose decode fails part-way abandons the fused check, so it
/// can never complete over values it did not fold (fails before: `begin` moved the next
/// expected slot before decoding, and the check read as complete).
#[test]
fn a_failed_slice_abandons_the_fused_check() {
    let s = spec(DataType::Int64, false);
    let (_, bytes) = encode(s, &[i(0), i(3)]);
    // Base u64::MAX - 1: slot 0 decodes, slot 1 overflows (G7 at the value).
    let bad = resealed(&bytes, |b| b[2..10].copy_from_slice(&le(u64::MAX - 1)));
    let c = ValueChunk::structural(bad, s, 2).unwrap();
    let mut f = FusedCheck::new(&c);
    let mut col = Column::empty(DataType::Int64);
    assert!(
        c.decode_range(0..2, &mut col, Some(&mut f))
            .unwrap_err()
            .starts_with("G7")
    );
    assert!(!f.complete(&c) && !f.alive());
    assert_eq!(
        f.finish(&c, None).unwrap_err(),
        "fused check incomplete".to_owned()
    );
    // A slice that succeeds still advances it.
    let (_, good) = encode(s, &[i(0), i(3)]);
    let c = ValueChunk::structural(good, s, 2).unwrap();
    let mut f = FusedCheck::new(&c);
    c.decode_range(0..1, &mut Column::empty(DataType::Int64), Some(&mut f))
        .unwrap();
    assert!(f.alive() && !f.complete(&c));
    c.decode_range(1..2, &mut Column::empty(DataType::Int64), Some(&mut f))
        .unwrap();
    assert!(f.complete(&c));
    f.finish(&c, None).unwrap();
}

/// Item A5: `PackedU64::to_vec` (a run cursor's keys) checks the addition (G16): a planted
/// overflowing base is G7, not a wrapped value.
#[test]
fn key_to_vec_uses_checked_addition() {
    let mut bytes = Vec::new();
    PackedU64::encode(&[0, 3], &mut bytes);
    let bad = resealed(&bytes, |b| b[1..9].copy_from_slice(&le(u64::MAX - 1)));
    let k = PackedU64::structural(bad, 2).unwrap();
    assert!(k.to_vec().unwrap_err().starts_with("G7"));
}

/// How [`fold`] reads a chunk's slices.
#[derive(Clone, Copy, Debug)]
enum SliceMode {
    Decode,
    Select,
    /// `select` and `decode_range` alternating.
    Mixed,
}

/// Folds `c` with slices of `step` slots read by `mode`, then finishes the check with `zone`;
/// returns the decoded values (the first error of a slice or of `finish` otherwise).
fn fold(
    c: &ValueChunk,
    step: usize,
    mode: SliceMode,
    zone: Option<&Zone>,
) -> Result<Vec<Value>, String> {
    let everything = ValueRange {
        column: rizzdb_core::ColumnId::ZERO,
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    };
    let mut f = FusedCheck::new(c);
    let mut col = Column::with_capacity(c.spec.data_type, c.len());
    let mut at = 0;
    let mut slice = 0;
    while at < c.len() {
        let r = at..(at + step).min(c.len());
        let select = match mode {
            SliceMode::Decode => false,
            SliceMode::Select => true,
            SliceMode::Mixed => slice % 2 == 1,
        };
        if select {
            let mut sel = Vec::new();
            c.select(&everything, r.clone(), &mut sel, Some(&mut f))?;
            // NULL never matches: the selection is the slice's non-NULL slots.
            let mut part = Column::with_capacity(c.spec.data_type, r.len());
            c.decode_range(r.clone(), &mut part, None)?;
            let want: Vec<u32> = r
                .clone()
                .filter(|j| part.validity()[j - r.start])
                .map(|j| u32::try_from(j).unwrap())
                .collect();
            assert_eq!(sel, want, "select over {r:?}");
            for j in 0..part.len() {
                col.push(&part.get(j));
            }
        } else {
            c.decode_range(r.clone(), &mut col, Some(&mut f))?;
        }
        at = r.end;
        slice += 1;
    }
    f.finish(c, zone)?;
    Ok((0..col.len()).map(|j| col.get(j)).collect())
}

/// The directory zone of a slot holding `values`.
fn zone_of(t: DataType, values: &[Value]) -> Option<Zone> {
    let present: Vec<&Value> = values.iter().filter(|v| **v != Value::Null).collect();
    let nulls = u32::try_from(values.len() - present.len()).unwrap();
    crate::colblock::zoned(t).then(|| Zone::of(&present, nulls))
}

/// Item A6b (findings R3-M1, R4-L4, review of A3–A4 L1): a `FusedCheck` folded over slices of
/// 1, 7 and 1 024 slots, read by `decode_range`, by `select` or by both alternating, equals the
/// whole-chunk full check, for every type, DICT and NULLs included; a gap abandons it; and one
/// planted violation per F rule (G7 base, width and padding, G8 use, sort and code width, G9,
/// G13 with a zone that is not tight) fails both the fold and the full check with the same
/// rule. G10 (RLE) is item A8's.
#[test]
#[allow(clippy::too_many_lines)]
fn fused_check_folds_contiguous_slices() {
    let mut encodings = std::collections::BTreeSet::new();
    for t in TYPES {
        for (wide, nullable) in [(false, false), (true, false), (false, true), (true, true)] {
            let s = spec(t, nullable);
            let values: Vec<Value> = (0..2_100u32)
                .map(|j| {
                    if nullable && j % 5 == 2 {
                        Value::Null
                    } else {
                        // Narrow: 40 repeating seeds (dictionaries); wide: distinct ones.
                        value_of(t, if wide { j } else { (j * 7) % 40 }, wide)
                    }
                })
                .collect();
            let (e, bytes) = encode(s, &values);
            encodings.insert(format!("{e:?}"));
            let puts = u32::try_from(values.len()).unwrap();
            ValueChunk::full(bytes.clone(), s, puts).expect("a full check");
            let c = ValueChunk::structural(bytes, s, puts).unwrap();
            let zone = zone_of(t, &values);
            for step in [1, 7, 1_024] {
                for mode in [SliceMode::Decode, SliceMode::Select, SliceMode::Mixed] {
                    let got = fold(&c, step, mode, zone.as_ref())
                        .unwrap_or_else(|e| panic!("{t:?} {e:?} {step} {mode:?}: {e}"));
                    assert_eq!(got, values, "{t:?} {step} {mode:?}");
                }
            }
            // A gap abandons the check: it never completes.
            let mut f = FusedCheck::new(&c);
            let mut col = Column::empty(t);
            c.decode_range(0..1, &mut col, Some(&mut f)).unwrap();
            c.decode_range(2..c.len(), &mut col, Some(&mut f)).unwrap();
            assert!(!f.alive() && !f.complete(&c));
            assert_eq!(
                f.finish(&c, zone.as_ref()).unwrap_err(),
                "fused check incomplete"
            );
        }
    }
    // Extra targeted cases so Plain (short unique text), Rle (runny I64 + Bool), and DictFsst
    // (repeated structured payloads) are all folded and verified through FusedCheck.
    let extra_cases: Vec<(ColumnSpec, Vec<Value>)> = vec![
        (
            spec(DataType::Text, true),
            (0..12)
                .map(|j| {
                    if j % 5 == 0 {
                        Value::Null
                    } else {
                        Value::text(&format!("p{j}"))
                    }
                })
                .collect(),
        ),
        (
            spec(DataType::Int64, true),
            (0..2_000)
                .map(|j| {
                    if j % 97 == 0 {
                        Value::Null
                    } else {
                        i((j / 250) as i64 * 1_000_000)
                    }
                })
                .collect(),
        ),
        (
            spec(DataType::Bool, false),
            (0..2_000).map(|j| Value::Bool((j / 200) % 2 == 0)).collect(),
        ),
        (
            spec(DataType::Text, false),
            (0..2_000)
                .map(|j| {
                    Value::text(&format!(
                        r#"{{"event":"checkout","region":"eu-central","sku":"SKU-{:04}","note":"fulfillment"}}"#,
                        j % 200
                    ))
                })
                .collect(),
        ),
        (
            spec(DataType::Json, true),
            (0..500)
                .map(|j| {
                    if j % 37 == 0 {
                        Value::Null
                    } else if j % 53 == 0 {
                        Value::Json(
                            Json::parse(&format!(
                                r#"{{"cpu":"M{}","ram":{},"touch":{},"wt":{:.2},"tags":["pro","oled"]}}"#,
                                j % 4,
                                8 * (1 + (j % 4)),
                                j % 2 == 0,
                                1.1 + (j % 5) as f64 * 0.15
                            ))
                            .unwrap(),
                        )
                    } else {
                        Value::Json(
                            Json::parse(&format!(
                                r#"{{"cpu":"M{}","ram":{},"touch":{},"wt":{:.2},"sku":"SKU-{j:04}"}}"#,
                                j % 4,
                                8 * (1 + (j % 4)),
                                j % 2 == 0,
                                1.1 + (j % 5) as f64 * 0.15
                            ))
                            .unwrap(),
                        )
                    }
                })
                .collect(),
        ),
    ];
    for (s, values) in extra_cases {
        let (e, bytes) = encode(s, &values);
        encodings.insert(format!("{e:?}"));
        let puts = u32::try_from(values.len()).unwrap();
        ValueChunk::full(bytes.clone(), s, puts).expect("a full check");
        let c = ValueChunk::structural(bytes, s, puts).unwrap();
        let zone = zone_of(s.data_type, &values);
        for step in [1, 7, 1_024] {
            for mode in [SliceMode::Decode, SliceMode::Select, SliceMode::Mixed] {
                let got = fold(&c, step, mode, zone.as_ref())
                    .unwrap_or_else(|err| panic!("{e:?} {step} {mode:?}: {err}"));
                assert_eq!(got, values, "{e:?} {step} {mode:?}");
            }
        }
    }
    for e in [
        "For",
        "Float",
        "Bool",
        "Dict",
        "Plain",
        "Rle",
        "Fsst",
        "DictFsst",
        "JsonShredded",
    ] {
        assert!(encodings.contains(e), "{e} folded: {encodings:?}");
    }

    // Planted violations: each fails the fold at every slice size and the full check, with
    // the same rule.
    let ints = spec(DataType::Int64, false);
    let planted = |bytes: Arc<[u8]>, s: ColumnSpec, values: &[Value], rule: &str| {
        let puts = u32::try_from(values.len()).unwrap();
        let full = ValueChunk::full(bytes.clone(), s, puts).unwrap_err();
        assert!(full.starts_with(rule), "full, {rule}: {full}");
        let one = ValueChunk::full_zoned(
            bytes.clone(),
            s,
            puts,
            zone_of(s.data_type, values).as_ref(),
        )
        .unwrap_err();
        assert!(one.starts_with(rule), "one pass, {rule}: {one}");
        let c = ValueChunk::structural(bytes, s, puts).expect("structurally sound");
        for step in [1, 7, 1_024] {
            for mode in [SliceMode::Decode, SliceMode::Mixed] {
                let e = fold(&c, step, mode, zone_of(s.data_type, values).as_ref())
                    .expect_err("a planted violation");
                assert!(e.starts_with(rule), "fold {step} {mode:?}, {rule}: {e}");
            }
        }
    };
    // FOR over 0..100 (width 7, 700 bits: 4 padding bits).
    let hundred: Vec<Value> = (0..100).map(i).collect();
    let (e, good) = encode(ints, &hundred);
    assert_eq!(e, Encoding::For);
    let deltas: Vec<u64> = (0..100).collect();
    let mut repacked = good[..11].to_vec();
    pack(deltas.iter().copied(), 7, &mut repacked);
    assert_eq!(repacked, good[..good.len() - 4], "the FOR layout");
    // G7: a base below the minimum (every delta one higher, same width).
    let low_base = resealed(&good, |b| {
        let base = u64::from_le_bytes(b[2..10].try_into().unwrap()) - 1;
        b[2..10].copy_from_slice(&le(base));
        b.truncate(11);
        pack(deltas.iter().map(|d| d + 1), 7, b);
    });
    planted(low_base, ints, &hundred, "G7");
    // G7: a width above the minimal one.
    let wide = resealed(&good, |b| {
        b.truncate(10);
        b.push(8);
        pack(deltas.iter().copied(), 8, b);
    });
    planted(wide, ints, &hundred, "G7");
    // G7: padding bits set.
    let padded = resealed(&good, |b| {
        let n = b.len();
        b[n - 1] |= 0x80;
    });
    planted(padded, ints, &hundred, "G7");
    // G8: DICT over {0, 1e9}, eight values.
    let vals: Vec<Value> = (0..8)
        .map(|k| i(if k % 2 == 0 { 0 } else { 1_000_000_000 }))
        .collect();
    let (e, dict) = encode(ints, &vals);
    assert_eq!(e, Encoding::Dict);
    let codes_at = dict.len() - 4 - 1;
    // An unused entry (every code 0: the zone's maximum is then off too, but G8 comes first).
    planted(resealed(&dict, |b| b[codes_at] = 0), ints, &vals, "G8");
    // Entries not ascending.
    let swapped = resealed(&dict, |b| {
        let mut p = Vec::new();
        pack([1_000_000_000u64, 0], 30, &mut p);
        b[6 + 9..6 + 9 + 8].copy_from_slice(&p);
        b[codes_at] = 0b0101_0101;
    });
    planted(swapped, ints, &vals, "G8");
    // A code width above the minimal one.
    let width2 = resealed(&dict, |b| {
        b[codes_at - 1] = 2;
        b.truncate(codes_at);
        pack([0u64, 1, 0, 1, 0, 1, 0, 1], 2, b);
    });
    planted(width2, ints, &vals, "G8");
    // G9: PLAIN offsets [0, 4, 3] over "abc": the slice that reaches them fails, so the check
    // can never complete.
    let text = spec(DataType::Text, false);
    let mut b = vec![5, 0];
    b.extend_from_slice(&le(0));
    b.push(3);
    pack([0u64, 4, 3], 3, &mut b);
    b.extend_from_slice(b"abc");
    let decreasing = resealed(&[b, vec![0; 4]].concat(), |_| {});
    let c = ValueChunk::structural(decreasing.clone(), text, 2).unwrap();
    assert!(
        ValueChunk::full(decreasing, text, 2)
            .unwrap_err()
            .starts_with("G9")
    );
    for step in [1, 7] {
        let e = fold(&c, step, SliceMode::Decode, None).unwrap_err();
        assert!(e.starts_with("G9"), "{e}");
    }
    // G13: a zone that is not tight, or with another NULL count, fails the finish only.
    let c = ValueChunk::structural(good.clone(), ints, 100).unwrap();
    let loose = Zone::of(&[&i(-1), &i(99)], 0);
    let nulls = Zone::of(&[&i(0), &i(99)], 1);
    for z in [&loose, &nulls] {
        for step in [1, 7, 1_024] {
            let e = fold(&c, step, SliceMode::Mixed, Some(z)).unwrap_err();
            assert!(e.starts_with("G13"), "{e}");
        }
        assert!(c.check_zone(Some(z)).unwrap_err().starts_with("G13"));
    }
    fold(
        &c,
        7,
        SliceMode::Mixed,
        zone_of(DataType::Int64, &hundred).as_ref(),
    )
    .unwrap();
}

/// Item A10 (the word-wise lever): a FOR slot without NULLs decodes word-wise; for every width
/// 0–64 and lengths around the 8-byte window's end, every slice equals the byte-wise values
/// (`get`), with the fused check completing as before.
#[test]
fn word_wise_unpacking_equals_byte_wise() {
    let s = spec(DataType::Int64, false);
    for width in 0..=64u32 {
        for n in [1usize, 2, 7, 8, 9, 63, 64, 65, 200] {
            let span: u64 = if width == 64 {
                u64::MAX
            } else {
                (1u64 << width) - 1
            };
            let values: Vec<Value> = (0..n)
                .map(|j| {
                    let d = if n == 1 {
                        span
                    } else {
                        span / (n as u64 - 1) * j as u64
                    };
                    i((i64::MIN as u64).wrapping_add(d) as i64)
                })
                .collect();
            let (e, bytes) = encode(s, &values);
            if e != Encoding::For {
                continue;
            }
            let c = ValueChunk::full(bytes, s, u32::try_from(n).unwrap()).unwrap();
            let want: Vec<Value> = (0..n).map(|j| c.get(j).unwrap()).collect();
            assert_eq!(want, values, "width {width} n {n}");
            for step in [1, 3, 8, n] {
                let mut f = FusedCheck::new(&c);
                let mut col = Column::empty(DataType::Int64);
                let mut at = 0;
                while at < n {
                    let to = (at + step).min(n);
                    c.decode_range(at..to, &mut col, Some(&mut f)).unwrap();
                    at = to;
                }
                assert_eq!(decoded_of(&col), want, "width {width} n {n} step {step}");
                f.finish(&c, None).unwrap();
            }
        }
    }
}

fn decoded_of(col: &Column) -> Vec<Value> {
    (0..col.len()).map(|j| col.get(j)).collect()
}

/// Slices of `step` slots of `c` read by `select_i64` with `bounds` and one fused check;
/// returns the kept slots, their values and the check (or the first slice's error).
fn select_slices(
    c: &ValueChunk,
    step: usize,
    bounds: (i64, i64),
) -> Result<(Vec<usize>, Vec<Value>, FusedCheck), String> {
    let mut f = FusedCheck::new(c);
    let mut col = Column::empty(c.spec.data_type);
    let mut kept = Vec::new();
    let mut at = 0;
    while at < c.len() {
        let to = (at + step).min(c.len());
        let mut part = Vec::new();
        c.select_i64(at..to, bounds, Some(&mut f), &mut part, &mut col)?;
        kept.extend(part.iter().map(|x| x + at));
        at = to;
    }
    assert_eq!(col.validity(), vec![true; col.len()]);
    Ok((kept, decoded_of(&col), f))
}

/// The oracle of [`select_slices`]: the decoded values tested against the bounds.
fn select_oracle(c: &ValueChunk, (lo, hi): (i64, i64)) -> (Vec<usize>, Vec<Value>) {
    let all = decoded(c);
    let raw = |v: &Value| match v.physical() {
        Physical::I64(x) => x,
        other => panic!("{other:?}"),
    };
    let kept: Vec<usize> = (0..all.len())
        .filter(|j| (lo..=hi).contains(&raw(&all[*j])))
        .collect();
    let values = kept.iter().map(|j| all[*j].clone()).collect();
    (kept, values)
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    /// Item 27a/2 (lever L1): `select_i64` over slices equals decoding the slot and testing
    /// the bounds, for values anywhere in `i64` (the bias), bounds at, next to and beyond the
    /// values, and every width; its fused check completes and finishes as `decode_range`'s.
    #[test]
    fn select_i64_equals_decode_then_test(
        raw in proptest::collection::vec(any::<i64>(), 1..200),
        shift in 0u32..64,
        offset in any::<i64>(),
        picks in (any::<prop::sample::Index>(), any::<prop::sample::Index>()),
        nudge in (-2i64..=2, -2i64..=2),
        step in 1usize..80,
    ) {
        let values: Vec<i64> = raw.iter().map(|v| (v >> shift).wrapping_add(offset)).collect();
        let s = spec(DataType::Int64, false);
        let vals: Vec<Value> = values.iter().map(|v| i(*v)).collect();
        let (e, bytes) = encode(s, &vals);
        prop_assume!(e == Encoding::For);
        let c = ValueChunk::structural(bytes, s, u32::try_from(vals.len()).unwrap()).unwrap();
        prop_assert!(c.selects_i64());
        let lo = values[picks.0.index(values.len())].saturating_add(nudge.0);
        let hi = values[picks.1.index(values.len())].saturating_add(nudge.1);
        let zone = zone_of(DataType::Int64, &vals);
        for bounds in [(lo, hi), (lo, i64::MAX), (i64::MIN, hi), (i64::MIN, i64::MAX)] {
            let (kept, got, f) = select_slices(&c, step, bounds).unwrap();
            let (want_kept, want) = select_oracle(&c, bounds);
            prop_assert_eq!(&kept, &want_kept, "{:?}", bounds);
            prop_assert_eq!(&got, &want, "{:?}", bounds);
            prop_assert!(f.complete(&c));
            f.finish(&c, zone.as_ref()).unwrap();
        }
    }
}

/// Item 27a/2 (lever L1): `select_i64`'s bounds are inclusive at both ends, an empty result
/// (bounds above, below or reversed) and every row kept work, over negative values and a
/// Date slot; a slot with NULLs or DICT is not one it reads; G7 and G12 are reported at the
/// value (the check abandoned), and an F violation by the completed fused check.
#[test]
fn select_i64_bounds_and_checks() {
    let s = spec(DataType::Int64, false);
    let vals: Vec<Value> = (-50..50).map(i).collect();
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::For);
    let c = ValueChunk::full(bytes.clone(), s, 100).unwrap();
    let zone = zone_of(DataType::Int64, &vals);
    let at = |x: i64| usize::try_from(x + 50).unwrap();
    let cases: [((i64, i64), Vec<usize>); 9] = [
        ((-10, 10), (at(-10)..=at(10)).collect()),
        ((-50, 49), (0..100).collect()),
        ((i64::MIN, i64::MAX), (0..100).collect()),
        ((i64::MIN, -50), vec![0]),
        ((49, i64::MAX), vec![99]),
        ((7, 7), vec![at(7)]),
        ((50, 100), vec![]),
        ((-100, -51), vec![]),
        ((1, 0), vec![]),
    ];
    for (bounds, want) in cases {
        for step in [1, 7, 100] {
            let (kept, got, f) = select_slices(&c, step, bounds).unwrap();
            assert_eq!(kept, want, "{bounds:?} {step}");
            let want_values: Vec<Value> = want.iter().map(|j| vals[*j].clone()).collect();
            assert_eq!(got, want_values, "{bounds:?} {step}");
            f.finish(&c, zone.as_ref()).unwrap();
        }
    }
    // A Date slot (its own type range).
    let ds = spec(DataType::Date, false);
    let days: Vec<Value> = (19_990..20_000)
        .map(|d| Value::date_days(d).unwrap())
        .collect();
    let (_, dbytes) = encode(ds, &days);
    let dc = ValueChunk::full(dbytes.clone(), ds, 10).unwrap();
    let (kept, _, f) = select_slices(&dc, 3, (19_994, i64::MAX)).unwrap();
    assert_eq!(kept, (4..10).collect::<Vec<_>>());
    f.finish(&dc, zone_of(DataType::Date, &days).as_ref())
        .unwrap();
    // Not read: a slot with NULLs, a DICT slot.
    let ns = spec(DataType::Int64, true);
    let (_, nb) = encode(ns, &[i(1), Value::Null, i(9)]);
    assert!(!ValueChunk::full(nb, ns, 3).unwrap().selects_i64());
    let (e, db) = encode(s, &[i(0), i(1_000_000_000), i(0), i(1_000_000_000)]);
    assert_eq!(e, Encoding::Dict);
    assert!(!ValueChunk::full(db, s, 4).unwrap().selects_i64());
    // G7 at the value: base + delta overflows; the check is abandoned.
    let (_, two) = encode(s, &[i(0), i(3)]);
    let bad = resealed(&two, |b| b[2..10].copy_from_slice(&le(u64::MAX - 1)));
    let c = ValueChunk::structural(bad, s, 2).unwrap();
    let mut f = FusedCheck::new(&c);
    let e = c
        .select_i64(
            0..2,
            (i64::MIN, i64::MAX),
            Some(&mut f),
            &mut Vec::new(),
            &mut Column::empty(DataType::Int64),
        )
        .unwrap_err();
    assert!(e.starts_with("G7"), "{e}");
    assert!(!f.alive() && !f.complete(&c));
    // G12 at the value: a Date base past the type's range.
    let (_, dhi) = DataType::Date.i64_range().unwrap();
    let past = resealed(&dbytes, |b| b[2..10].copy_from_slice(&le(bias(dhi))));
    let c = ValueChunk::structural(past, ds, 10).unwrap();
    let e = select_slices(&c, 4, (i64::MIN, 0)).unwrap_err();
    assert!(e.starts_with("G12"), "{e}");
    // An F violation (a base below the minimum, the same values) passes every slice and fails
    // the completed fused check with G7.
    let low = resealed(&bytes, |b| {
        let base = u64::from_le_bytes(b[2..10].try_into().unwrap()) - 1;
        b[2..10].copy_from_slice(&le(base));
        b.truncate(11);
        pack(1..=100u64, 7, b);
    });
    let c = ValueChunk::structural(low, s, 100).unwrap();
    for step in [1, 7, 100] {
        let (kept, _, f) = select_slices(&c, step, (-10, 10)).unwrap();
        assert_eq!(kept, (at(-10)..=at(10)).collect::<Vec<_>>());
        assert!(f.finish(&c, zone.as_ref()).unwrap_err().starts_with("G7"));
    }
}

/// A structural FOR chunk of type `t` built by hand: `base`, `width` and the deltas `ds` as
/// given (canonical or not: no minimum base, no minimal width), CRC sealed.
fn for_chunk(t: DataType, base: u64, width: u8, ds: &[u64]) -> Result<ValueChunk, String> {
    let mut body = vec![Encoding::For as u8, 0];
    body.extend_from_slice(&base.to_le_bytes());
    body.push(width);
    pack(ds.iter().copied(), width, &mut body);
    let crc = crc32c::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    ValueChunk::structural(
        body.into(),
        spec(t, false),
        u32::try_from(ds.len()).unwrap(),
    )
}

/// `select_i64` against `decode_range` then the bounds over the slices `cuts` of `c`, each
/// with its own fused check: the same result or error, the same kept offsets and values
/// appended after what `kept` and `out` already held, all valid, and the same check state
/// after every slice and at the end.
fn select_equals_decode(c: &ValueChunk, cuts: &[usize], (lo, hi): (i64, i64)) {
    let t = c.spec.data_type;
    let (mut fa, mut fb) = (FusedCheck::new(c), FusedCheck::new(c));
    let first = Value::from_physical(t, Physical::I64(0));
    let (mut out, mut want) = (Column::empty(t), Column::empty(t));
    out.push(&first);
    want.push(&first);
    for w in cuts.windows(2) {
        let r = w[0]..w[1];
        let mut kept = vec![usize::MAX];
        let got = c.select_i64(r.clone(), (lo, hi), Some(&mut fa), &mut kept, &mut out);
        let mut dec = Column::empty(t);
        let expected = c.decode_range(r.clone(), &mut dec, Some(&mut fb));
        assert_eq!(got, expected, "{r:?} {lo} {hi}");
        let ColumnVec::Int64(v) = dec.data() else {
            panic!("an I64 column")
        };
        let mut want_kept = vec![usize::MAX];
        for (j, x) in v.iter().enumerate() {
            if (lo..=hi).contains(x) {
                want_kept.push(j);
                want.push(&Value::from_physical(t, Physical::I64(*x)));
            }
        }
        assert_eq!(kept, want_kept, "{r:?} {lo} {hi}");
        assert_eq!(decoded_of(&out), decoded_of(&want), "{r:?} {lo} {hi}");
        assert_eq!(out.validity(), want.validity(), "{r:?} {lo} {hi}");
        assert_eq!(format!("{fa:?}"), format!("{fb:?}"), "{r:?} {lo} {hi}");
        if got.is_err() {
            break;
        }
    }
    assert_eq!(fa.complete(c), fb.complete(c));
    assert_eq!(fa.finish(c, None), fb.finish(c, None));
}

/// Phase 30a item 1 (review of `0766432`, finding 6; kills M21): `select_i64` equals
/// `decode_range` then the bounds on hand-built structural chunks of every width 0–64, with
/// bases at 0, around the bias point and up to `u64::MAX`, canonical and corrupt (a G7
/// overflow), random and extreme deltas, bounds at the extremes and around the base and the
/// values, over two slices, appending to a non-empty `kept` and `out`.
#[test]
fn select_i64_equals_decode_on_structural_chunks_of_every_width() {
    use rand::{Rng, SeedableRng};
    let seed = rizzdb_seed::env_seed().unwrap_or(0x9E37_79B9_7F4A_7C15);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let (mut chunks, mut corrupt) = (0u64, 0u64);
    for width in 0u8..=64 {
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        let bases = [
            0,
            1,
            BIAS - 1,
            BIAS,
            BIAS + 1,
            u64::MAX - 1,
            u64::MAX,
            u64::MAX - mask,
            (u64::MAX - mask).wrapping_add(1),
            BIAS.wrapping_sub(mask),
            BIAS.wrapping_sub(mask / 2),
            rng.random(),
        ];
        for base in bases {
            for n in [1usize, 2, 9, 65] {
                for kind in 0..4 {
                    let ds: Vec<u64> = (0..n)
                        .map(|j| match kind {
                            0 => rng.random::<u64>() & mask,
                            1 => [0, mask, mask.saturating_sub(1), 1 & mask][j % 4],
                            2 => (j as u64) & mask,
                            _ => mask - ((j as u64) & mask),
                        })
                        .collect();
                    let c = for_chunk(DataType::Int64, base, width, &ds).unwrap();
                    chunks += 1;
                    let mut bounds = vec![i64::MIN, -1, 0, 1, i64::MAX];
                    for b in [base, base.wrapping_add(mask), base.wrapping_add(ds[n / 2])] {
                        let x = unbias(b);
                        bounds.extend([x.wrapping_sub(1), x, x.wrapping_add(1)]);
                    }
                    let cut = if n == 1 { 1 } else { rng.random_range(1..n) };
                    let mut pairs = vec![(i64::MIN, i64::MAX), (1, 0)];
                    for _ in 0..6 {
                        let lo = bounds[rng.random_range(0..bounds.len())];
                        let hi = bounds[rng.random_range(0..bounds.len())];
                        pairs.push((lo, hi));
                    }
                    for pair in pairs {
                        select_equals_decode(&c, &[0, cut, n], pair);
                    }
                    let mut all = Column::empty(DataType::Int64);
                    if c.decode_range(0..n, &mut all, None).is_err() {
                        corrupt += 1;
                    }
                }
            }
        }
    }
    assert!(
        corrupt > 100 && corrupt < chunks,
        "seed {seed}: {corrupt} of {chunks}"
    );
}

/// The block unpack of a FOR slot equals the values one by one (`get`): on hand-built chunks of
/// every width 0–64 and of 200 and 331 slots, canonical or with a G7 overflow or a G12 value
/// somewhere inside a block, read whole and in slices that start off a byte and off a block,
/// `decode_range` appends the values before the first violation and returns its error.
#[test]
fn block_unpacking_equals_the_values_one_by_one() {
    use rand::{Rng, SeedableRng};
    let seed = rizzdb_seed::env_seed().unwrap_or(0x51ED_270B_3A1C_99F5);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let (mut chunks, mut corrupt) = (0u64, 0u64);
    for t in [DataType::Int64, DataType::Date] {
        for width in 0u8..=64 {
            let mask = if width == 64 {
                u64::MAX
            } else {
                (1u64 << width) - 1
            };
            // Bases whose values stay in the type, leave it or overflow near the top delta.
            let bases = [
                BIAS,
                BIAS.wrapping_sub(mask / 2),
                u64::MAX - mask,
                (u64::MAX - mask).wrapping_add(mask / 3 + 1),
                BIAS + (1 << 31) - 1 - (mask / 2).min(1 << 20),
                rng.random(),
            ];
            for base in bases {
                for n in [200usize, 331] {
                    // Small deltas with a few at the top of the width (the violations, if any).
                    let mut ds: Vec<u64> =
                        (0..n).map(|_| rng.random::<u64>() & mask & 0xFF).collect();
                    for _ in 0..rng.random_range(0..3) {
                        ds[rng.random_range(0..n)] = mask;
                    }
                    let c = for_chunk(t, base, width, &ds).unwrap();
                    chunks += 1;
                    let a = rng.random_range(1..n / 2);
                    let b = rng.random_range(a..n);
                    for cuts in [vec![0, n], vec![0, a, b, n], vec![0, 7, 64, 65, 193, n]] {
                        let mut col = Column::empty(t);
                        let mut want = Column::empty(t);
                        let mut result = Ok(());
                        for w in cuts.windows(2) {
                            result = c.decode_range(w[0]..w[1], &mut col, None);
                            if result.is_err() {
                                break;
                            }
                        }
                        let mut expected = Ok(());
                        for j in 0..n {
                            match c.get(j) {
                                Ok(v) => want.push(&v),
                                Err(e) => {
                                    expected = Err(e);
                                    break;
                                }
                            }
                        }
                        let at = format!("seed {seed} {t:?} width {width} base {base} {cuts:?}");
                        assert_eq!(result, expected, "{at}");
                        assert_eq!(decoded_of(&col), decoded_of(&want), "{at}");
                        assert_eq!(col.validity(), want.validity(), "{at}");
                        corrupt += u64::from(result.is_err());
                    }
                }
            }
        }
    }
    assert!(
        corrupt > 100 && corrupt < 3 * chunks - 100,
        "seed {seed}: {corrupt} of {chunks}"
    );
}

/// Phase 30a item 1 (review of `0766432`, findings 1 and 6; kills M16): a G7 overflow and a G12
/// value at a slot the bounds drop are still errors, the values kept before them are the
/// checked ones, and the F rules of the completed check (padding, a non-minimal width) hold
/// on the arm where no value passes.
#[test]
fn select_i64_checks_the_values_it_drops() {
    // G7 at the slots 3 and 4: bounds that keep, exclude or reverse.
    let c = for_chunk(DataType::Int64, u64::MAX - 5, 3, &[0, 1, 5, 6, 0]).unwrap();
    let bounds = [
        (i64::MAX - 5, i64::MAX - 5),
        (0, 1),
        (1, 0),
        (i64::MIN, i64::MAX),
        (i64::MAX, i64::MAX),
    ];
    for b in bounds {
        let mut f = FusedCheck::new(&c);
        let (mut kept, mut out) = (Vec::new(), Column::empty(DataType::Int64));
        let e = c
            .select_i64(0..5, b, Some(&mut f), &mut kept, &mut out)
            .unwrap_err();
        assert!(e.starts_with("G7"), "{b:?}: {e}");
        assert!(!f.alive(), "{b:?}");
        assert!(kept.iter().all(|k| *k < 3), "{b:?}: {kept:?}");
        assert_eq!(kept.len(), out.len());
        let e = c
            .select_i64(3..5, b, None, &mut kept, &mut out)
            .unwrap_err();
        assert!(e.starts_with("G7"), "{b:?}: {e}");
    }
    // G12 at a Date slot's values, with bounds that exclude every value.
    let (dlo, dhi) = DataType::Date.i64_range().unwrap();
    for (base, ds) in [
        (bias(dhi) - 1, [0u64, 1, 2, 0]),
        (bias(dlo) - 1, [1, 2, 0, 3]),
    ] {
        let c = for_chunk(DataType::Date, base, 2, &ds).unwrap();
        for b in [
            (1, 0),
            (i64::MIN, dlo - 10),
            (dhi + 10, i64::MAX),
            (dlo, dhi),
        ] {
            let e = c
                .select_i64(
                    0..4,
                    b,
                    None,
                    &mut Vec::new(),
                    &mut Column::empty(DataType::Date),
                )
                .unwrap_err();
            assert!(e.starts_with("G12"), "{b:?}: {e}");
        }
    }
    // Padding bits and a non-minimal width: F violations of the completed check, nothing kept
    // or some kept.
    let s = spec(DataType::Int64, false);
    let mut body = vec![Encoding::For as u8, 0];
    body.extend_from_slice(&bias(10).to_le_bytes());
    body.push(3);
    pack([0u64, 7, 3], 3, &mut body);
    *body.last_mut().unwrap() |= 0x80;
    let crc = crc32c::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    let padded = ValueChunk::structural(body.into(), s, 3).unwrap();
    let wide = for_chunk(DataType::Int64, bias(10), 5, &[0, 7, 3]).unwrap();
    for (c, rule) in [(&padded, "padding"), (&wide, "not minimal")] {
        for b in [(1, 0), (100, 200), (-5, 3), (10, 17)] {
            let mut f = FusedCheck::new(c);
            c.select_i64(
                0..3,
                b,
                Some(&mut f),
                &mut Vec::new(),
                &mut Column::empty(DataType::Int64),
            )
            .unwrap();
            let e = f.finish(c, None).unwrap_err();
            assert!(e.contains(rule), "{b:?}: {e}");
        }
    }
}

/// Phase 30a item 1 (review of `0766432`, finding 1; kills M13): a slice that does not start at
/// the check's next slot abandons the fused check (a first slice after a gap, a later one), as
/// `decode_range` does; empty slices at the start, in the middle and at the end do not.
#[test]
fn select_i64_abandons_the_fused_check_after_a_gap() {
    let c = for_chunk(DataType::Int64, bias(10), 3, &[0, 7, 3]).unwrap();
    let select = |r: Range<usize>, f: &mut FusedCheck, kept: &mut Vec<usize>| {
        c.select_i64(
            r,
            (0, 100),
            Some(f),
            kept,
            &mut Column::empty(DataType::Int64),
        )
        .unwrap();
    };
    for gap in [[1..3, 3..3], [0..1, 2..3]] {
        let mut f = FusedCheck::new(&c);
        let mut g = FusedCheck::new(&c);
        for r in gap {
            select(r.clone(), &mut f, &mut Vec::new());
            c.decode_range(r, &mut Column::empty(DataType::Int64), Some(&mut g))
                .unwrap();
        }
        assert!(!f.alive() && !f.complete(&c), "{f:?}");
        assert_eq!(format!("{f:?}"), format!("{g:?}"));
        assert_eq!(f.finish(&c, None).unwrap_err(), "fused check incomplete");
    }
    let mut f = FusedCheck::new(&c);
    let mut kept = Vec::new();
    for r in [0..0, 0..2, 2..2, 2..3, 3..3] {
        select(r, &mut f, &mut kept);
    }
    assert_eq!(kept, vec![0, 1, 0]);
    f.finish(&c, None).unwrap();
}

/// A DICT Text gather shares each entry among the slots that hold it (when the entries are few
/// against the slots asked) and equals the per-slot values on both paths, NULLs included; a
/// code ≥ k is G8 on the shared path too.
#[test]
fn dict_text_gather_shares_entries_and_checks_codes() {
    let words = ["a0", "b1", "c2", "d3", "e4", "f5", "g6", "h7", "i8", "j9"];
    let vals: Vec<Value> = (0..64)
        .map(|n| {
            if n % 7 == 0 {
                Value::Null
            } else {
                Value::text(words[n % 10])
            }
        })
        .collect();
    let s = spec(DataType::Text, true);
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::Dict);
    let c = ValueChunk::structural(bytes, s, 64).unwrap();
    // k = 10: three slots or more take the shared path, one or two the per-slot one.
    for sel in [
        (0..64).collect::<Vec<u32>>(),
        vec![1, 9, 33],
        vec![7],
        vec![3, 60],
    ] {
        let mut col = Column::with_capacity(DataType::Text, sel.len());
        c.gather(&sel, &mut col).unwrap();
        let got: Vec<Value> = (0..col.len()).map(|i| col.get(i)).collect();
        let want: Vec<Value> = sel.iter().map(|i| vals[*i as usize].clone()).collect();
        assert_eq!(got, want, "{sel:?}");
    }
    // Non-nullable: the last code byte holds four 2-bit codes; 0xFF makes them 3 (k = 3).
    let s = spec(DataType::Text, false);
    let vals: Vec<Value> = (0..8).map(|n| Value::text(words[n % 3])).collect();
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::Dict);
    let bad = resealed(&bytes, |b| {
        let n = b.len();
        b[n - 1] = 0xFF;
    });
    let c = ValueChunk::structural(bad, s, 8).unwrap();
    let all: Vec<u32> = (0..8).collect();
    let err = c
        .gather(&all, &mut Column::with_capacity(DataType::Text, 8))
        .unwrap_err();
    assert!(err.starts_with("G8"), "{err}");
}

/// A DICT Int64 decode over at least as many slots as entries shares each entry; it equals the
/// values on both sides of that cutoff, NULLs included; a code ≥ k is G8 there too.
#[test]
fn dict_i64_decode_shares_entries_and_checks_codes() {
    let s = spec(DataType::Int64, true);
    let vals: Vec<Value> = (0..64)
        .map(|n| {
            if n % 7 == 0 {
                Value::Null
            } else {
                i((n % 10) * 1_000_000_007)
            }
        })
        .collect();
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::Dict);
    let c = ValueChunk::structural(bytes, s, 64).unwrap();
    // k = 10: ranges of ten slots or more take the shared path, shorter ones the per-slot one.
    for r in [0..64, 3..13, 20..41, 5..9, 63..64, 7..7] {
        let mut col = Column::with_capacity(DataType::Int64, r.len());
        c.decode_range(r.clone(), &mut col, None).unwrap();
        let got: Vec<Value> = (0..col.len()).map(|j| col.get(j)).collect();
        assert_eq!(got, vals[r.clone()].to_vec(), "{r:?}");
    }
    // Non-nullable over {0, 1e9, 2e9}: 2-bit codes; 0xFF makes the last four 3 (k = 3).
    let s = spec(DataType::Int64, false);
    let vals: Vec<Value> = (0..8).map(|n| i((n % 3) * 1_000_000_000)).collect();
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::Dict);
    let bad = resealed(&bytes, |b| {
        let n = b.len();
        b[n - 1] = 0xFF;
    });
    let c = ValueChunk::structural(bad, s, 8).unwrap();
    let err = c
        .decode_range(0..8, &mut Column::with_capacity(DataType::Int64, 8), None)
        .unwrap_err();
    assert!(err.starts_with("G8"), "{err}");
}

/// A FOR gather without NULLs reads each slot word-wise where its 8-byte window fits and byte
/// by byte at the tail and for widths above 56; it equals the values at every width.
#[test]
fn for_gather_equals_values_at_every_width() {
    let s = spec(DataType::Int64, false);
    let mut widths = std::collections::BTreeSet::new();
    for spread in [1i64, 3, 1_000, 1 << 40, 1 << 57, i64::MAX] {
        let vals: Vec<Value> = (0..300i64)
            .map(|n| i(-7 + (n * 7_919 % 300) * (spread / 300).max(1) % spread))
            .collect();
        let (e, bytes) = encode(s, &vals);
        if e != Encoding::For {
            continue;
        }
        widths.insert(bytes[10]);
        let c = ValueChunk::structural(bytes, s, 300).unwrap();
        for sel in [
            (0..300).collect::<Vec<u32>>(),
            vec![0, 1, 298, 299],
            (0..300).step_by(37).collect(),
        ] {
            let mut col = Column::with_capacity(DataType::Int64, sel.len());
            c.gather(&sel, &mut col).unwrap();
            let got: Vec<Value> = (0..col.len()).map(|j| col.get(j)).collect();
            let want: Vec<Value> = sel.iter().map(|j| vals[*j as usize].clone()).collect();
            assert_eq!(got, want, "spread {spread}, {sel:?}");
        }
    }
    // Narrow, middle and above-56 widths were read.
    assert!(
        widths.len() >= 4 && widths.iter().any(|w| *w > 56),
        "{widths:?}"
    );
}

/// A fully checked chunk's FOR values are decoded without the tests its check made (the type's
/// range, `base + delta`): the same values as the structurally checked chunk of the same
/// bytes, over cuts anywhere, by `decode_range` and by `select_i64`, at every width.
#[test]
fn a_fully_checked_chunk_decodes_as_the_structural_one() {
    use rand::{Rng, SeedableRng};
    let seed = rizzdb_seed::env_seed().unwrap_or(0x0117_C0DE);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let mut fors = 0;
    for t in [DataType::Int64, DataType::Date] {
        for bits in 0u32..=63 {
            let n = rng.random_range(65..700usize);
            let span = if t == DataType::Date {
                bits.min(20)
            } else {
                bits
            };
            let base = if t == DataType::Date {
                rng.random_range(-1000i64..1000)
            } else if bits >= 62 {
                i64::MIN
            } else {
                rng.random_range(-(1i64 << 61)..1 << 61)
            };
            let values: Vec<Value> = (0..n)
                .map(|_| {
                    let d = rng.random::<u64>() >> (63 - span) >> 1;
                    Value::from_physical(t, Physical::I64(base.wrapping_add_unsigned(d)))
                })
                .collect();
            let s = spec(t, false);
            let (encoding, bytes) = encode(s, &values);
            if encoding != Encoding::For {
                continue;
            }
            fors += 1;
            let puts = u32::try_from(n).unwrap();
            let full = ValueChunk::full(bytes.clone(), s, puts).unwrap();
            let structural = ValueChunk::structural(bytes, s, puts).unwrap();
            assert_eq!(
                (full.checked(), structural.checked()),
                (Checked::Full, Checked::Structural)
            );
            let (a, b) = (rng.random_range(0..n), rng.random_range(0..n));
            let (a, b) = (a.min(b), a.max(b));
            for cuts in [
                vec![0, n],
                vec![0, a, b, n],
                vec![0, 7, 64, 65, n],
                vec![a, b],
            ] {
                let decode = |c: &ValueChunk| {
                    let mut col = Column::empty(t);
                    for w in cuts.windows(2) {
                        c.decode_range(w[0]..w[1], &mut col, None).unwrap();
                    }
                    decoded_of(&col)
                };
                let at = format!("seed {seed} {t:?} bits {bits} {cuts:?}");
                assert_eq!(decode(&full), decode(&structural), "{at}");
                assert_eq!(
                    decode(&full),
                    values[cuts[0]..*cuts.last().unwrap()],
                    "{at}"
                );
                // Bounds through the values.
                let raw = |v: &Value| match v.physical() {
                    Physical::I64(x) => x,
                    other => panic!("{other:?}"),
                };
                let (x, y) = (raw(&values[a]), raw(&values[b]));
                let bounds = (x.min(y), x.max(y));
                let select = |c: &ValueChunk| {
                    let mut col = Column::empty(t);
                    let mut kept = Vec::new();
                    for w in cuts.windows(2) {
                        let mut part = Vec::new();
                        c.select_i64(w[0]..w[1], bounds, None, &mut part, &mut col)
                            .unwrap();
                        kept.extend(part.iter().map(|k| k + w[0]));
                    }
                    (kept, decoded_of(&col))
                };
                assert_eq!(select(&full), select(&structural), "{at}");
            }
        }
    }
    assert!(fors > 100, "seed {seed}: {fors} FOR chunks");
}

/// Splitting a multibyte UTF-8 codepoint across PLAIN or DICT offsets is rejected (G12) even
/// though the concatenated byte buffer is valid UTF-8.
#[test]
fn full_zoned_rejects_utf8_split_across_offsets() {
    let s = spec(DataType::Text, false);
    // "éa" = [0xC3, 0xA9, 0x61]; offsets [0, 1, 3] cut inside 'é' (0xA9 is a continuation byte).
    let mut plain = vec![Encoding::Plain as u8, 0];
    put_for_u64(&[0, 1, 3], &mut plain);
    plain.extend_from_slice("éa".as_bytes());
    let crc = crc32c::crc32c(&plain);
    plain.extend_from_slice(&crc.to_le_bytes());
    let plain_bytes: Arc<[u8]> = plain.into();
    let err = ValueChunk::full(plain_bytes.clone(), s, 2).unwrap_err();
    assert!(err.starts_with("G12"), "{err}");
    let err = ValueChunk::full_zoned(plain_bytes, s, 2, None).unwrap_err();
    assert!(err.starts_with("G12"), "{err}");

    // Same split inside a DICT Text chunk's 2-entry dictionary (entries [0..1] and [1..3]).
    let mut dict = vec![Encoding::Dict as u8, 0];
    dict.extend_from_slice(&2u32.to_le_bytes());
    put_for_u64(&[0, 1, 3], &mut dict);
    dict.extend_from_slice("éa".as_bytes());
    dict.push(1); // code width = 1 bit
    dict.push(0b10); // codes [0, 1]
    let crc = crc32c::crc32c(&dict);
    dict.extend_from_slice(&crc.to_le_bytes());
    let dict_bytes: Arc<[u8]> = dict.into();
    let err = ValueChunk::full(dict_bytes.clone(), s, 2).unwrap_err();
    assert!(err.starts_with("G12"), "{err}");
    let err = ValueChunk::full_zoned(dict_bytes, s, 2, None).unwrap_err();
    assert!(err.starts_with("G12"), "{err}");
}

/// `ValueChunk::get` decodes each encoding directly and matches `decode_range` for every slot,
/// including NULLs, edge floats, extreme integers, and multibyte UTF-8.
#[test]
fn get_matches_decode_range_across_all_encodings() {
    let cases: Vec<(DataType, bool, Vec<Value>)> = vec![
        (
            DataType::Int64,
            true,
            vec![
                Value::Int64(i64::MIN),
                Value::Null,
                Value::Int64(0),
                Value::Int64(42),
                Value::Int64(i64::MAX),
            ],
        ),
        (
            DataType::Int64,
            false,
            (0..64)
                .map(|i| Value::Int64(if i % 2 == 0 { -1_000_000 } else { 1_000_000 }))
                .collect(),
        ),
        (
            DataType::Float64,
            true,
            vec![
                Value::Float64(F64::new(f64::NEG_INFINITY)),
                Value::Null,
                Value::Float64(F64::new(0.0)),
                Value::Float64(F64::new(3.5)),
                Value::Float64(F64::new(f64::INFINITY)),
                Value::Float64(F64::new(f64::NAN)),
            ],
        ),
        (
            DataType::Bool,
            true,
            vec![
                Value::Bool(false),
                Value::Null,
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(true),
            ],
        ),
        (
            DataType::Text,
            true,
            (0..32)
                .map(|i| match i % 4 {
                    0 => Value::Null,
                    1 => Value::text(""),
                    2 => Value::text("café"),
                    _ => Value::text("žluťoučký"),
                })
                .collect(),
        ),
        (
            DataType::Text,
            false,
            (0..12)
                .map(|i| Value::text(&format!("unique-{i}-čřšž")))
                .collect(),
        ),
    ];
    for (dt, nullable, vals) in cases {
        let s = spec(dt, nullable);
        let (_, bytes) = encode(s, &vals);
        let refs: Vec<&Value> = vals.iter().filter(|v| !matches!(v, Value::Null)).collect();
        let nulls = vals.iter().filter(|v| matches!(v, Value::Null)).count() as u32;
        let zone = crate::colblock::zoned(dt).then(|| Zone::of(&refs, nulls));
        let chunk = ValueChunk::full_zoned(bytes, s, vals.len() as u32, zone.as_ref()).unwrap();
        let mut col = Column::with_capacity(dt, vals.len());
        chunk.decode_range(0..vals.len(), &mut col, None).unwrap();
        for (i, want) in vals.iter().enumerate() {
            assert_eq!(chunk.get(i).unwrap(), *want, "{dt:?} slot {i}");
            assert_eq!(col.get(i), *want, "{dt:?} decode_range slot {i}");
        }
    }
}

/// `ValueChunk::select_text` and `select_text_candidates` match decode-then-filter on both
/// `PLAIN` and `DICT` text chunks (with and without NULLs, empty strings, multibyte UTF-8,
/// boundary-straddling substrings, `LIKE` and `NOT LIKE`, subranges, and fused checks).
#[test]
fn select_text_equals_decode_then_filter() {
    // Include adjacent rows whose concatenation forms "abcd" ("..ab" + "cd..") to verify
    // whole-buffer search never matches across row boundaries.
    let mut plain_vals: Vec<Value> = vec![
        Value::text("xxab"),
        Value::text("cdyy"),
        Value::text(""),
        Value::text("čřab_cdž"),
    ];
    for i in 0..90 {
        plain_vals.push(if i % 9 == 0 {
            Value::Null
        } else if i % 13 == 0 {
            Value::text("")
        } else if i % 7 == 0 {
            Value::text(&format!("row-{i}-kiba-end"))
        } else if i % 5 == 0 {
            Value::text(&format!("pref-čř-{i}"))
        } else {
            Value::text(&format!("other-{i}-tail"))
        });
    }
    let dict_vals: Vec<Value> = (0..96)
        .map(|i| match i % 6 {
            0 => Value::Null,
            1 => Value::text("alpha-kiba"),
            2 => Value::text("beta-ab"),
            3 => Value::text("cd-gamma"),
            4 => Value::text("čř-delta"),
            _ => Value::text(""),
        })
        .collect();
    let plain_non_null: Vec<Value> = plain_vals
        .iter()
        .enumerate()
        .map(|(i, v)| match v {
            Value::Null => Value::text(&format!("nonnull-{i}")),
            other => other.clone(),
        })
        .collect();
    let dict_non_null: Vec<Value> = dict_vals
        .iter()
        .map(|v| match v {
            Value::Null => Value::text("alpha-kiba"),
            other => other.clone(),
        })
        .collect();

    let patterns = [
        ("%kiba%", false),
        ("%kiba%", true),
        ("%abcd%", false),
        ("%abcd%", true),
        ("%ab%", false),
        ("%čř%", false),
        ("pref-%", false),
        ("%-end", false),
        ("%row%end%", false),
        ("____", false),
        ("", false),
        ("", true),
        ("%%", false),
        ("%%", true),
    ];

    // Short unique strings (< FSST_MIN_BYTES) exercise Plain; longer unique strings exercise Fsst;
    // structured repeated strings exercise DictFsst; short repeated strings exercise Dict.
    let short_plain_vals: Vec<Value> = (0..70)
        .map(|k| match k {
            0 | 18 | 66 => Value::Null,
            1 => Value::text("kiba"),
            2 => Value::text("čř1"),
            3 => Value::text("pref-1"),
            4 => Value::text("1-end"),
            5 => Value::text("abcd"),
            _ => Value::text(&format!("x{k}")),
        })
        .collect();
    let short_plain_nn: Vec<Value> = short_plain_vals
        .iter()
        .map(|v| match v {
            Value::Null => Value::text("p0"),
            other => other.clone(),
        })
        .collect();
    let dict_fsst_vals: Vec<Value> = (0..800)
        .map(|k| {
            if k % 17 == 0 {
                Value::Null
            } else {
                let b = k % 40;
                let tag = match b % 5 {
                    0 => "kiba",
                    1 => "abcd",
                    2 => "čř",
                    3 => "row-end",
                    _ => "plain",
                };
                Value::text(&format!(
                    r#"{{"prefix":"pref-val","bucket":"b{:02}","marker":"{}","payload":"standard fulfillment text-end"}}"#,
                    b, tag
                ))
            }
        })
        .collect();
    let dict_fsst_nn: Vec<Value> = dict_fsst_vals
        .iter()
        .map(|v| match v {
            Value::Null => Value::text(
                r#"{"prefix":"pref-val","bucket":"b99","marker":"kiba","payload":"standard fulfillment text-end"}"#,
            ),
            other => other.clone(),
        })
        .collect();

    for (name, nullable, vals, want_enc) in [
        ("plain-null", true, &short_plain_vals, Encoding::Plain),
        ("plain-nn", false, &short_plain_nn, Encoding::Plain),
        ("fsst-null", true, &plain_vals, Encoding::Fsst),
        ("fsst-nn", false, &plain_non_null, Encoding::Fsst),
        ("dict-null", true, &dict_vals, Encoding::Dict),
        ("dict-nn", false, &dict_non_null, Encoding::Dict),
        ("dict-fsst-null", true, &dict_fsst_vals, Encoding::DictFsst),
        ("dict-fsst-nn", false, &dict_fsst_nn, Encoding::DictFsst),
    ] {
        let s = spec(DataType::Text, nullable);
        let (enc, bytes) = encode(s, vals);
        assert_eq!(enc, want_enc, "{name}");
        let n = vals.len();
        let structural = ValueChunk::structural(bytes.clone(), s, n as u32).unwrap();
        let refs: Vec<&Value> = vals.iter().filter(|v| !matches!(v, Value::Null)).collect();
        let nulls = vals.iter().filter(|v| matches!(v, Value::Null)).count() as u32;
        let zone = Zone::of(&refs, nulls);
        let full = ValueChunk::full_zoned(bytes, s, n as u32, Some(&zone)).unwrap();

        for (pat, negated) in patterns {
            let tf = TextFilter::like(rizzdb_core::ColumnId::ZERO, pat, negated);
            let want_idx: Vec<usize> = vals
                .iter()
                .enumerate()
                .filter_map(|(i, v)| tf.matches(v).then_some(i))
                .collect();
            let want_vals: Vec<Value> = want_idx.iter().map(|&i| vals[i].clone()).collect();

            for (mode, chunk) in [("structural", &structural), ("full", &full)] {
                let mask = chunk.dict_text_matches(&tf).unwrap();
                // Whole chunk with fused check + out = Some
                let mut f = FusedCheck::new(chunk);
                let mut kept = Vec::new();
                let mut col = Column::empty(DataType::Text);
                chunk
                    .select_text(
                        0..n,
                        &tf,
                        mask.as_deref(),
                        Some(&mut f),
                        &mut kept,
                        Some(&mut col),
                    )
                    .unwrap();
                f.finish(chunk, Some(&zone)).unwrap();
                assert_eq!(kept, want_idx, "{name} {mode} {pat} neg={negated}");
                assert_eq!(
                    decoded_of(&col),
                    want_vals,
                    "{name} {mode} {pat} neg={negated}"
                );

                // Sliced across boundaries with out = None and fused check
                let mut f2 = FusedCheck::new(chunk);
                let mut kept_sliced = Vec::new();
                for cut in [0..17, 17..65, 65..n] {
                    let mut part = Vec::new();
                    chunk
                        .select_text(
                            cut.clone(),
                            &tf,
                            mask.as_deref(),
                            Some(&mut f2),
                            &mut part,
                            None,
                        )
                        .unwrap();
                    kept_sliced.extend(part.into_iter().map(|x| x + cut.start));
                }
                f2.finish(chunk, Some(&zone)).unwrap();
                assert_eq!(
                    kept_sliced, want_idx,
                    "sliced {name} {mode} {pat} neg={negated}"
                );

                // Candidate selection on every 3rd row
                let sel: Vec<u32> = (0..n as u32).step_by(3).collect();
                let want_cand_idx: Vec<usize> = sel
                    .iter()
                    .enumerate()
                    .filter_map(|(x, &slot)| tf.matches(&vals[slot as usize]).then_some(x))
                    .collect();
                let want_cand_vals: Vec<Value> = want_cand_idx
                    .iter()
                    .map(|&x| vals[sel[x] as usize].clone())
                    .collect();
                let mut cand_kept = Vec::new();
                let mut cand_col = Column::empty(DataType::Text);
                chunk
                    .select_text_candidates(&sel, &tf, &mut cand_kept, Some(&mut cand_col))
                    .unwrap();
                assert_eq!(
                    cand_kept, want_cand_idx,
                    "cand {name} {mode} {pat} neg={negated}"
                );
                assert_eq!(
                    decoded_of(&cand_col),
                    want_cand_vals,
                    "cand vals {name} {mode} {pat} neg={negated}"
                );

                // Dictionary-preserving code paths on DictText / DictFsst chunks
                if let Some(dict) = chunk.text_dict().unwrap() {
                    let mut dict_kept = Vec::new();
                    let mut dict_col = dict.column(n);
                    let mut f_dict = FusedCheck::new(chunk);
                    chunk
                        .select_text_codes(
                            0..n,
                            &tf,
                            &dict,
                            mask.as_deref(),
                            Some(&mut f_dict),
                            &mut dict_kept,
                            &mut dict_col,
                        )
                        .unwrap();
                    f_dict.finish(chunk, Some(&zone)).unwrap();
                    assert!(matches!(dict_col.data(), ColumnVec::Dict(_)));
                    assert_eq!(
                        dict_kept, want_idx,
                        "dict_codes {name} {mode} {pat} neg={negated}"
                    );
                    assert_eq!(
                        decoded_of(&dict_col),
                        want_vals,
                        "dict_codes vals {name} {mode} {pat} neg={negated}"
                    );

                    let mut dict_cand_kept = Vec::new();
                    let mut dict_cand_col = dict.column(sel.len());
                    chunk
                        .select_text_candidates_codes(
                            &sel,
                            &tf,
                            &dict,
                            mask.as_deref(),
                            &mut dict_cand_kept,
                            &mut dict_cand_col,
                        )
                        .unwrap();
                    assert!(matches!(dict_cand_col.data(), ColumnVec::Dict(_)));
                    assert_eq!(
                        dict_cand_kept, want_cand_idx,
                        "dict_cand {name} {mode} {pat} neg={negated}"
                    );
                    assert_eq!(
                        decoded_of(&dict_cand_col),
                        want_cand_vals,
                        "dict_cand vals {name} {mode} {pat} neg={negated}"
                    );
                }
            }
        }
    }
}

#[test]
fn rle_fsst_and_dict_fsst_rules_ratios_and_dict_reuse() {
    // 1. RLE Int64: 10 runs of 400 values each across a wide range -> RLE beats FOR and DICT.
    let i64_vals: Vec<Value> = (0..4_000)
        .map(|k| i((k / 400) as i64 * 100_000_000))
        .collect();
    let s_i64 = spec(DataType::Int64, false);
    let (e_i64, b_i64) = encode(s_i64, &i64_vals);
    assert_eq!(e_i64, Encoding::Rle);
    assert!(
        b_i64.len() < 150,
        "RLE i64 should be tiny, got {}",
        b_i64.len()
    );
    let z_i64 = zone_of(DataType::Int64, &i64_vals);
    let c_i64 = ValueChunk::full_zoned(b_i64, s_i64, 4_000, z_i64.as_ref()).unwrap();
    for idx in [0, 399, 400, 1999, 3999] {
        assert_eq!(c_i64.get(idx).unwrap(), i64_vals[idx]);
    }

    // 2. RLE Bool: alternating blocks of 500 -> RLE beats raw 500-byte bitmap by > 10x.
    let bool_vals: Vec<Value> = (0..4_000)
        .map(|k| Value::Bool((k / 500) % 2 == 1))
        .collect();
    let s_bool = spec(DataType::Bool, false);
    let (e_bool, b_bool) = encode(s_bool, &bool_vals);
    assert_eq!(e_bool, Encoding::Rle);
    assert!(
        b_bool.len() < 50,
        "RLE bool should be tiny, got {}",
        b_bool.len()
    );
    let z_bool = zone_of(DataType::Bool, &bool_vals);
    let c_bool = ValueChunk::full_zoned(b_bool, s_bool, 4_000, z_bool.as_ref()).unwrap();
    for idx in [0, 499, 500, 3999] {
        assert_eq!(c_bool.get(idx).unwrap(), bool_vals[idx]);
    }

    // 3. RLE canonical rejections: adjacent equal runs, non-ascending ends, invalid bool first.
    let mut bad_adj = vec![Encoding::Rle as u8, 0];
    bad_adj.extend_from_slice(&2u32.to_le_bytes());
    put_for_u64(&[2, 4], &mut bad_adj);
    put_for_u64(&[bias(7), bias(7)], &mut bad_adj);
    let len0 = bad_adj.len();
    seal(&mut bad_adj, 0);
    assert!(len0 > 0);
    let err = ValueChunk::full(bad_adj.into(), s_i64, 4).unwrap_err();
    assert!(err.starts_with("G7"), "adjacent equal RLE: {err}");

    let mut bad_ends = vec![Encoding::Rle as u8, 0];
    bad_ends.extend_from_slice(&2u32.to_le_bytes());
    put_for_u64(&[4, 4], &mut bad_ends);
    put_for_u64(&[bias(1), bias(2)], &mut bad_ends);
    seal(&mut bad_ends, 0);
    let err = ValueChunk::full(bad_ends.into(), s_i64, 4).unwrap_err();
    assert!(err.starts_with("G7"), "non-ascending RLE ends: {err}");

    let mut bad_bool = vec![Encoding::Rle as u8, 0];
    bad_bool.extend_from_slice(&1u32.to_le_bytes());
    put_for_u64(&[4], &mut bad_bool);
    bad_bool.push(2); // invalid bool first byte
    seal(&mut bad_bool, 0);
    let err = ValueChunk::structural(bad_bool.into(), s_bool, 4).unwrap_err();
    assert!(err.starts_with("G7"), "invalid RLE bool first: {err}");

    // 4. FSST on unique structured JSON payloads: > 3x smaller than PLAIN.
    let fsst_vals: Vec<Value> = (0..1_000)
        .map(|k| {
            Value::text(&format!(
                r#"{{"event":"checkout","region":"eu-central","order_id":{k:08},"detail":"standard fulfillment payload"}}"#
            ))
        })
        .collect();
    let s_txt = spec(DataType::Text, false);
    let (e_fsst, b_fsst) = encode(s_txt, &fsst_vals);
    assert_eq!(e_fsst, Encoding::Fsst);
    let raw_bytes: usize = fsst_vals
        .iter()
        .map(|v| match v {
            Value::Text(s) => s.len(),
            _ => 0,
        })
        .sum();
    assert!(
        raw_bytes > b_fsst.len() * 3,
        "expected >3x FSST compression: raw={raw_bytes}, enc={}",
        b_fsst.len()
    );
    let z_fsst = zone_of(DataType::Text, &fsst_vals);
    let c_fsst = ValueChunk::full_zoned(b_fsst, s_txt, 1_000, z_fsst.as_ref()).unwrap();
    for idx in [0, 17, 500, 999] {
        assert_eq!(c_fsst.get(idx).unwrap(), fsst_vals[idx]);
    }

    // 5. DictFsst on repeated structured payloads + text_dict_after reuse across two chunks.
    let df_vals: Vec<Value> = (0..2_000)
        .map(|k| {
            Value::text(&format!(
                r#"{{"event":"checkout","region":"eu-central","sku":"SKU-{:04}","note":"standard fulfillment payload"}}"#,
                k % 150
            ))
        })
        .collect();
    let (e_df, b_df) = encode(s_txt, &df_vals);
    assert_eq!(e_df, Encoding::DictFsst);
    let z_df = zone_of(DataType::Text, &df_vals);
    let c_df1 = ValueChunk::full_zoned(b_df.clone(), s_txt, 2_000, z_df.as_ref()).unwrap();
    let c_df2 = ValueChunk::full_zoned(b_df, s_txt, 2_000, z_df.as_ref()).unwrap();
    assert_eq!(c_df1.text_dict_entries(), Some(150));
    let d1 = c_df1.text_dict().unwrap().expect("DictFsst text_dict");
    let kept = d1.kept();
    let d2 = c_df2
        .text_dict_after(Some(&kept))
        .unwrap()
        .expect("DictFsst text_dict_after");
    assert!(Arc::ptr_eq(d1.entries(), d2.entries()));
    let mut code_col = d1.column(2_000);
    c_df1
        .decode_codes(0..2_000, &d1, &mut code_col, None)
        .unwrap();
    assert_eq!(decoded_of(&code_col), df_vals);
}

#[test]
fn json_shredded_subcolumns_zone_pruning_and_corruption() {
    use std::ops::Bound;

    let s = spec(DataType::Json, true);
    let cpus = ["Apple M3", "Apple M4", "Intel Core Ultra 7", "AMD Ryzen 9"];
    // 1. Pure uniform JSON documents (residual_len == 0) + some outer NULLs.
    let vals: Vec<Value> = (0..600usize)
        .map(|i| {
            if i % 41 == 0 {
                Value::Null
            } else {
                Value::Json(
                    Json::parse(&format!(
                        r#"{{"cpu":"{}","model_id":{i},"ram":{},"screen":{},"weight":{:.2},"touch":{},"gpu":{{"vram":{}}}}}"#,
                        cpus[i % cpus.len()],
                        16 + ((i % 4) as i64) * 16,
                        13 + (i % 4),
                        1.15 + (i % 6) as f64 * 0.12,
                        i % 3 == 0,
                        8 + (i % 3) * 8,
                    ))
                    .unwrap(),
                )
            }
        })
        .collect();
    let (enc, bytes) = encode(s, &vals);
    assert_eq!(enc, Encoding::JsonShredded, "structured JSON should shred");
    let c = ValueChunk::full(bytes.clone(), s, 600).unwrap();
    assert!(c.extra_heap_bytes() > 0);

    // Exact round-trip via get and decode_range.
    for idx in [0, 1, 41, 250, 599] {
        assert_eq!(c.get(idx).unwrap(), vals[idx]);
    }
    let mut full_col = Column::empty(DataType::Json);
    c.decode_range(0..600, &mut full_col, None).unwrap();
    assert_eq!(decoded_of(&full_col), vals);

    // Zone pruning on shredded subcolumns: ram is in [16, 64].
    let ram_ge_128 = ValueRange {
        column: rizzdb_core::ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(128)),
        upper: Bound::Unbounded,
    };
    let ram_ge_48 = ValueRange {
        column: rizzdb_core::ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(48)),
        upper: Bound::Unbounded,
    };
    assert!(!c.json_subcolumn_may_match("ram", DataType::Int64, &ram_ge_128));
    assert!(c.json_subcolumn_may_match("ram", DataType::Int64, &ram_ge_48));
    // Incompatible scalar type (cpu is Text, queried as Int64) is pruned.
    assert!(!c.json_subcolumn_may_match("cpu", DataType::Int64, &ram_ge_48));
    // Absent path on zero-residual chunk is pruned immediately.
    let missing_eq = ValueRange {
        column: rizzdb_core::ColumnId::ZERO,
        lower: Bound::Included(Value::text("yes")),
        upper: Bound::Included(Value::text("yes")),
    };
    assert!(!c.json_subcolumn_may_match("nonexistent", DataType::Text, &missing_eq));

    // Direct decode_json_subcolumn, gather_json_subcolumn, and select_json_subcolumn match oracle.
    for (path, target) in [
        ("cpu", DataType::Text),
        ("ram", DataType::Int64),
        ("ram", DataType::Text),
        ("ram", DataType::Float64),
        ("gpu.vram", DataType::Int64),
        ("touch", DataType::Bool),
        ("nonexistent", DataType::Text),
    ] {
        let mut got = Column::empty(target);
        c.decode_json_subcolumn(path, target, 0..600, &mut got)
            .unwrap();
        let want: Vec<Value> = vals
            .iter()
            .map(|v| match v {
                Value::Json(j) => json_extract_typed(j, path, target).unwrap(),
                _ => Value::Null,
            })
            .collect();
        assert_eq!(decoded_of(&got), want, "decode {path} as {target:?}");

        let sel: Vec<u32> = (0..600u32).step_by(7).collect();
        let mut gathered = Column::empty(target);
        c.gather_json_subcolumn(path, target, &sel, &mut gathered)
            .unwrap();
        let want_g: Vec<Value> = sel.iter().map(|&idx| want[idx as usize].clone()).collect();
        assert_eq!(decoded_of(&gathered), want_g, "gather {path} as {target:?}");
    }

    let mut kept = Vec::new();
    let mut out_ram = Column::empty(DataType::Int64);
    c.select_json_subcolumn(
        "ram",
        DataType::Int64,
        &ram_ge_48,
        0..600,
        &mut kept,
        Some(&mut out_ram),
    )
    .unwrap();
    let want_kept: Vec<usize> = vals
        .iter()
        .enumerate()
        .filter_map(|(idx, v)| match v {
            Value::Json(j) => matches!(
                json_extract_typed(j, "ram", DataType::Int64).unwrap(),
                Value::Int64(n) if n >= 48
            )
            .then_some(idx),
            _ => None,
        })
        .collect();
    assert_eq!(kept, want_kept);
    assert_eq!(out_ram.len(), want_kept.len());

    // 2. Planted corruption checks on JsonShredded bytes (CRC re-sealed).
    let raw = bytes.as_ref();
    let body_end = raw.len() - 4;
    let validity_len = 600usize.div_ceil(8);
    let data_start = 2 + validity_len;

    // 2a. subcol_count = 0 -> G6.
    let mut bad_zero = raw[..body_end].to_vec();
    bad_zero[data_start..data_start + 2].copy_from_slice(&0u16.to_le_bytes());
    seal(&mut bad_zero, 0);
    let err = ValueChunk::structural(bad_zero.into(), s, 600).unwrap_err();
    assert!(err.starts_with("G6"), "{err}");

    // 2b. Truncated chunk -> G14.
    let mut bad_trunc = raw[..body_end - 3].to_vec();
    seal(&mut bad_trunc, 0);
    let err = ValueChunk::structural(bad_trunc.into(), s, 600).unwrap_err();
    assert!(err.starts_with("G14") || err.starts_with("G1"), "{err}");

    // 2c. Corrupted subcolumn zone (increment first subcol's zone nulls byte) -> G13 in full().
    let first_path_len =
        u16::from_le_bytes(raw[data_start + 2..data_start + 4].try_into().unwrap()) as usize;
    let zone_off = data_start + 4 + first_path_len + 1;
    let mut bad_zone = raw[..body_end].to_vec();
    let orig_nulls = u32::from_le_bytes(bad_zone[zone_off..zone_off + 4].try_into().unwrap());
    bad_zone[zone_off..zone_off + 4].copy_from_slice(&(orig_nulls + 1).to_le_bytes());
    seal(&mut bad_zone, 0);
    let err = ValueChunk::full(bad_zone.into(), s, 600).unwrap_err();
    assert!(err.starts_with("G13"), "{err}");
}

#[test]
fn low_cardinality_text_and_shredded_json_skip_redundant_fsst() {
    // Low-cardinality text (>= FSST_MIN_BYTES total): Dict beats the exact FSST payload lower
    // bound so raw FSST is skipped and Dict is chosen.
    let vals: Vec<Value> = (0..400)
        .map(|i| Value::text(["M4 Pro", "M4 Max", "Core Ultra 9", "Ryzen AI 9"][i % 4]))
        .collect();
    let s_txt = spec(DataType::Text, false);
    let col_txt = column(DataType::Text, &vals);
    let lens = candidate_lengths(s_txt, &col_txt);
    assert!(
        !lens.iter().any(|(e, _)| *e == Encoding::Fsst),
        "raw FSST should be skipped when Dict beats FSST lower bound: {lens:?}"
    );
    let (enc, bytes) = encode(s_txt, &vals);
    assert_eq!(enc, Encoding::Dict);
    let c = ValueChunk::full(bytes, s_txt, 400).unwrap();
    assert_eq!(decoded(&c), vals);

    // Structured JSON where JsonShredded achieves >= 2x compression over Plain skips raw FSST
    // and raw Dict while round-tripping byte-identically.
    let jvals: Vec<Value> = (0..400)
        .map(|i| {
            Value::Json(
                Json::parse(&format!(
                    r#"{{"brand":"{}","cpu":"{}","ram":"{}","touch":{},"weight":{}}}"#,
                    ["NordTech", "Aether", "Kinetix"][i % 3],
                    ["M4 Pro", "M4 Max", "Core Ultra 9"][i % 3],
                    ["16 GB", "32 GB", "64 GB"][(i / 3) % 3],
                    i % 2 == 0,
                    1100 + (i % 5) * 100,
                ))
                .unwrap(),
            )
        })
        .collect();
    let s_json = spec(DataType::Json, false);
    let col_json = column(DataType::Json, &jvals);
    let jlens = candidate_lengths(s_json, &col_json);
    assert!(
        !jlens.iter().any(|(e, _)| *e == Encoding::Fsst),
        "raw FSST should be skipped when JsonShredded compresses >= 2x: {jlens:?}"
    );
    let (jenc, jbytes) = encode(s_json, &jvals);
    assert_eq!(jenc, Encoding::JsonShredded);
    let jc = ValueChunk::full(jbytes, s_json, 400).unwrap();
    assert_eq!(decoded(&jc), jvals);
}
