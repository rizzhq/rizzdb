//! Phase 15 work item 1a: the column block codec (exit criterion 1, block part).

use std::ops::Bound;
use std::sync::Arc;

use nexdb_core::{
    ColumnId, DataType, Date, F64, Json, Row, Timestamp, TimestampMicros, Value, ValueRange,
};
use proptest::prelude::*;

use super::*;

fn spec(t: DataType, nullable: bool) -> ColumnSpec {
    ColumnSpec {
        data_type: t,
        nullable,
    }
}

fn text(s: &str) -> Value {
    Value::Text(Arc::from(s))
}

/// A value of `t` drawn from a small or a large domain.
fn value_of(t: DataType, wide: bool) -> BoxedStrategy<Value> {
    match t {
        DataType::Int64 => if wide {
            any::<i64>().boxed()
        } else {
            (-3i64..5).boxed()
        }
        .prop_map(Value::Int64)
        .boxed(),
        DataType::Float64 => prop_oneof![
            Just(f64::NAN),
            Just(-0.0),
            Just(f64::INFINITY),
            (-100.0f64..100.0)
        ]
        .prop_map(|f| Value::Float64(F64::new(f)))
        .boxed(),
        DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
        DataType::Text => if wide {
            prop_oneof![
                "[a-z\u{e9}\u{10348}]{0,40}".boxed(),
                Just(String::new()).boxed(),
                Just("\u{ff}".repeat(20)).boxed(),
                Just("x".repeat(65_536)).boxed(),
            ]
            .boxed()
        } else {
            "[ab]{0,2}".boxed()
        }
        .prop_map(|s| text(&s))
        .boxed(),
        DataType::Json => prop_oneof![
            Just(r#"{"a":1}"#.to_owned()),
            Just("[1,2]".to_owned()),
            Just("\"s\"".to_owned()),
            (0..1000i32).prop_map(|n| format!("{{\"n\":{n}}}")),
        ]
        .prop_map(|s| Value::Json(Json::parse(&s).expect("json")))
        .boxed(),
        DataType::Decimal { precision, scale } => {
            let max = 10i64.pow(u32::from(precision)) - 1;
            if wide {
                prop_oneof![-max..=max, Just(max), Just(-max)].boxed()
            } else {
                (-3i64..5).boxed()
            }
            .prop_map(move |u| Value::decimal(u, scale).expect("in precision"))
            .boxed()
        }
        DataType::Date => if wide {
            prop_oneof![
                Date::MIN.days()..=Date::MAX.days(),
                Just(Date::MIN.days()),
                Just(Date::MAX.days())
            ]
            .boxed()
        } else {
            (-3i32..5).boxed()
        }
        .prop_map(|d| Value::date_days(d).expect("in range"))
        .boxed(),
        DataType::Timestamp => if wide {
            prop_oneof![
                TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros(),
                Just(TimestampMicros::MIN.micros()),
                Just(TimestampMicros::MAX.micros())
            ]
            .boxed()
        } else {
            (-3i64..5).boxed()
        }
        .prop_map(|us| Value::timestamp_micros(us).expect("in range"))
        .boxed(),
    }
}

fn data_type() -> impl Strategy<Value = DataType> {
    prop_oneof![
        Just(DataType::Int64),
        Just(DataType::Float64),
        Just(DataType::Bool),
        Just(DataType::Text),
        Just(DataType::Json),
        Just(DataType::decimal(12, 2).expect("valid")),
        Just(DataType::decimal(18, 0).expect("valid")),
        Just(DataType::Date),
        Just(DataType::Timestamp),
    ]
}

/// Specs, then a sorted list of entries (sequence, ts, row or tombstone).
/// A block's entries: `(sequence, ts, row or tombstone)`.
type Entries = Vec<(u64, u64, Option<Row>)>;

fn block_input() -> impl Strategy<Value = (Vec<ColumnSpec>, Entries)> {
    (
        prop::collection::vec((data_type(), any::<bool>(), any::<bool>()), 1..5),
        prop_oneof![1usize..8, 1usize..300, Just(MAX_ENTRIES)],
        any::<u64>(),
    )
        .prop_flat_map(|(cols, n, base)| {
            let specs: Vec<ColumnSpec> = cols.iter().map(|(t, nl, _)| spec(*t, *nl)).collect();
            let row = cols
                .iter()
                .map(|(t, nullable, wide)| {
                    let v = value_of(*t, *wide);
                    if *nullable {
                        prop_oneof![1 => Just(Value::Null), 3 => v].boxed()
                    } else {
                        v
                    }
                })
                .collect::<Vec<_>>()
                .prop_map(Row::new);
            let entry = (0u64..3, 1u64..1_000_000, prop::option::weighted(0.85, row));
            (Just(specs), prop::collection::vec(entry, n..=n), Just(base))
        })
        .prop_map(|(specs, raw, base)| {
            // Sequences ascending with gaps; equal sequences get strictly lower timestamps.
            let mut seq = base % (u64::MAX / 4);
            let mut out: Vec<(u64, u64, Option<Row>)> = Vec::new();
            for (gap, ts, row) in raw {
                if gap > 0 || out.is_empty() {
                    seq += gap.max(1);
                    out.push((seq, ts, row));
                } else {
                    let prev_ts = out.last().expect("one").1;
                    if prev_ts <= 1 {
                        seq += 1;
                        out.push((seq, ts, row));
                    } else {
                        out.push((seq, prev_ts / 2, row));
                    }
                }
            }
            (specs, out)
        })
}

fn build(specs: &[ColumnSpec], entries: &[(u64, u64, Option<Row>)]) -> (Vec<u8>, Vec<Zone>) {
    let mut b = ColumnBlockBuilder::new(specs.into());
    for (s, ts, row) in entries {
        b.push(*s, Timestamp::new(*ts), row.as_ref()).expect("fits");
    }
    b.finish()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Round trip: keys, rows, columns and zones equal the input; a re-encode of the decoded
    /// entries gives the same bytes (canonical).
    #[test]
    fn column_blocks_round_trip((specs, entries) in block_input()) {
        let (bytes, zones) = build(&specs, &entries);
        let checked = CheckedBlock::check(bytes.clone().into(), &specs, Some(&zones)).expect("valid");
        prop_assert_eq!(checked.keys.sequences.len(), entries.len());
        for (i, (s, ts, row)) in entries.iter().enumerate() {
            prop_assert_eq!(checked.keys.sequences[i], *s);
            prop_assert_eq!(checked.keys.ts[i], Timestamp::new(*ts));
            prop_assert_eq!(&checked.row(i), row);
        }
        let puts: Vec<&Row> = entries.iter().filter_map(|e| e.2.as_ref()).collect();
        for (c, sp) in specs.iter().enumerate() {
            let zone = zoned(sp.data_type).then(|| {
                let k = specs[..c].iter().filter(|s| zoned(s.data_type)).count();
                &zones[k]
            });
            let col = checked.raw.decode_column(c, *sp, zone).expect("column");
            for (j, row) in puts.iter().enumerate() {
                prop_assert_eq!(&col.get(j), &row.values()[c]);
            }
        }
        let decoded: Vec<(u64, u64, Option<Row>)> = (0..entries.len())
            .map(|i| (checked.keys.sequences[i], checked.keys.ts[i].get(), checked.row(i)))
            .collect();
        let (again, zones2) = build(&specs, &decoded);
        prop_assert_eq!(again, bytes);
        prop_assert_eq!(zones2, zones.clone());
        let mut enc = Vec::new();
        encode_zones(&specs, specs.len(), &zones, &mut enc);
        let mut at = 0;
        let (s, back) = decode_zones(&enc, &mut at, &specs).expect("zones");
        prop_assert_eq!(usize::from(s), specs.len());
        prop_assert_eq!(at, enc.len());
        prop_assert_eq!(back, zones);
    }

    /// Every single-bit flip of a block is rejected (the CRC covers every byte).
    #[test]
    fn bit_flips_are_rejected((specs, entries) in block_input(), at in any::<prop::sample::Index>(), b in 0u8..8) {
        let (bytes, _) = build(&specs, &entries);
        let mut bad = bytes.clone();
        let i = at.index(bad.len());
        bad[i] ^= 1 << b;
        prop_assert!(CheckedBlock::check(bad.into(), &specs, None).is_err());
    }

    /// Zone maps never exclude a matching value (no false negatives), for every zoned type.
    #[test]
    fn zones_have_no_false_negatives(
        t in prop_oneof![
            Just(DataType::Int64), Just(DataType::Float64), Just(DataType::Bool), Just(DataType::Text),
            Just(DataType::decimal(12, 2).expect("valid")), Just(DataType::Date), Just(DataType::Timestamp),
        ],
        wide in any::<bool>(),
        seed in any::<u64>(),
    ) {
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        let _ = seed;
        let values: Vec<Value> = (0..20)
            .map(|_| value_of(t, wide).new_tree(&mut runner).expect("value").current())
            .collect();
        let refs: Vec<&Value> = values.iter().collect();
        let zone = Zone::of(&refs, 0);
        for lo in &values {
            for hi in &values {
                for (l, u) in [
                    (Bound::Included(lo.clone()), Bound::Included(hi.clone())),
                    (Bound::Excluded(lo.clone()), Bound::Unbounded),
                    (Bound::Unbounded, Bound::Excluded(hi.clone())),
                ] {
                    let r = ValueRange { column: ColumnId::ZERO, lower: l, upper: u };
                    if values.iter().any(|v| r.matches(v)) {
                        prop_assert!(zone.may_match(&r), "{zone:?} excludes a value of {r:?}");
                    }
                }
            }
        }
    }
}

/// A Text maximum longer than 16 bytes: the stored bound is the rounded-up prefix, so a range
/// starting just above the prefix still matches (must-fail: an unrounded prefix max would
/// exclude the value).
#[test]
fn a_long_text_maximum_is_rounded_up() {
    let long = text("abcdefghijklmnopZ");
    let zone = Zone::of(&[&text("a"), &long], 0);
    assert!(zone.rounded);
    assert_eq!(
        zone.max,
        Some(ZoneValue::Bytes(b"abcdefghijklmnoq".to_vec().into()))
    );
    let r = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(text("abcdefghijklmnopA")),
        upper: Bound::Unbounded,
    };
    assert!(zone.may_match(&r));
    let unrounded = Zone {
        max: Some(ZoneValue::Bytes(b"abcdefghijklmnop".to_vec().into())),
        rounded: false,
        ..zone.clone()
    };
    assert!(
        !unrounded.may_match(&r),
        "the must-fail variant excludes the matching row"
    );
    let ff = text(&"\u{ff}".repeat(20)); // bytes C3 BF ...: rounded at a byte below 0xFF
    assert!(Zone::of(&[&ff], 0).max.is_some());
    assert_eq!(Zone::rounded_up(&[0xFF; 16]), None);
    assert_eq!(Zone::rounded_up(&[1, 0xFF]), Some(vec![2]));
}

/// A NULL-only slot's zone matches nothing; its encoding is the empty form.
#[test]
fn null_only_slots_and_tombstone_blocks() {
    let specs = [spec(DataType::Int64, true), spec(DataType::Text, true)];
    let row = Row::new(vec![Value::Null, Value::Null]);
    let (bytes, zones) = build(&specs, &[(5, 9, Some(row.clone())), (6, 9, None)]);
    let checked = CheckedBlock::check(bytes.into(), &specs, Some(&zones)).expect("valid");
    assert_eq!(checked.row(0), Some(row));
    assert_eq!(checked.row(1), None);
    let r = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    };
    assert!(!zones[0].may_match(&r));
    let (bytes, _) = build(&specs, &[(1, 3, None)]);
    let checked = CheckedBlock::check(bytes.into(), &specs, None).expect("tombstone-only");
    assert_eq!(checked.raw.puts(), 0);
}

#[test]
fn the_builder_rejects_rows_that_do_not_fit() {
    let mut b = ColumnBlockBuilder::new(vec![spec(DataType::Int64, false)].into());
    assert!(
        b.push(1, Timestamp::new(1), Some(&Row::new(vec![Value::Null])))
            .is_err()
    );
    assert!(
        b.push(1, Timestamp::new(1), Some(&Row::new(vec![text("x")])))
            .is_err()
    );
    assert!(
        b.push(
            1,
            Timestamp::new(1),
            Some(&Row::new(vec![Value::Int64(1), Value::Int64(2)]))
        )
        .is_err()
    );
    assert!(
        b.push(1, Timestamp::new(1), Some(&Row::new(vec![Value::Int64(1)])))
            .is_ok()
    );
    // Phase 22 (review of items 1–3, L2): the type check is `DataType::admits`, so a decimal
    // of another scale or beyond the precision, and an integer in a date column, do not fit.
    let d = DataType::decimal(4, 2).unwrap();
    let mut b = ColumnBlockBuilder::new(vec![spec(d, false), spec(DataType::Date, true)].into());
    let push = |b: &mut ColumnBlockBuilder, a: Value, c: Value| {
        b.push(1, Timestamp::new(1), Some(&Row::new(vec![a, c])))
    };
    let date = Value::date_days(3).unwrap();
    assert!(push(&mut b, Value::decimal(5, 3).unwrap(), date.clone()).is_err());
    assert!(push(&mut b, Value::decimal(10_000, 2).unwrap(), date.clone()).is_err());
    assert!(push(&mut b, Value::decimal(9_999, 2).unwrap(), Value::Int64(3)).is_err());
    assert!(push(&mut b, Value::decimal(-9_999, 2).unwrap(), date).is_ok());
}

/// Phase 22 item 5a: the new types are stored as their physical integers (FOR) and decode
/// back to themselves; an integer outside the column type's range is rejected (C9), so a
/// checked slot's values are values of the type.
#[test]
fn new_types_round_trip_and_out_of_range_integers_are_rejected() {
    let d = DataType::decimal(3, 1).unwrap();
    let specs = vec![
        spec(d, false),
        spec(DataType::Date, true),
        spec(DataType::Timestamp, false),
    ];
    let rows: Vec<(u64, u64, Option<Row>)> = (0..4)
        .map(|i| {
            (
                i + 1,
                7,
                Some(Row::new(vec![
                    Value::decimal(999 - 600 * (i as i64 % 2), 1).unwrap(),
                    if i == 2 {
                        Value::Null
                    } else {
                        Value::date_days(-(i as i32)).unwrap()
                    },
                    Value::Timestamp(TimestampMicros::MAX),
                ])),
            )
        })
        .collect();
    let (bytes, zones) = build(&specs, &rows);
    let checked = CheckedBlock::check(bytes.clone().into(), &specs, Some(&zones)).expect("valid");
    for (i, (_, _, row)) in rows.iter().enumerate() {
        assert_eq!(checked.row(i).as_ref(), row.as_ref());
    }
    let raw = RawColumnBlock::parse(bytes.clone().into()).unwrap();
    let col = raw.decode_column(1, specs[1], Some(&zones[1])).unwrap();
    assert_eq!(col.data_type(), DataType::Date);
    assert_eq!(col.get(3), Value::date_days(-3).unwrap());
    let r = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Included(Value::date_days(1).unwrap()),
        upper: Bound::Unbounded,
    };
    assert!(!zones[1].may_match(&r), "dates 0..=-3 are below day 1");
    // The same bytes read as a narrower decimal or as dates of a far range fail C9.
    let narrow = vec![
        spec(DataType::decimal(2, 1).unwrap(), false),
        specs[1],
        specs[2],
    ];
    rejected(&narrow, bytes.clone(), "C9");
    let as_date = vec![specs[0], specs[1], spec(DataType::Date, false)];
    rejected(&as_date, bytes, "C9");
}

// ---------------------------------------------------------------------------------------------
// Crafted blocks: each rule violated once with a valid CRC

/// Recomputes the trailer CRC after an edit.
fn recrc(b: &mut [u8]) {
    let body = b.len() - 4;
    let crc = crc32c::crc32c(&b[..body]);
    b[body..].copy_from_slice(&crc.to_le_bytes());
}

fn dir(b: &[u8], k: usize) -> (usize, usize) {
    let at = 12 + 8 * k;
    (
        u32::from_le_bytes(b[at..at + 4].try_into().expect("4")) as usize,
        u32::from_le_bytes(b[at + 4..at + 8].try_into().expect("4")) as usize,
    )
}

fn rejected(specs: &[ColumnSpec], b: Vec<u8>, rule: &str) {
    let err = CheckedBlock::check(b.into(), specs, None).expect_err("rejected");
    assert!(err.contains(rule), "expected {rule}, got {err}");
}

fn sample() -> (Vec<ColumnSpec>, Vec<u8>) {
    let specs = vec![
        spec(DataType::Int64, false),
        spec(DataType::Text, true),
        spec(DataType::Bool, true),
    ];
    let rows: Vec<(u64, u64, Option<Row>)> = (0..6)
        .map(|i| {
            (
                10 + i,
                100,
                Some(Row::new(vec![
                    Value::Int64(i as i64 * 3),
                    if i % 3 == 0 {
                        Value::Null
                    } else {
                        text(if i % 2 == 0 { "a" } else { "b" })
                    },
                    Value::Bool(i % 2 == 0),
                ])),
            )
        })
        .collect();
    let (b, _) = build(&specs, &rows);
    (specs, b)
}

#[test]
fn crafted_blocks_name_their_rule() {
    let (specs, good) = sample();
    CheckedBlock::check(good.clone().into(), &specs, None).expect("the sample is valid");

    // C2: counts.
    let mut b = good.clone();
    b[0..4].copy_from_slice(&0u32.to_le_bytes());
    recrc(&mut b);
    rejected(&specs, b, "C2");
    let mut b = good.clone();
    b[10] = 1;
    recrc(&mut b);
    rejected(&specs, b, "C2");
    let mut b = good.clone();
    b[4..8].copy_from_slice(&7u32.to_le_bytes()); // p > n
    recrc(&mut b);
    rejected(&specs, b, "C2");
    rejected(&specs[..2], good.clone(), "C2"); // slot count differs from the format

    // C3: a gap between sections.
    let mut b = good.clone();
    let (off, len) = dir(&b, 0);
    let at = 12;
    b[at + 4..at + 8].copy_from_slice(&u32::try_from(len - 1).expect("fits").to_le_bytes());
    let _ = off;
    recrc(&mut b);
    rejected(&specs, b, "C3");

    // C4: entries out of order (a sequence FOR with a descending pair).
    let rows = [(5, 1, None), (4, 1, None)];
    let mut bb = ColumnBlockBuilder::new(specs.clone().into());
    for (s, t, r) in rows {
        bb.push(s, Timestamp::new(t), r).expect("push");
    }
    rejected(&specs, bb.finish().0, "C4");

    // C5: the base is not the minimum (the first difference raised from 0 to 1: every
    // difference is then ≥ 1).
    let mut b = good.clone();
    let (off, _) = dir(&b, 0);
    b[off + 9] |= 1;
    recrc(&mut b);
    rejected(&specs, b, "C5");
    // C5: a width above the minimum (the timestamps are all equal: width 0 → 1 needs one
    // packed byte, inserted, with the directory shifted).
    let mut b = good.clone();
    let (off, len) = dir(&b, 1);
    assert_eq!(len, 9, "equal timestamps: base and width only");
    b[off + 8] = 1;
    b.insert(off + 9, 0);
    for k in 1..3 + specs.len() {
        let at = 12 + 8 * k;
        let (o, l) = dir(&b, k);
        let (o, l) = if k == 1 { (o, l + 1) } else { (o + 1, l) };
        b[at..at + 4].copy_from_slice(&u32::try_from(o).expect("fits").to_le_bytes());
        b[at + 4..at + 8].copy_from_slice(&u32::try_from(l).expect("fits").to_le_bytes());
    }
    recrc(&mut b);
    rejected(&specs, b, "C5");

    // C6: a kind bitmap with a tombstone bit the counts do not have.
    let mut b = good.clone();
    let (off, _) = dir(&b, 2);
    b[off] &= !1;
    recrc(&mut b);
    rejected(&specs, b, "C6");

    // C7: a wrong encoding byte for the Int64 slot.
    let mut b = good.clone();
    let (off, _) = dir(&b, 3);
    b[off] = ENC_PLAIN;
    recrc(&mut b);
    rejected(&specs, b, "C7");

    // C8: a NULL in the NOT NULL Int64 slot (validity bit cleared).
    let mut b = good.clone();
    let (off, _) = dir(&b, 3);
    b[off + 1] &= !1;
    recrc(&mut b);
    rejected(&specs, b, "C8");

    // C9: invalid UTF-8 in a plain Text slot.
    let specs_t = vec![spec(DataType::Text, false)];
    let rows: Vec<(u64, u64, Option<Row>)> = (0..3)
        .map(|i| (i + 1, 5, Some(Row::new(vec![text(&format!("v{i}"))]))))
        .collect();
    let (mut b, _) = build(&specs_t, &rows);
    let (off, len) = dir(&b, 3);
    assert_eq!(b[off], ENC_PLAIN);
    b[off + len - 1] = 0xFF;
    recrc(&mut b);
    rejected(&specs_t, b, "C9");

    // C7 (canonical choice): the same three distinct values are plain; a duplicate-heavy slot
    // is a dictionary, and turning its encoding byte to plain is rejected.
    let rows: Vec<(u64, u64, Option<Row>)> = (0..4)
        .map(|i| (i + 1, 5, Some(Row::new(vec![text("same")]))))
        .collect();
    let (mut b, _) = build(&specs_t, &rows);
    let (off, _) = dir(&b, 3);
    assert_eq!(b[off], ENC_DICT);
    b[off] = ENC_PLAIN;
    recrc(&mut b);
    rejected(&specs_t, b, "C");

    // C10: a section longer than its contents (one extra byte moved into slot 2's section
    // from... nowhere: append a byte to the last section and fix the directory).
    let mut b = good.clone();
    let last = 3 + specs.len() - 1;
    let (off, len) = dir(&b, last);
    let body = b.len() - 4;
    b.insert(body, 0);
    let at = 12 + 8 * last;
    b[at + 4..at + 8].copy_from_slice(&u32::try_from(len + 1).expect("fits").to_le_bytes());
    let _ = off;
    recrc(&mut b);
    rejected(&specs, b, "C10");
}

/// C11: a zone that differs from the block's values is rejected when the slot is checked.
#[test]
fn a_zone_that_does_not_match_its_values_is_rejected() {
    let specs = [spec(DataType::Int64, false)];
    let rows: Vec<(u64, u64, Option<Row>)> = (0..3)
        .map(|i| (i + 1, 5, Some(Row::new(vec![Value::Int64(i as i64)]))))
        .collect();
    let (b, mut zones) = build(&specs, &rows);
    zones[0].max = Some(ZoneValue::Int(1)); // the real max is 2
    let err = CheckedBlock::check(b.into(), &specs, Some(&zones)).expect_err("rejected");
    assert!(err.contains("C11"), "{err}");
}

#[test]
fn packing_round_trips_at_every_width() {
    for width in 0..=64u8 {
        let max = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width).wrapping_sub(1)
        };
        let values: Vec<u64> = (0..37)
            .map(|i| if width == 0 { 0 } else { max / 37 * i })
            .collect();
        let mut out = Vec::new();
        pack(values.iter().copied(), width, &mut out);
        assert_eq!(out.len(), packed_len(values.len(), width));
        for (i, v) in values.iter().enumerate() {
            assert_eq!(unpack_one(&out, width, i), *v, "width {width}, value {i}");
        }
    }
}

/// Code review of items 1a–1b: a FOR whose `base + delta` overflows is rejected (C5), so a
/// wrapped encoding is not accepted as canonical.
#[test]
fn a_wrapping_for_is_rejected() {
    let specs = [spec(DataType::Int64, false)];
    // Two versions of one sequence: timestamps 9 and 8 (descending).
    let rows: Vec<(u64, u64, Option<Row>)> = vec![
        (1, 9, Some(Row::new(vec![Value::Int64(1)]))),
        (1, 8, Some(Row::new(vec![Value::Int64(2)]))),
    ];
    let (mut b, _) = build(&specs, &rows);
    let (off, len) = dir(&b, 1);
    assert_eq!(len, 10, "two timestamps one bit apart");
    // base u64::MAX, width 1, deltas [1, 0] → ts [0, MAX] wrapped.
    b[off..off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    recrc(&mut b);
    rejected(&specs, b, "C5");
}
