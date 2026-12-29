use super::*;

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
            .unwrap_err()
            .to_string(),
        by_value.to_string()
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
            .to_string()
            .starts_with("G7")
    );
    assert!(!f.complete(&c) && !f.alive());
    assert_eq!(
        f.finish(&c, None).unwrap_err().to_string(),
        "fused check incomplete"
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
    assert!(k.to_vec().unwrap_err().to_string().starts_with("G7"));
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
            c.select(&everything, r.clone(), &mut sel, Some(&mut f))
                .map_err(|e| e.to_string())?;
            // NULL never matches: the selection is the slice's non-NULL slots.
            let mut part = Column::with_capacity(c.spec.data_type, r.len());
            c.decode_range(r.clone(), &mut part, None)
                .map_err(|e| e.to_string())?;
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
            c.decode_range(r.clone(), &mut col, Some(&mut f))
                .map_err(|e| e.to_string())?;
        }
        at = r.end;
        slice += 1;
    }
    f.finish(c, zone).map_err(|e| e.to_string())?;
    Ok((0..col.len()).map(|j| col.get(j)).collect())
}

/// Item A6b (findings R3-M1, R4-L4, review of A3–A4 L1): a `FusedCheck` folded over slices of
/// 1, 7 and 1 024 slots, read by `decode_range`, by `select` or by both alternating, equals the
/// whole-chunk full check, for every type, DICT and NULLs included; a gap abandons it; and one
/// planted violation per F rule (G7 base, width and padding, G8 use, sort and code width, G9,
/// G13 with a zone that is not tight) fails both the fold and the full check with the same
/// rule. G10 (RLE) is item A8's.
#[test]
#[allow(clippy::too_many_lines)]
fn slow_fused_check_folds_contiguous_slices() {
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
                f.finish(&c, zone.as_ref()).unwrap_err().to_string(),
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
        let full = ValueChunk::full(bytes.clone(), s, puts)
            .unwrap_err()
            .to_string();
        assert!(full.starts_with(rule), "full, {rule}: {full}");
        let one = ValueChunk::full_zoned(
            bytes.clone(),
            s,
            puts,
            zone_of(s.data_type, values).as_ref(),
        )
        .unwrap_err()
        .to_string();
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
    // FOR over a permutation of 0..100 (width 7, 700 bits: 4 padding bits; non-linear so FOR
    // beats Delta2 and DICT).
    let deltas: Vec<u64> = (0..100u64).map(|k| (k * 37) % 100).collect();
    let hundred: Vec<Value> = deltas.iter().map(|&k| i(k as i64)).collect();
    let (e, good) = encode(ints, &hundred);
    assert_eq!(e, Encoding::For);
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
            .to_string()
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
        assert!(
            c.check_zone(Some(z))
                .unwrap_err()
                .to_string()
                .starts_with("G13")
        );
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
        c.select_i64(at..to, bounds, Some(&mut f), &mut part, &mut col)
            .map_err(|e| e.to_string())?;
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
    // Permuted -50..50 so FOR (not Delta2) wins and we exercise FOR base/delta checks below.
    let raw_deltas: Vec<u64> = (0..100u64).map(|k| (k * 37) % 100).collect();
    let vals: Vec<Value> = raw_deltas.iter().map(|&d| i(d as i64 - 50)).collect();
    let (e, bytes) = encode(s, &vals);
    assert_eq!(e, Encoding::For);
    let c = ValueChunk::full(bytes.clone(), s, 100).unwrap();
    let zone = zone_of(DataType::Int64, &vals);
    let expected = |lo: i64, hi: i64| -> Vec<usize> {
        vals.iter()
            .enumerate()
            .filter_map(|(idx, v)| match v {
                Value::Int64(x) if *x >= lo && *x <= hi => Some(idx),
                _ => None,
            })
            .collect()
    };
    let cases: [(i64, i64); 9] = [
        (-10, 10),
        (-50, 49),
        (i64::MIN, i64::MAX),
        (i64::MIN, -50),
        (49, i64::MAX),
        (7, 7),
        (50, 100),
        (-100, -51),
        (1, 0),
    ];
    for bounds in cases {
        let want = expected(bounds.0, bounds.1);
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
        .unwrap_err()
        .to_string();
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
        pack(raw_deltas.iter().map(|d| d + 1), 7, b);
    });
    let c = ValueChunk::structural(low, s, 100).unwrap();
    let want_mid = expected(-10, 10);
    for step in [1, 7, 100] {
        let (kept, _, f) = select_slices(&c, step, (-10, 10)).unwrap();
        assert_eq!(kept, want_mid);
        assert!(
            f.finish(&c, zone.as_ref())
                .unwrap_err()
                .to_string()
                .starts_with("G7")
        );
    }
}

/// A structural FOR chunk of type `t` built by hand: `base`, `width` and the deltas `ds` as
/// given (canonical or not: no minimum base, no minimal width), CRC sealed.
fn for_chunk(
    t: DataType,
    base: u64,
    width: u8,
    ds: &[u64],
) -> Result<ValueChunk, ColumnDecodeError> {
    let mut body = vec![Encoding::For as u8, 0];
    body.extend_from_slice(&base.to_le_bytes());
    body.push(width);
    pack(ds.iter().copied(), width, &mut body);
    let crc = rizzdb_log::crc32c(&body);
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
        let got = c
            .select_i64(r.clone(), (lo, hi), Some(&mut fa), &mut kept, &mut out)
            .map_err(|e| e.to_string());
        let mut dec = Column::empty(t);
        let expected = c
            .decode_range(r.clone(), &mut dec, Some(&mut fb))
            .map_err(|e| e.to_string());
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

/// `select_i64` equals `decode_range` then the bounds on hand-built structural chunks of every
/// width 0–64, with bases at 0, around the bias point and up to `u64::MAX`, canonical and corrupt
/// (a G7 overflow), random and extreme deltas, bounds at the extremes and around the base and the
/// values, over two slices, appending to a non-empty `kept` and `out`.
#[test]
fn slow_select_i64_equals_decode_on_structural_chunks_of_every_width() {
    use rand::{RngExt, SeedableRng};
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
    use rand::{RngExt, SeedableRng};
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

/// A G7 overflow and a G12 value at a slot the bounds drop are still errors, the values kept
/// before them are the checked ones, and the F rules of the completed check (padding, a
/// non-minimal width) hold on the arm where no value passes.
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
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("G7"), "{b:?}: {e}");
        assert!(!f.alive(), "{b:?}");
        assert!(kept.iter().all(|k| *k < 3), "{b:?}: {kept:?}");
        assert_eq!(kept.len(), out.len());
        let e = c
            .select_i64(3..5, b, None, &mut kept, &mut out)
            .unwrap_err()
            .to_string();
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
                .unwrap_err()
                .to_string();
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
    let crc = rizzdb_log::crc32c(&body);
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
            let e = f.finish(c, None).unwrap_err().to_string();
            assert!(e.contains(rule), "{b:?}: {e}");
        }
    }
}

/// A slice that does not start at the check's next slot abandons the fused check (a first slice
/// after a gap, or a later one), as `decode_range` does; empty slices at the start, in the
/// middle and at the end do not.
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
        assert_eq!(
            f.finish(&c, None).unwrap_err().to_string(),
            "fused check incomplete"
        );
    }
    let mut f = FusedCheck::new(&c);
    let mut kept = Vec::new();
    for r in [0..0, 0..2, 2..2, 2..3, 3..3] {
        select(r, &mut f, &mut kept);
    }
    assert_eq!(kept, vec![0, 1, 0]);
    f.finish(&c, None).unwrap();
}
