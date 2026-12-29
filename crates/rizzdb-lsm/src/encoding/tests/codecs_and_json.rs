use super::*;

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
        .unwrap_err()
        .to_string();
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
        .unwrap_err()
        .to_string();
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
    use rand::{RngExt, SeedableRng};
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
    let crc = rizzdb_log::crc32c(&plain);
    plain.extend_from_slice(&crc.to_le_bytes());
    let plain_bytes: Arc<[u8]> = plain.into();
    let err = ValueChunk::full(plain_bytes.clone(), s, 2)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G12"), "{err}");
    let err = ValueChunk::full_zoned(plain_bytes, s, 2, None)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G12"), "{err}");

    // Same split inside a DICT Text chunk's 2-entry dictionary (entries [0..1] and [1..3]).
    let mut dict = vec![Encoding::Dict as u8, 0];
    dict.extend_from_slice(&2u32.to_le_bytes());
    put_for_u64(&[0, 1, 3], &mut dict);
    dict.extend_from_slice("éa".as_bytes());
    dict.push(1); // code width = 1 bit
    dict.push(0b10); // codes [0, 1]
    let crc = rizzdb_log::crc32c(&dict);
    dict.extend_from_slice(&crc.to_le_bytes());
    let dict_bytes: Arc<[u8]> = dict.into();
    let err = ValueChunk::full(dict_bytes.clone(), s, 2)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G12"), "{err}");
    let err = ValueChunk::full_zoned(dict_bytes, s, 2, None)
        .unwrap_err()
        .to_string();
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
fn select_text_range_equals_decode_then_filter() {
    use std::ops::Bound;

    // Short unique strings -> Plain encoding.
    let mut plain_vals: Vec<Value> = (0..120)
        .map(|k| {
            if k % 11 == 0 {
                Value::Null
            } else if k % 5 == 0 {
                Value::text("")
            } else {
                Value::text(&format!("p{k:03x}"))
            }
        })
        .collect();
    plain_vals[1] = Value::text("alpha");
    plain_vals[2] = Value::text("zeta");

    // Long repetitive unique strings -> Fsst encoding.
    let fsst_vals: Vec<Value> = (0..160)
        .map(|k| {
            if k % 13 == 0 {
                Value::Null
            } else if k % 7 == 0 {
                Value::text("")
            } else {
                Value::text(&format!(
                    "https://api.example.com/v1/traces/{k:08x}/spans/parent-{k:04x}-payload"
                ))
            }
        })
        .collect();

    let sp = spec(DataType::Text, true);
    let datasets = [
        ("plain", &plain_vals, Encoding::Plain),
        ("fsst", &fsst_vals, Encoding::Fsst),
    ];
    let ranges = [
        ValueRange {
            column: rizzdb_core::ColumnId::ZERO,
            lower: Bound::Included(Value::text("")),
            upper: Bound::Included(Value::text("")),
        },
        ValueRange {
            column: rizzdb_core::ColumnId::ZERO,
            lower: Bound::Excluded(Value::text("")),
            upper: Bound::Unbounded,
        },
        ValueRange {
            column: rizzdb_core::ColumnId::ZERO,
            lower: Bound::Included(Value::text("https://api.example.com/v1/traces/00000010")),
            upper: Bound::Excluded(Value::text("https://api.example.com/v1/traces/00000050")),
        },
    ];
    for (name, vals, want_enc) in datasets {
        let (enc, bytes) = encode(sp, vals);
        assert_eq!(enc, want_enc, "{name}");
        let refs: Vec<&Value> = vals.iter().filter(|v| !matches!(v, Value::Null)).collect();
        let nulls = vals.iter().filter(|v| matches!(v, Value::Null)).count() as u32;
        let zone = Zone::of(&refs, nulls);
        let n = vals.len() as u32;
        let full = ValueChunk::full_zoned(bytes.clone(), sp, n, Some(&zone)).unwrap();
        let structural = ValueChunk::structural(bytes, sp, n).unwrap();
        let sel: Vec<u32> = (0..n).step_by(3).collect();
        for (mode, chunk) in [("full", &full), ("structural", &structural)] {
            for range in &ranges {
                let want_idx: Vec<usize> = vals
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| range.matches(v))
                    .map(|(idx, _)| idx)
                    .collect();
                let want_vals: Vec<Value> = want_idx.iter().map(|&idx| vals[idx].clone()).collect();
                let mut kept = Vec::new();
                let mut col = Column::empty(DataType::Text);
                let mut f = FusedCheck::new(chunk);
                chunk
                    .select_text_range(
                        0..vals.len(),
                        range,
                        Some(&mut f),
                        &mut kept,
                        Some(&mut col),
                    )
                    .unwrap();
                f.finish(chunk, Some(&zone)).unwrap();
                assert_eq!(kept, want_idx, "{name} {mode} range={range:?}");
                assert_eq!(decoded_of(&col), want_vals, "{name} {mode} vals");

                let want_c_idx: Vec<usize> = sel
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| range.matches(&vals[**s as usize]))
                    .map(|(x, _)| x)
                    .collect();
                let want_c_vals: Vec<Value> = want_c_idx
                    .iter()
                    .map(|&x| vals[sel[x] as usize].clone())
                    .collect();
                let mut c_kept = Vec::new();
                let mut c_col = Column::empty(DataType::Text);
                chunk
                    .select_text_range_candidates(&sel, range, &mut c_kept, Some(&mut c_col))
                    .unwrap();
                assert_eq!(c_kept, want_c_idx, "{name} {mode} cands");
                assert_eq!(decoded_of(&c_col), want_c_vals, "{name} {mode} cand vals");

                let mut c_kept_no_out = Vec::new();
                chunk
                    .select_text_range_candidates(&sel, range, &mut c_kept_no_out, None)
                    .unwrap();
                assert_eq!(c_kept_no_out, want_c_idx, "{name} {mode} cands no_out");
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
    let err = ValueChunk::full(bad_adj.into(), s_i64, 4)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G7"), "adjacent equal RLE: {err}");

    let mut bad_ends = vec![Encoding::Rle as u8, 0];
    bad_ends.extend_from_slice(&2u32.to_le_bytes());
    put_for_u64(&[4, 4], &mut bad_ends);
    put_for_u64(&[bias(1), bias(2)], &mut bad_ends);
    seal(&mut bad_ends, 0);
    let err = ValueChunk::full(bad_ends.into(), s_i64, 4)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G7"), "non-ascending RLE ends: {err}");

    let mut bad_bool = vec![Encoding::Rle as u8, 0];
    bad_bool.extend_from_slice(&1u32.to_le_bytes());
    put_for_u64(&[4], &mut bad_bool);
    bad_bool.push(2); // invalid bool first byte
    seal(&mut bad_bool, 0);
    let err = ValueChunk::structural(bad_bool.into(), s_bool, 4)
        .unwrap_err()
        .to_string();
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
    let err = ValueChunk::structural(bad_zero.into(), s, 600)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G6"), "{err}");

    // 2b. Truncated chunk -> G14.
    let mut bad_trunc = raw[..body_end - 3].to_vec();
    seal(&mut bad_trunc, 0);
    let err = ValueChunk::structural(bad_trunc.into(), s, 600)
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("G14") || err.starts_with("G1"), "{err}");

    // 2c. Corrupted subcolumn zone (increment first subcol's zone nulls byte) -> G13 in full().
    let first_path_len =
        u16::from_le_bytes(raw[data_start + 2..data_start + 4].try_into().unwrap()) as usize;
    let zone_off = data_start + 4 + first_path_len + 1;
    let mut bad_zone = raw[..body_end].to_vec();
    let orig_nulls = u32::from_le_bytes(bad_zone[zone_off..zone_off + 4].try_into().unwrap());
    bad_zone[zone_off..zone_off + 4].copy_from_slice(&(orig_nulls + 1).to_le_bytes());
    seal(&mut bad_zone, 0);
    let err = ValueChunk::full(bad_zone.into(), s, 600)
        .unwrap_err()
        .to_string();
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

#[test]
fn delta2_and_float_xor_round_trip_select_and_corruption_rules() {
    // 1. Delta2 over 400 jittery monotonic nanosecond timestamps (spans 4 blocks: 128+128+128+16).
    let ts_base: i64 = 1_765_000_000_000_000_000;
    let ts_vals: Vec<Value> = (0..400i64)
        .map(|k| Value::Int64(ts_base + k * 50_000_000 + ((k * 17) % 13) - 6))
        .collect();
    let s_i64 = spec(DataType::Int64, false);
    let (enc, bytes) = encode(s_i64, &ts_vals);
    assert_eq!(enc, Encoding::Delta2);
    // Raw 400*8 = 3200 B; FOR needs ~35 bits/val (~1750 B); Delta2 needs < 350 B (>5x smaller).
    assert!(
        bytes.len() < 350,
        "Delta2 bytes={} expected < 350",
        bytes.len()
    );
    let zone = zone_of(DataType::Int64, &ts_vals);
    let full = ValueChunk::full_zoned(bytes.clone(), s_i64, 400, zone.as_ref()).unwrap();
    let structural = ValueChunk::structural(bytes.clone(), s_i64, 400).unwrap();
    assert_eq!(decoded(&full), ts_vals);
    assert_eq!(decoded(&structural), ts_vals);
    for idx in [0, 1, 2, 127, 128, 129, 255, 256, 399] {
        assert_eq!(full.get(idx).unwrap(), ts_vals[idx]);
        assert_eq!(structural.get(idx).unwrap(), ts_vals[idx]);
    }
    // Vectorized select_i64 over Delta2 across multiple slice steps + fused check.
    assert!(full.selects_i64());
    let lo = ts_base + 100 * 50_000_000;
    let hi = ts_base + 275 * 50_000_000;
    let want_idx: Vec<usize> = ts_vals
        .iter()
        .enumerate()
        .filter_map(|(idx, v)| match v {
            Value::Int64(x) if *x >= lo && *x <= hi => Some(idx),
            _ => None,
        })
        .collect();
    for step in [1, 13, 128, 400] {
        let mut kept = Vec::new();
        let mut col = Column::empty(DataType::Int64);
        let mut f = FusedCheck::new(&structural);
        let mut start = 0;
        while start < 400 {
            let end = (start + step).min(400);
            let mut slice_kept = Vec::new();
            structural
                .select_i64(
                    start..end,
                    (lo, hi),
                    Some(&mut f),
                    &mut slice_kept,
                    &mut col,
                )
                .unwrap();
            kept.extend(slice_kept.into_iter().map(|o| start + o));
            start = end;
        }
        f.finish(&structural, zone.as_ref()).unwrap();
        assert_eq!(kept, want_idx, "Delta2 select_i64 step={step}");
        let want_vals: Vec<Value> = want_idx.iter().map(|&idx| ts_vals[idx].clone()).collect();
        assert_eq!(decoded_of(&col), want_vals);
    }

    // 2. Delta2 with NULLs and signed i64 wrap-around edges.
    let s_i64_null = spec(DataType::Int64, true);
    let mut nullable_ts: Vec<Value> = (0..260i64)
        .map(|k| {
            if k % 9 == 0 {
                Value::Null
            } else {
                Value::Int64(ts_base + k * 10_000_000)
            }
        })
        .collect();
    nullable_ts[1] = Value::Int64(i64::MIN);
    nullable_ts[2] = Value::Int64(i64::MAX);
    let (enc_n, bytes_n) = encode(s_i64_null, &nullable_ts);
    assert_eq!(enc_n, Encoding::Delta2);
    let zn = zone_of(DataType::Int64, &nullable_ts);
    let cn = ValueChunk::full_zoned(bytes_n, s_i64_null, 260, zn.as_ref()).unwrap();
    assert_eq!(decoded(&cn), nullable_ts);
    let sel_pos = [0u32, 1, 2, 9, 127, 128, 259];
    let mut gcol = Column::empty(DataType::Int64);
    cn.gather(&sel_pos, &mut gcol).unwrap();
    assert_eq!(
        decoded_of(&gcol),
        sel_pos
            .iter()
            .map(|&p| nullable_ts[p as usize].clone())
            .collect::<Vec<_>>()
    );

    // 3. FloatXor over 400 smooth gauge/counter metrics (spans 4 blocks) + NULL-mixed variant.
    let f_vals: Vec<Value> = (0..400)
        .map(|k| {
            Value::Float64(F64::new(
                50.0 + (k as f64) * 0.125 + ((k % 4) as f64) * 0.25,
            ))
        })
        .collect();
    let s_f64 = spec(DataType::Float64, false);
    let (fenc, fbytes) = encode(s_f64, &f_vals);
    assert_eq!(fenc, Encoding::FloatXor);
    // Raw 400*8 = 3200 B; Gorilla XOR compresses smooth 0.125-stepped floats dramatically (< 700 B).
    assert!(
        fbytes.len() < 700,
        "FloatXor bytes={} expected < 700",
        fbytes.len()
    );
    let fzone = zone_of(DataType::Float64, &f_vals);
    let ffull = ValueChunk::full_zoned(fbytes.clone(), s_f64, 400, fzone.as_ref()).unwrap();
    let fstruct = ValueChunk::structural(fbytes.clone(), s_f64, 400).unwrap();
    assert_eq!(decoded(&ffull), f_vals);
    assert_eq!(decoded(&fstruct), f_vals);
    for idx in [0, 1, 127, 128, 255, 256, 399] {
        assert_eq!(ffull.get(idx).unwrap(), f_vals[idx]);
    }
    let mut fcol = Column::empty(DataType::Float64);
    let mut ff = FusedCheck::new(&fstruct);
    fstruct
        .decode_range(0..130, &mut fcol, Some(&mut ff))
        .unwrap();
    fstruct
        .decode_range(130..400, &mut fcol, Some(&mut ff))
        .unwrap();
    ff.finish(&fstruct, fzone.as_ref()).unwrap();
    assert_eq!(decoded_of(&fcol), f_vals);

    // Nullable FloatXor including NaN, +0.0, +/-inf, and repeated constants.
    let s_f64_null = spec(DataType::Float64, true);
    let mut fn_vals: Vec<Value> = (0..200)
        .map(|k| {
            if k % 11 == 0 {
                Value::Null
            } else {
                Value::Float64(F64::new(42.5))
            }
        })
        .collect();
    fn_vals[1] = Value::Float64(F64::new(0.0));
    fn_vals[2] = Value::Float64(F64::new(f64::INFINITY));
    fn_vals[3] = Value::Float64(F64::new(f64::NEG_INFINITY));
    fn_vals[4] = Value::Float64(F64::new(f64::NAN));
    let (fn_enc, fn_bytes) = encode(s_f64_null, &fn_vals);
    assert_eq!(fn_enc, Encoding::FloatXor);
    let fnz = zone_of(DataType::Float64, &fn_vals);
    let fnc = ValueChunk::full_zoned(fn_bytes, s_f64_null, 200, fnz.as_ref()).unwrap();
    assert_eq!(decoded(&fnc), fn_vals);

    // 4. Bit-flip / truncation corruption: every single-byte flip (with recomputed CRC) either
    // fails validation cleanly or produces a decoded stream differing from the original without
    // ever panicking.
    for (label, raw_bytes, sp, count, orig) in [
        ("Delta2", &bytes, s_i64, 400u32, &ts_vals),
        ("FloatXor", &fbytes, s_f64, 400u32, &f_vals),
    ] {
        let mut rejected = 0usize;
        for pos in 2..raw_bytes.len() - 4 {
            let mutated = resealed(raw_bytes, |b| b[pos] ^= 0x5A);
            match ValueChunk::full(mutated, sp, count) {
                Err(_) => rejected += 1,
                Ok(c) => {
                    let dec = decoded(&c);
                    assert_ne!(&dec, orig, "{label} flip at {pos} silently kept original");
                }
            }
        }
        assert!(
            rejected > 0,
            "{label}: expected corrupted chunks to be rejected"
        );
    }
}

/// Nullable text selection across an exact `RANK_SLOTS` multiple (`512`, `1024`) must not
/// index past the rank table when resolving `r.end == puts`.
#[test]
fn select_text_and_codes_at_rank_slots_multiples() {
    let s = spec(DataType::Text, true);
    let tf = TextFilter::like(rizzdb_core::ColumnId::ZERO, "a%", false);
    let range = ValueRange {
        column: rizzdb_core::ColumnId::ZERO,
        lower: Bound::Included(Value::text("a")),
        upper: Bound::Excluded(Value::text("b")),
    };

    for n in [RANK_SLOTS, 2 * RANK_SLOTS] {
        // Low-cardinality (Dict) and high-cardinality (Plain/Fsst) nullable chunks.
        let dict_vals: Vec<Value> = (0..n)
            .map(|i| {
                if i == 0 || i % 127 == 0 {
                    Value::Null
                } else {
                    Value::text(match i % 4 {
                        0 => "alpha",
                        1 => "apricot",
                        2 => "beta",
                        _ => "gamma",
                    })
                }
            })
            .collect();
        let unique_vals: Vec<Value> = (0..n)
            .map(|i| {
                if i == 17 {
                    Value::Null
                } else if i % 3 == 0 {
                    Value::text(&format!("a_row_{i:04}"))
                } else {
                    Value::text(&format!("z_row_{i:04}"))
                }
            })
            .collect();

        for (label, vals) in [("dict", &dict_vals), ("unique", &unique_vals)] {
            let (_enc, bytes) = encode(s, vals);
            let chunk = ValueChunk::structural(bytes, s, u32::try_from(n).unwrap()).unwrap();
            let want_like: Vec<usize> = vals
                .iter()
                .enumerate()
                .filter_map(|(i, v)| tf.matches(v).then_some(i))
                .collect();
            let mut kept = Vec::new();
            let mut out = Column::empty(DataType::Text);
            chunk
                .select_text(0..n, &tf, None, None, &mut kept, Some(&mut out))
                .unwrap();
            assert_eq!(kept, want_like, "{label} n={n} select_text");

            let mut range_kept = Vec::new();
            chunk
                .select_text_range(0..n, &range, None, &mut range_kept, None)
                .unwrap();
            assert_eq!(range_kept, want_like, "{label} n={n} select_text_range");

            if let Some(dict) = chunk.text_dict().unwrap() {
                let mut code_kept = Vec::new();
                let mut code_col = dict.column(n);
                chunk
                    .select_text_codes(0..n, &tf, &dict, None, None, &mut code_kept, &mut code_col)
                    .unwrap();
                assert_eq!(code_kept, want_like, "{label} n={n} select_text_codes");
            }
        }
    }
}

/// A crafted `JsonShredded` chunk whose residual bytes begin with `Encoding::JsonShredded` must
/// be rejected before recursing into `ValueChunk::structural`, preventing stack overflow.
#[test]
fn json_shredded_nested_residual_rejected_before_recursion() {
    let s = spec(DataType::Json, false);
    let vals: Vec<Value> = (0..64)
        .map(|i| Value::Json(Json::parse(&format!(r#"{{"a":{i},"b":"v{}"}}"#, i % 4)).unwrap()))
        .collect();
    let (enc, base) = encode(s, &vals);
    assert_eq!(enc, Encoding::JsonShredded);
    // Base has zero residual: trailing 8 bytes are `residual_len = 0u32` + `crc32c`.
    let body_without_residual = &base[..base.len() - 8];
    assert_eq!(&base[base.len() - 8..base.len() - 4], &0u32.to_le_bytes());

    // Wrap 32 levels deep with valid headers & CRCs; pre-recursion check rejects at level 0.
    let mut nested = base.to_vec();
    for _ in 0..32 {
        let mut outer = Vec::with_capacity(body_without_residual.len() + 4 + nested.len() + 4);
        outer.extend_from_slice(body_without_residual);
        outer.extend_from_slice(&(nested.len() as u32).to_le_bytes());
        outer.extend_from_slice(&nested);
        let crc = rizzdb_log::crc32c(&outer);
        outer.extend_from_slice(&crc.to_le_bytes());
        nested = outer;
    }
    let err = ValueChunk::structural(Arc::from(nested), s, 64)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("residual cannot be JsonShredded"),
        "unexpected error: {err}"
    );
}

#[test]
fn plain_ends_wrapping_offset_rejected() {
    // 31-byte Dict body + 4-byte CRC where `last = 0u64.wrapping_sub(31)` would wrap `at + len`
    // to 0 in release mode and panic on unchecked addition in debug mode.
    let mut body = Vec::with_capacity(35);
    body.push(Encoding::Dict as u8);
    body.push(0u8); // nulls = 0
    body.extend_from_slice(&1u32.to_le_bytes()); // k = 1
    body.extend_from_slice(&0u64.to_le_bytes()); // ForHdr base = 0
    body.push(64u8); // ForHdr width = 64
    body.extend_from_slice(&0u64.to_le_bytes()); // first = 0
    body.extend_from_slice(&0u64.wrapping_sub(31).to_le_bytes()); // last wraps at + len -> 0
    assert_eq!(body.len(), 31);
    let crc = rizzdb_log::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    let err = ValueChunk::structural(Arc::from(body), spec(DataType::Text, false), 60)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("overflows") || err.contains("beyond"),
        "unexpected error: {err}"
    );
}

#[test]
fn json_shredded_decompression_bomb_bounded_and_dict_text_always_shares_arcs() {
    use rizzdb_core::ColumnVec;

    // 1. Crafted `Encoding::JsonShredded` decompression bomb: a 1-entry DictText subcolumn
    //    holding a 1 MiB string across 100 rows (~1 MiB encoded, 100 MiB reconstructed > 64 MiB
    //    MAX_DECOMPRESSED_BYTES) must be rejected cleanly by `decode_range`, `gather`, and
    //    `full` (with residual) without amplifying memory.
    let n = 100usize;
    let big_str = "x".repeat(1 << 20);
    let mut sub_bytes = Vec::with_capacity(big_str.len() + 64);
    sub_bytes.push(Encoding::Dict as u8);
    sub_bytes.push(0u8); // nulls = 0
    sub_bytes.extend_from_slice(&1u32.to_le_bytes()); // k = 1
    put_for_u64(&[0u64, big_str.len() as u64], &mut sub_bytes);
    sub_bytes.extend_from_slice(big_str.as_bytes());
    sub_bytes.push(0u8); // code width = 0 (all n rows point to dict entry 0)
    let sub_crc = rizzdb_log::crc32c(&sub_bytes);
    sub_bytes.extend_from_slice(&sub_crc.to_le_bytes());
    let sub_zone = zone_of(DataType::Text, &[Value::text(&big_str)]).expect("zone");

    let build_shredded = |residual: Option<&[u8]>| -> Arc<[u8]> {
        let mut body = Vec::new();
        body.push(Encoding::JsonShredded as u8);
        body.push(0u8); // nulls = 0
        body.extend_from_slice(&1u16.to_le_bytes()); // subcol_count = 1
        body.extend_from_slice(&1u16.to_le_bytes()); // path_len = 1
        body.push(b'a'); // path = "a"
        body.push(4u8); // DataType::Text tag
        sub_zone.encode(&mut body);
        body.extend_from_slice(&(sub_bytes.len() as u32).to_le_bytes());
        body.extend_from_slice(&sub_bytes);
        match residual {
            Some(res) => {
                body.extend_from_slice(&(res.len() as u32).to_le_bytes());
                body.extend_from_slice(res);
            }
            None => body.extend_from_slice(&0u32.to_le_bytes()),
        }
        let crc = rizzdb_log::crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        Arc::from(body)
    };

    let json_spec = spec(DataType::Json, false);
    let bomb_no_res = build_shredded(None);
    assert!(bomb_no_res.len() < 2 << 20, "encoded chunk stays ~1 MiB");
    let chunk = ValueChunk::structural(bomb_no_res, json_spec, n as u32).unwrap();

    let mut out_col = Column::empty(DataType::Json);
    let err = chunk
        .decode_range(0..n, &mut out_col, None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("MAX_DECOMPRESSED_BYTES"),
        "decode_range must reject JsonShredded amplification bomb, got: {err}"
    );

    let sel: Vec<u32> = (0..n as u32).collect();
    let mut out_gather = Column::empty(DataType::Json);
    let err_g = chunk.gather(&sel, &mut out_gather).unwrap_err().to_string();
    assert!(
        err_g.contains("MAX_DECOMPRESSED_BYTES"),
        "gather must reject JsonShredded amplification bomb, got: {err_g}"
    );

    // With a non-shredded Dict residual chunk present, `ValueChunk::full` (`check_all`) must also
    // abort at the cap without reconstructing all rows.
    let res_json = br#"{"r":1}"#;
    let mut res_bytes = Vec::with_capacity(64);
    res_bytes.push(Encoding::Dict as u8);
    res_bytes.push(0u8); // nulls = 0
    res_bytes.extend_from_slice(&1u32.to_le_bytes()); // k = 1
    put_for_u64(&[0u64, res_json.len() as u64], &mut res_bytes);
    res_bytes.extend_from_slice(res_json);
    res_bytes.push(0u8); // code width = 0
    let res_crc = rizzdb_log::crc32c(&res_bytes);
    res_bytes.extend_from_slice(&res_crc.to_le_bytes());
    let bomb_with_res = build_shredded(Some(&res_bytes));
    let err_full = ValueChunk::full(bomb_with_res, json_spec, n as u32)
        .unwrap_err()
        .to_string();
    assert!(
        err_full.contains("MAX_DECOMPRESSED_BYTES"),
        "full/check_all must reject JsonShredded residual bomb, got: {err_full}"
    );

    // 2. `Data::DictText` sparse memoization (`k > r.len()` and `k > 4 * sel.len()`): repeated
    //    references to a large dictionary entry must share one `Arc` in both `decode_range` and
    //    `gather` for `Bytes` and `Text` columns.
    for dt in [DataType::Bytes, DataType::Text] {
        let mut vals = Vec::with_capacity(600);
        let big_payload = format!("zzzz_{}", "b".repeat(8 * 1024));
        for _ in 0..100 {
            vals.push(if dt == DataType::Bytes {
                Value::Bytes(Arc::from(big_payload.as_bytes()))
            } else {
                Value::text(&big_payload)
            });
        }
        for i in 0..500 {
            let s = format!("k{i:04}");
            vals.push(if dt == DataType::Bytes {
                Value::Bytes(Arc::from(s.as_bytes()))
            } else {
                Value::text(&s)
            });
        }
        let s = spec(dt, false);
        let (enc, bytes) = encode(s, &vals);
        assert!(
            matches!(enc, Encoding::Dict | Encoding::DictFsst),
            "{dt:?} must choose Dict/DictFsst, got {enc:?}"
        );
        let vc = ValueChunk::full(bytes, s, vals.len() as u32).unwrap();

        // Range of 100 slots with k = 501 (> r.len() = 100 and > 4 * 100 = 400).
        let mut col_range = Column::empty(dt);
        vc.decode_range(0..100, &mut col_range, None).unwrap();
        let sel_100: Vec<u32> = (0..100).collect();
        let mut col_gather = Column::empty(dt);
        vc.gather(&sel_100, &mut col_gather).unwrap();

        for (label, col) in [("decode_range", &col_range), ("gather", &col_gather)] {
            assert_eq!(col.len(), 100);
            match col.data() {
                ColumnVec::Bytes(v) => {
                    assert!(
                        v.iter().all(|a| Arc::ptr_eq(&v[0], a)),
                        "{dt:?} {label} must share a single Arc across all 100 repeated codes"
                    );
                }
                ColumnVec::Text(v) => {
                    assert!(
                        v.iter().all(|a| Arc::ptr_eq(&v[0], a)),
                        "{dt:?} {label} must share a single Arc across all 100 repeated codes"
                    );
                }
                other => panic!("unexpected ColumnVec: {other:?}"),
            }
        }
    }
}

#[test]
fn structural_plain_and_dict_select_bounds_and_single_candidate_memo() {
    use rizzdb_core::TextFilter;

    // 1. Crafted Checked::Structural Plain chunk with odd q and alternating offsets [0, L, 0, L, ...].
    //    Visiting sparse even slots must hit MAX_DECOMPRESSED_BYTES in both `gather` and
    //    `select_text_candidates` (with and without `out`) instead of amplifying O(q * L).
    let l: usize = 1024 * 1024; // 1 MiB payload
    let q_plain: usize = 141; // 71 even slots => 71 MiB > 64 MiB MAX_DECOMPRESSED_BYTES
    let mut alt_offsets = Vec::with_capacity(q_plain + 1);
    for idx in 0..=q_plain {
        alt_offsets.push(if idx % 2 == 0 { 0u64 } else { l as u64 });
    }
    let payload = vec![b'a'; l];
    let mut plain_body = Vec::with_capacity(l + 1024);
    plain_body.push(Encoding::Plain as u8);
    plain_body.push(0u8); // nulls = 0
    put_for_u64(&alt_offsets, &mut plain_body);
    plain_body.extend_from_slice(&payload);
    let crc = rizzdb_log::crc32c(&plain_body);
    plain_body.extend_from_slice(&crc.to_le_bytes());

    let text_spec = spec(DataType::Text, false);
    let plain_vc = ValueChunk::structural(Arc::from(plain_body), text_spec, q_plain as u32)
        .expect("structural accepts valid ends");
    let even_sel: Vec<u32> = (0..q_plain as u32).step_by(2).collect();

    let mut out_gather = Column::empty(DataType::Text);
    let err_gather = plain_vc
        .gather(&even_sel, &mut out_gather)
        .unwrap_err()
        .to_string();
    assert!(
        err_gather.contains("MAX_DECOMPRESSED_BYTES"),
        "Plain gather must enforce MAX_DECOMPRESSED_BYTES, got: {err_gather}"
    );
    let mut out_range = Column::empty(DataType::Text);
    let err_range = plain_vc
        .decode_range(0..q_plain, &mut out_range, None)
        .unwrap_err()
        .to_string();
    assert!(
        err_range.contains("PLAIN offsets"),
        "Plain decode_range must reject inverted alternating offsets, got: {err_range}"
    );

    let filter = TextFilter::like(rizzdb_core::ColumnId::new(0), "%a%", false);
    let mut kept = Vec::new();
    let err_sel_none = plain_vc
        .select_text_candidates(&even_sel, &filter, &mut kept, None)
        .unwrap_err()
        .to_string();
    assert!(
        err_sel_none.contains("MAX_DECOMPRESSED_BYTES"),
        "Plain select_text_candidates(out=None) must enforce MAX_DECOMPRESSED_BYTES, got: {err_sel_none}"
    );
    kept.clear();
    let mut out_sel = Column::empty(DataType::Text);
    let err_sel_some = plain_vc
        .select_text_candidates(&even_sel, &filter, &mut kept, Some(&mut out_sel))
        .unwrap_err()
        .to_string();
    assert!(
        err_sel_some.contains("MAX_DECOMPRESSED_BYTES"),
        "Plain select_text_candidates(out=Some) must enforce MAX_DECOMPRESSED_BYTES, got: {err_sel_some}"
    );

    // 2. Crafted Checked::Structural DictText chunk with alternating dictionary offsets over odd k:
    //    sparse even codes [0, 2, 4, ...] must also hit MAX_DECOMPRESSED_BYTES in
    //    `select_text_candidates`.
    let k_alt: usize = 141;
    let mut dict_body = Vec::with_capacity(l + 1024);
    dict_body.push(Encoding::Dict as u8);
    dict_body.push(0u8); // nulls = 0
    dict_body.extend_from_slice(&(k_alt as u32).to_le_bytes());
    put_for_u64(&alt_offsets, &mut dict_body);
    dict_body.extend_from_slice(&payload);
    let code_w = crate::colblock::width_of((k_alt - 1) as u64);
    dict_body.push(code_w);
    crate::colblock::pack(0..k_alt as u64, code_w, &mut dict_body);
    let crc = rizzdb_log::crc32c(&dict_body);
    dict_body.extend_from_slice(&crc.to_le_bytes());

    let dict_alt_vc = ValueChunk::structural(Arc::from(dict_body), text_spec, k_alt as u32)
        .expect("structural accepts valid dict ends");
    kept.clear();
    let err_dict = dict_alt_vc
        .select_text_candidates(&even_sel, &filter, &mut kept, None)
        .unwrap_err()
        .to_string();
    assert!(
        err_dict.contains("MAX_DECOMPRESSED_BYTES"),
        "DictText select_text_candidates must enforce MAX_DECOMPRESSED_BYTES, got: {err_dict}"
    );

    // 3. Large-k DictText chunk evaluated 1 candidate at a time (as in LsmColumnScan merge path):
    //    `DictMemo::Single` avoids allocating `vec![None; k]` per call, finishing in milliseconds.
    let k_big: usize = 50_000;
    let mut big_offsets = Vec::with_capacity(k_big + 1);
    big_offsets.push(0u64);
    let mut big_payload = Vec::with_capacity(k_big * 2);
    for idx in 0..k_big {
        big_payload.push(if idx == 0 { b'z' } else { b'x' });
        big_offsets.push(big_payload.len() as u64);
    }
    let mut big_dict = Vec::with_capacity(k_big * 8);
    big_dict.push(Encoding::Dict as u8);
    big_dict.push(0u8);
    big_dict.extend_from_slice(&(k_big as u32).to_le_bytes());
    put_for_u64(&big_offsets, &mut big_dict);
    big_dict.extend_from_slice(&big_payload);
    let big_w = crate::colblock::width_of((k_big - 1) as u64);
    big_dict.push(big_w);
    crate::colblock::pack(0..k_big as u64, big_w, &mut big_dict);
    let crc = rizzdb_log::crc32c(&big_dict);
    big_dict.extend_from_slice(&crc.to_le_bytes());

    let big_vc = ValueChunk::structural(Arc::from(big_dict), text_spec, k_big as u32)
        .expect("valid large-k DictText");
    let z_filter = TextFilter::like(rizzdb_core::ColumnId::new(0), "z", false);
    for _ in 0..2_000 {
        kept.clear();
        big_vc
            .select_text_candidates(&[0], &z_filter, &mut kept, None)
            .unwrap();
        assert_eq!(kept, [0]);
    }
}

#[test]
fn json_shredded_tiled_cap_and_o1_float_zone_check() {
    // 1. 128 empty-string Dict subcolumns over 100k rows (~4 KiB chunk): tiled check_all,
    //    decode_range, and gather must all reject past MAX_DECOMPRESSED_BYTES without materializing
    //    all 100k rows across all 128 subcolumns up front.
    let n: usize = 100_000;
    let num_subs: usize = 128;
    let mut sub_chunk = Vec::with_capacity(32);
    sub_chunk.push(Encoding::Dict as u8);
    sub_chunk.push(0u8); // nulls = 0
    sub_chunk.extend_from_slice(&1u32.to_le_bytes()); // k = 1
    put_for_u64(&[0u64, 0u64], &mut sub_chunk); // single "" entry
    sub_chunk.push(0u8); // code width = 0
    let sub_crc = rizzdb_log::crc32c(&sub_chunk);
    sub_chunk.extend_from_slice(&sub_crc.to_le_bytes());
    let sub_zone = zone_of(DataType::Text, &[Value::text("")]).expect("zone");
    let mut sub_zone_bytes = Vec::new();
    sub_zone.encode(&mut sub_zone_bytes);

    let res_json = b"{}";
    let mut res_chunk = Vec::with_capacity(32);
    res_chunk.push(Encoding::Dict as u8);
    res_chunk.push(0u8);
    res_chunk.extend_from_slice(&1u32.to_le_bytes());
    put_for_u64(&[0u64, res_json.len() as u64], &mut res_chunk);
    res_chunk.extend_from_slice(res_json);
    res_chunk.push(0u8);
    let res_crc = rizzdb_log::crc32c(&res_chunk);
    res_chunk.extend_from_slice(&res_crc.to_le_bytes());

    let mut body = Vec::with_capacity(8192);
    body.push(Encoding::JsonShredded as u8);
    body.push(0u8); // nulls = 0
    body.extend_from_slice(&(num_subs as u16).to_le_bytes());
    for idx in 0..num_subs {
        let path = format!("k{idx:03}");
        body.extend_from_slice(&(path.len() as u16).to_le_bytes());
        body.extend_from_slice(path.as_bytes());
        body.push(4u8); // DataType::Text tag
        body.extend_from_slice(&sub_zone_bytes);
        body.extend_from_slice(&(sub_chunk.len() as u32).to_le_bytes());
        body.extend_from_slice(&sub_chunk);
    }
    body.extend_from_slice(&(res_chunk.len() as u32).to_le_bytes());
    body.extend_from_slice(&res_chunk);
    let body_crc = rizzdb_log::crc32c(&body);
    body.extend_from_slice(&body_crc.to_le_bytes());
    let bomb: Arc<[u8]> = Arc::from(body);

    let json_spec = spec(DataType::Json, false);
    let err_full = ValueChunk::full(Arc::clone(&bomb), json_spec, n as u32)
        .unwrap_err()
        .to_string();
    assert!(
        err_full.contains("MAX_DECOMPRESSED_BYTES"),
        "tiled check_all must reject 128-subcol bomb, got: {err_full}"
    );
    let vc = ValueChunk::structural(bomb, json_spec, n as u32).unwrap();
    let mut out_dec = Column::empty(DataType::Json);
    let err_dec = vc
        .decode_range(0..n, &mut out_dec, None)
        .unwrap_err()
        .to_string();
    assert!(
        err_dec.contains("MAX_DECOMPRESSED_BYTES"),
        "tiled decode_range must reject 128-subcol bomb, got: {err_dec}"
    );
    let sel: Vec<u32> = (0..n as u32).collect();
    let mut out_g = Column::empty(DataType::Json);
    let err_g = vc.gather(&sel, &mut out_g).unwrap_err().to_string();
    assert!(
        err_g.contains("MAX_DECOMPRESSED_BYTES"),
        "tiled gather must reject 128-subcol bomb, got: {err_g}"
    );

    // 2. JsonShredded with FloatXor Float64 subcolumn: O(1) tight-zone check accepts finite
    //    FloatXor chunks quickly and rejects non-finite (+inf) subcolumns with G12.
    let build_float_shredded = |vals: &[Value]| -> Arc<[u8]> {
        let fspec = spec(DataType::Float64, true);
        let (_, fbytes) = encode(fspec, vals);
        let fzone = zone_of(DataType::Float64, vals).expect("zone");
        let mut fzone_bytes = Vec::new();
        fzone.encode(&mut fzone_bytes);

        let mut b = Vec::with_capacity(fbytes.len() + 64);
        b.push(Encoding::JsonShredded as u8);
        b.push(0u8);
        b.extend_from_slice(&1u16.to_le_bytes()); // 1 subcol
        let path = "v";
        b.extend_from_slice(&(path.len() as u16).to_le_bytes());
        b.extend_from_slice(path.as_bytes());
        b.push(2u8); // DataType::Float64 tag
        b.extend_from_slice(&fzone_bytes);
        b.extend_from_slice(&(fbytes.len() as u32).to_le_bytes());
        b.extend_from_slice(&fbytes);
        b.extend_from_slice(&0u32.to_le_bytes()); // no residual
        let crc = rizzdb_log::crc32c(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        Arc::from(b)
    };

    let finite_vals: Vec<Value> = (0..4_096)
        .map(|i| Value::Float64(F64::new(1.0 + (i as f64) * 0.001)))
        .collect();
    let ok_chunk = build_float_shredded(&finite_vals);
    ValueChunk::full(ok_chunk, json_spec, finite_vals.len() as u32)
        .expect("finite FloatXor JsonShredded must validate cleanly via O(1) zone check");

    let mut nonfinite_vals = vec![Value::Float64(F64::new(1.0)); 256];
    nonfinite_vals[123] = Value::Float64(F64::new(f64::INFINITY));
    let bad_chunk = build_float_shredded(&nonfinite_vals);
    let err_inf = ValueChunk::full(bad_chunk, json_spec, nonfinite_vals.len() as u32)
        .unwrap_err()
        .to_string();
    assert!(
        err_inf.contains("non-finite"),
        "non-finite Float64 subcolumn must be rejected with G12, got: {err_inf}"
    );
}

#[test]
fn int16_and_int32_bulk_decode_gather_and_select_i64() {
    for (dt, mk) in [
        (
            DataType::Int16,
            (|x: i64| Value::Int16(i16::try_from(x).expect("i16"))) as fn(i64) -> Value,
        ),
        (
            DataType::Int32,
            (|x: i64| Value::Int32(i32::try_from(x).expect("i32"))) as fn(i64) -> Value,
        ),
    ] {
        let s = spec(dt, false);
        // 1. FOR: random-like spread across negative and positive values.
        let for_vals: Vec<Value> = (0..320i64).map(|i| mk(((i * 97) % 500) - 250)).collect();
        let (enc, bytes) = encode(s, &for_vals);
        assert_eq!(enc, Encoding::For, "{dt:?} expected FOR");
        let z = zone_of(dt, &for_vals);
        let full =
            ValueChunk::full_zoned(bytes.clone(), s, for_vals.len() as u32, z.as_ref()).unwrap();
        let structural = ValueChunk::structural(bytes, s, for_vals.len() as u32).unwrap();
        assert_eq!(decoded(&full), for_vals);
        assert_eq!(decoded(&structural), for_vals);
        let mut f = FusedCheck::new(&structural);
        let mut col = Column::empty(dt);
        structural
            .decode_range(0..for_vals.len(), &mut col, Some(&mut f))
            .unwrap();
        f.finish(&structural, z.as_ref()).unwrap();
        assert_eq!(decoded_of(&col), for_vals);

        let sel = [0u32, 7, 63, 64, 128, 319];
        let mut gcol = Column::empty(dt);
        full.gather(&sel, &mut gcol).unwrap();
        assert_eq!(
            decoded_of(&gcol),
            sel.iter()
                .map(|&i| for_vals[i as usize].clone())
                .collect::<Vec<_>>()
        );

        assert!(full.selects_i64());
        let mut kept = Vec::new();
        let mut scol = Column::empty(dt);
        let mut sf = FusedCheck::new(&structural);
        structural
            .select_i64(
                0..for_vals.len(),
                (-50, 50),
                Some(&mut sf),
                &mut kept,
                &mut scol,
            )
            .unwrap();
        sf.finish(&structural, z.as_ref()).unwrap();
        let want_idx: Vec<usize> = for_vals
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_i64().filter(|&x| (-50..=50).contains(&x)).map(|_| i))
            .collect();
        assert_eq!(kept, want_idx);
        assert_eq!(
            decoded_of(&scol),
            want_idx
                .iter()
                .map(|&i| for_vals[i].clone())
                .collect::<Vec<_>>()
        );

        // 2. Delta2: monotonic series across multiple 128-value blocks.
        let d2_vals: Vec<Value> = (0..320i64)
            .map(|i| mk(-10_000 + i * 60 + (i % 5)))
            .collect();
        let (enc, bytes) = encode(s, &d2_vals);
        assert_eq!(enc, Encoding::Delta2, "{dt:?} expected Delta2");
        let z = zone_of(dt, &d2_vals);
        let structural = ValueChunk::structural(bytes, s, d2_vals.len() as u32).unwrap();
        assert!(structural.selects_i64());
        let mut f = FusedCheck::new(&structural);
        let mut col = Column::empty(dt);
        structural
            .decode_range(0..d2_vals.len(), &mut col, Some(&mut f))
            .unwrap();
        f.finish(&structural, z.as_ref()).unwrap();
        assert_eq!(decoded_of(&col), d2_vals);
        let mut kept = Vec::new();
        let mut scol = Column::empty(dt);
        let mut sf = FusedCheck::new(&structural);
        structural
            .select_i64(
                0..d2_vals.len(),
                (-5000, 0),
                Some(&mut sf),
                &mut kept,
                &mut scol,
            )
            .unwrap();
        sf.finish(&structural, z.as_ref()).unwrap();
        let want_idx: Vec<usize> = d2_vals
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_i64().filter(|&x| (-5000..=0).contains(&x)).map(|_| i))
            .collect();
        assert_eq!(kept, want_idx);
        assert_eq!(
            decoded_of(&scol),
            want_idx
                .iter()
                .map(|&i| d2_vals[i].clone())
                .collect::<Vec<_>>()
        );

        // 3. RleI64: long runs of identical values.
        let rle_vals: Vec<Value> = (0..320i64).map(|i| mk((i / 64) * 10 - 20)).collect();
        let (enc, bytes) = encode(s, &rle_vals);
        assert_eq!(enc, Encoding::Rle, "{dt:?} expected RLE");
        let chunk = ValueChunk::full(bytes, s, rle_vals.len() as u32).unwrap();
        assert_eq!(decoded(&chunk), rle_vals);

        // 4. DictI64: few distinct values, including nullable variant.
        let sn = spec(dt, true);
        let dict_vals: Vec<Value> = (0..320i64)
            .map(|i| {
                if i % 11 == 0 {
                    Value::Null
                } else {
                    mk(match i % 4 {
                        0 => -10_000,
                        1 => 10_000,
                        2 => -5_000,
                        _ => 5_000,
                    })
                }
            })
            .collect();
        let (enc, bytes) = encode(sn, &dict_vals);
        assert_eq!(enc, Encoding::Dict, "{dt:?} expected Dict");
        let chunk = ValueChunk::full(bytes, sn, dict_vals.len() as u32).unwrap();
        assert_eq!(decoded(&chunk), dict_vals);
    }
}
