use super::*;
use rizzdb_core::{DataType, Dict};
use std::sync::Arc;

fn dict_column(values: &[Option<&str>]) -> Column {
    let dict: Arc<[Arc<str>]> = vec![Arc::from("b"), Arc::from("d")].into();
    let mut col = Column::new(ColumnVec::Dict(Dict::new(dict)), Vec::new());
    for v in values {
        col.push(&v.map_or(Value::Null, Value::text));
    }
    col
}

fn text_column(values: &[Option<&str>]) -> Column {
    let mut col = Column::empty(DataType::Text);
    for v in values {
        col.push(&v.map_or(Value::Null, Value::text));
    }
    col
}

/// `LIKE` over a column equals `LIKE` of each value: Text and Dict (extras, NULLs),
/// negated or not; another column type is left to the row-by-row evaluation.
#[test]
fn like_over_a_column_equals_like_of_each_value() {
    let values = [Some("d"), None, Some("abd"), Some("b"), Some("éd"), None];
    for pattern in ["%d", "b", "_d", "%", "a%d", ""] {
        for negated in [false, true] {
            let expected: Vec<Tri> = values
                .iter()
                .map(|v| {
                    let v = v.map_or(Value::Null, Value::text);
                    match rizzdb_core::ast::eval_like(&v, &Value::text(pattern), negated) {
                        Value::Bool(b) => Some(b),
                        _ => None,
                    }
                })
                .collect();
            for col in [dict_column(&values), text_column(&values)] {
                assert_eq!(
                    like_typed(&col, pattern, negated),
                    Some(expected.clone()),
                    "{pattern:?} negated={negated}"
                );
            }
        }
    }
    assert_eq!(
        like_typed(&Column::empty(DataType::Int64), "%", false),
        None
    );
}

/// A list over a column equals the `OR` of its equalities, value by value: integers
/// with a close list (a bitmap) and a spread one (a table, both ends of the range in
/// it), dates, floats, texts in both representations and a column the row-by-row
/// search answers, each with NULL slots, and with and without a NULL in the list.
#[test]
fn a_list_over_a_column_equals_the_or_of_its_equalities() {
    fn column(data_type: DataType, values: &[Value]) -> Column {
        let mut col = Column::empty(data_type);
        for v in values {
            col.push(v);
        }
        col
    }
    let or_of = |v: &Value, items: &[Value]| {
        let mut any = Some(false);
        for item in items {
            any = match (any, v.sql_cmp(item).map(|o| o == Ordering::Equal)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            };
        }
        any
    };
    let mut seed = 0x9E37_79B9_u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as i64
    };
    let ints: Vec<Value> = (0..400)
        .map(|i| match i % 9 {
            0 => Value::Null,
            1 => Value::Int64(i64::MIN),
            2 => Value::Int64(i64::MAX),
            _ => Value::Int64(next() % 300 - 100),
        })
        .collect();
    let close: Vec<Value> = (0..40).map(|_| Value::Int64(next() % 300 - 100)).collect();
    let mut spread: Vec<Value> = (0..40)
        .map(|i| Value::Int64((next() % 300 - 100) * if i % 2 == 0 { 1 } else { 1 << 40 }))
        .collect();
    spread.extend([Value::Int64(i64::MIN), Value::Int64(i64::MAX)]);
    let dates: Vec<Value> = (0..200)
        .map(|i| {
            if i % 7 == 0 {
                Value::Null
            } else {
                Value::Date(rizzdb_core::Date::from_days((next() % 50) as i32).unwrap())
            }
        })
        .collect();
    let date_list: Vec<Value> = [3, 3, 17, 44, 60]
        .map(|d| Value::Date(rizzdb_core::Date::from_days(d).unwrap()))
        .to_vec();
    let floats: Vec<Value> = (0..200)
        .map(|i| {
            if i % 5 == 0 {
                Value::Null
            } else {
                Value::float((next() % 20) as f64 / 2.0)
            }
        })
        .collect();
    let float_list: Vec<Value> = [0.5, 3.0, 9.5, -1.0].map(Value::float).to_vec();
    let words = [
        Some("d"),
        None,
        Some("abd"),
        Some("b"),
        Some("éd"),
        None,
        Some(""),
    ];
    let texts: Vec<Value> = words
        .iter()
        .map(|w| w.map_or(Value::Null, Value::text))
        .collect();
    let text_list: Vec<Value> = ["b", "éd", "zz", "", "b"].map(Value::text).to_vec();
    let bools = vec![Value::Bool(true), Value::Null, Value::Bool(false)];
    let cases: Vec<(DataType, Column, Vec<Value>, Vec<Value>)> = vec![
        (
            DataType::Int64,
            column(DataType::Int64, &ints),
            ints.clone(),
            close,
        ),
        (
            DataType::Int64,
            column(DataType::Int64, &ints),
            ints.clone(),
            spread,
        ),
        (
            DataType::Date,
            column(DataType::Date, &dates),
            dates,
            date_list,
        ),
        (
            DataType::Float64,
            column(DataType::Float64, &floats),
            floats,
            float_list,
        ),
        (
            DataType::Text,
            text_column(&words),
            texts.clone(),
            text_list.clone(),
        ),
        (DataType::Text, dict_column(&words), texts, text_list),
        (
            DataType::Bool,
            column(DataType::Bool, &bools),
            bools,
            vec![Value::Bool(true)],
        ),
    ];
    for (data_type, col, values, items) in cases {
        for with_null in [false, true] {
            let mut items = items.clone();
            if with_null {
                items.insert(1, Value::Null);
            }
            let list = InList::new(ColumnId::ZERO, data_type, items.clone());
            assert_eq!(list.has_null(), with_null);
            assert!(list.values().windows(2).all(|w| w[0] < w[1]));
            let expected: Vec<Tri> = values.iter().map(|v| or_of(v, &items)).collect();
            assert_eq!(
                in_list(&list, &col),
                expected,
                "{data_type:?} null={with_null}"
            );
            for (v, want) in values.iter().zip(&expected) {
                assert_eq!(list.eval(v), want.map_or(Value::Null, Value::Bool), "{v:?}");
            }
        }
    }
}

/// The extreme of a whole column (four side by side, then theirs) is the extreme of its
/// values: integers and floats (NaN, signed zeros, infinities), MIN and MAX, every length
/// around the lanes, with and without NULLs, added to a group that holds a value or none.
#[test]
fn the_extreme_of_a_whole_column_is_the_extreme_of_its_values() {
    use rand::{RngExt, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(5));
    for n in (0..=13).chain([63, 64, 65, 1000]) {
        for nulls in [false, true] {
            let mut ints = Column::empty(DataType::Int64);
            let mut floats = Column::empty(DataType::Float64);
            for _ in 0..n {
                let null = nulls && rng.random_bool(0.3);
                ints.push(&match rng.random_range(0..6) {
                    _ if null => Value::Null,
                    0 => Value::Int64(i64::MIN),
                    1 => Value::Int64(i64::MAX),
                    _ => Value::Int64(rng.random_range(-50..50)),
                });
                floats.push(&match rng.random_range(0..7) {
                    _ if null => Value::Null,
                    0 => Value::float(f64::NAN),
                    1 => Value::float(-0.0),
                    2 => Value::float(0.0),
                    3 => Value::float(f64::NEG_INFINITY),
                    _ => Value::float(rng.random_range(-9.0..9.0)),
                });
            }
            for col in [&ints, &floats] {
                let values: Vec<Value> = (0..n)
                    .map(|r| col.get(r))
                    .filter(|v| *v != Value::Null)
                    .collect();
                for is_min in [false, true] {
                    for before in [None, values.first().cloned()] {
                        let mut e = Extremes::new(col.data_type(), is_min);
                        e.push_group();
                        let mut seen = values.clone();
                        if let Some(v) = &before {
                            // The group already holds a value: one row folded first.
                            let mut one = Column::empty(col.data_type());
                            one.push(v);
                            assert!(e.accumulate_all(&one, is_min));
                            seen.push(v.clone());
                        }
                        assert!(e.accumulate_all(col, is_min));
                        let want = if is_min {
                            seen.iter().min()
                        } else {
                            seen.iter().max()
                        };
                        assert_eq!(
                            e.into_column(col.data_type()).get(0),
                            want.cloned().unwrap_or(Value::Null),
                            "n {n} nulls {nulls} min {is_min} {:?}",
                            col.data_type()
                        );
                    }
                }
            }
        }
    }
}

/// Keys that differ in few bits spread over a table's buckets (the hash's low bits) and
/// its tags (the upper half): texts that differ in their last bytes beside a small
/// integer, small integers, and integers that differ in high bits only.
#[test]
fn key_hashes_spread_over_buckets_and_tags() {
    let seed = (0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321);
    let texts: Vec<Vec<Value>> = (0..1000)
        .flat_map(|t| {
            (0..10).map(move |g| vec![Value::text(&format!("tag-{t:04}")), Value::Int64(g)])
        })
        .collect();
    let small: Vec<Vec<Value>> = (0..10_000).map(|i| vec![Value::Int64(i)]).collect();
    let high: Vec<Vec<Value>> = (0..10_000).map(|i| vec![Value::Int64(i << 40)]).collect();
    let pairs: Vec<Vec<Value>> = (0..10_000)
        .map(|i| vec![Value::Int64(i / 100), Value::Int64(i % 100)])
        .collect();
    for keys in [texts, small, high, pairs] {
        let hashes: Vec<u64> = keys.iter().map(|k| key_hash(k, seed)).collect();
        let distinct = |f: &dyn Fn(u64) -> u64| {
            let mut seen: Vec<u64> = hashes.iter().map(|h| f(*h)).collect();
            seen.sort_unstable();
            seen.dedup();
            seen.len()
        };
        assert!(distinct(&|h| h >> 32) >= 9_990, "tags of {:?}", keys[1]);
        // 10 000 keys over 32 768 buckets fill about 8 600 when spread evenly.
        let buckets = distinct(&|h| h & 0x7fff);
        assert!(buckets >= 8_200, "{buckets} buckets of {:?}", keys[1]);
    }
}

/// The table of groups against a map: keys whose hashes collide in the lower bits (one
/// probe sequence), in the upper bits (one tag) and in all bits, found again after every
/// growth, and a key that is not there.
#[test]
fn the_table_of_groups_equals_a_map() {
    use rand::{RngExt, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(3));
    for _ in 0..40 {
        let mut table = GroupTable::default();
        let mut keys: Vec<(u64, u64)> = Vec::new(); // (hash, key), by group
        let mut map: rizzdb_core::FxMap<(u64, u64), u32> = Default::default();
        assert_eq!(table.find(7, |_| true), None);
        let low_bits = rng.random_range(1..12);
        for _ in 0..rng.random_range(0..3000) {
            let hash = match rng.random_range(0..4) {
                0 => rng.random::<u64>() >> (64 - low_bits) | rng.random::<u64>() << 32,
                1 => u64::from(rng.random::<u32>()) | 5 << 32,
                2 => rng.random_range(0..4),
                _ => rng.random(),
            };
            let key = rng.random_range(0..3);
            let found = table.find(hash, |g| keys[g] == (hash, key));
            assert_eq!(found, map.get(&(hash, key)).copied());
            if found.is_none() {
                let g = table.try_insert(hash).unwrap();
                assert_eq!(g as usize, keys.len());
                keys.push((hash, key));
                map.insert((hash, key), g);
            }
        }
        let hashes: Vec<u64> = keys.iter().map(|k| k.0).collect();
        table.touch(&hashes);
        for (g, (hash, key)) in keys.iter().enumerate() {
            assert_eq!(
                table.find(*hash, |o| keys[o] == (*hash, *key)),
                Some(g as u32)
            );
            assert_eq!(table.find(*hash, |_| false), None);
        }
    }
}

#[test]
fn group_table_enforces_query_budget_and_releases_on_drop() {
    use rizzdb_core::ctx::Resources;
    let ctx = crate::ctx::QueryCtx::new(2048, 0);
    {
        let mut table = GroupTable::new(ctx.tracked_resources());
        let mut inserted = 0u64;
        let mut saw_oom = false;
        for i in 0u64..1000 {
            let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            match table.try_insert(h) {
                Ok(g) => {
                    assert_eq!(u64::from(g), inserted);
                    inserted += 1;
                }
                Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => {
                    saw_oom = true;
                    break;
                }
                Err(e) => panic!("unexpected error: {e:?}"),
            }
        }
        assert!(saw_oom, "tight 2 KiB budget must stop GroupTable growth");
        assert!(inserted > 0 && ctx.used() > 0 && ctx.used() <= 2048);
        // Existing entries remain intact after a refused growth/rehash.
        for i in 0..inserted {
            let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            assert_eq!(table.find(h, |g| g as u64 == i), Some(i as u32));
        }
    }
    assert_eq!(ctx.used(), 0, "dropping GroupTable must release all bytes");
}

#[test]
fn grouping_is_the_same_for_every_representation() {
    let values = [
        Some("d"),
        None,
        Some("a"),
        Some("b"),
        Some("a"),
        None,
        Some("d"),
    ];
    let rows: Vec<usize> = (0..values.len()).collect();
    let expected = (
        vec![
            vec![Value::text("d")],
            vec![Value::Null],
            vec![Value::text("a")],
            vec![Value::text("b")],
        ],
        vec![0, 1, 2, 3, 2, 1, 0],
    );
    let dict = dict_column(&values);
    assert_eq!(group(&[&dict], &rows), expected, "dense");
    assert_eq!(group(&[&dict], &rows[..1]).0, vec![vec![Value::text("d")]]);
    assert_eq!(group(&[&text_column(&values)], &rows), expected, "text");
    let generic = group_values(&[&dict], &rows);
    assert_eq!(generic, expected, "generic");
    // Hashed dictionary path: more codes than selected rows.
    let sparse = group(&[&dict], &[2, 4]);
    assert_eq!(sparse, (vec![vec![Value::text("a")]], vec![0, 0]));
    let mut ints = Column::empty(DataType::Int64);
    for v in [Some(5), None, Some(5), Some(-1)] {
        ints.push(&v.map_or(Value::Null, Value::Int64));
    }
    assert_eq!(
        group(&[&ints], &[0, 1, 2, 3]),
        (
            vec![
                vec![Value::Int64(5)],
                vec![Value::Null],
                vec![Value::Int64(-1)]
            ],
            vec![0, 1, 0, 2]
        )
    );
}

/// Typed grouping equals generic grouping on random columns and row subsets of every
/// size, so both the dense and the hashed dictionary paths run (the boundary included).
#[test]
fn slow_typed_grouping_equals_generic_grouping() {
    use rand::{RngExt, SeedableRng};
    let seed = (0xdead_beef, 0xcafe_babe);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(7));
    let dict: Arc<[Arc<str>]> = (0..40).map(|i| Arc::from(format!("s{i:02}"))).collect();
    for _ in 0..300 {
        let n = rng.random_range(0..120);
        let text = |rng: &mut rand_chacha::ChaCha8Rng| {
            if rng.random_bool(0.1) {
                Value::Null
            } else {
                // Half from the dictionary, half extras.
                Value::text(&format!("s{:02}", rng.random_range(0..80)))
            }
        };
        let mut d = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
        let mut t = Column::empty(DataType::Text);
        let mut ints = Column::empty(DataType::Int64);
        for _ in 0..n {
            let v = text(&mut rng);
            d.push(&v);
            t.push(&v);
            ints.push(&if rng.random_bool(0.1) {
                Value::Null
            } else {
                // Multiples of 1024: the hasher must not cluster them.
                Value::Int64(rng.random_range(-5i64..5) << 10)
            });
        }
        let rows: Vec<usize> = (0..n).filter(|_| rng.random_bool(0.7)).collect();
        let mut floats = Column::empty(DataType::Float64);
        let mut bools = Column::empty(DataType::Bool);
        let mut bytes = Column::empty(DataType::Bytes);
        let mut wide_decs = Column::empty(DataType::decimal(25, 5).unwrap());
        for _ in 0..n {
            floats.push(&match rng.random_range(0..8) {
                0 => Value::Null,
                1 => Value::float(f64::NAN),
                2 => Value::float(-0.0),
                k => Value::float(f64::from(k % 3)),
            });
            bools.push(&match rng.random_range(0..5) {
                0 => Value::Null,
                k => Value::Bool(k % 2 == 0),
            });
            bytes.push(&match rng.random_range(0..5) {
                0 => Value::Null,
                k => Value::Bytes(Arc::from([k].as_slice())),
            });
            wide_decs.push(&match rng.random_range(0..6) {
                0 => Value::Null,
                // Small i64-fitting values stored in an Int128 column must hash and match
                // identically to their standalone Value::Decimal representation.
                1 => Value::decimal(0, 5).unwrap(),
                2 => Value::decimal(100_000, 5).unwrap(),
                3 => Value::decimal(-42, 5).unwrap(),
                4 => Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap(),
                _ => Value::decimal(-1_234_567_890_123_456_789_012_345, 5).unwrap(),
            });
        }
        let all = [&d, &t, &ints, &floats, &bools, &bytes, &wide_decs];
        for col in all {
            assert_eq!(group(&[col], &rows), group_values(&[col], &rows));
        }
        // Several key columns: any two, three and all of them, in a random order.
        for _ in 0..6 {
            let count = rng.random_range(2..=all.len());
            let columns: Vec<&Column> = (0..count)
                .map(|_| all[rng.random_range(0..all.len())])
                .collect();
            assert_eq!(group(&columns, &rows), group_values(&columns, &rows));
            // A row's slots hash as its values do (a text and a dictionary code alike)
            // and equal exactly the keys that its values equal.
            let key_of = |r: usize| -> Vec<Value> { columns.iter().map(|c| c.get(r)).collect() };
            for &r in rows.iter().take(30) {
                let key = key_of(r);
                assert_eq!(
                    slots_hash(&columns, r, seed),
                    key_hash(&key, seed),
                    "{key:?}"
                );
                for &o in rows.iter().take(30) {
                    let other = key_of(o);
                    let is = columns.iter().zip(&other).all(|(c, v)| slot_is(c, r, v));
                    assert_eq!(is, key == other, "{key:?}");
                    let same = columns.iter().all(|c| slots_same(c, r, c, o));
                    assert_eq!(same, key == other, "{key:?}");
                }
            }
            // The rows' hashes a column at a time are the hashes row by row, with a
            // dictionary column's from its codes' texts or without.
            let by_row: Vec<u64> = rows
                .iter()
                .map(|r| slots_hash(&columns, *r, seed))
                .collect();
            let none = vec![None; columns.len()];
            assert_eq!(rows_hash(&columns, &rows, &none, seed), by_row);
            let texts: Vec<Option<Vec<u64>>> = columns
                .iter()
                .map(|c| match c.data() {
                    ColumnVec::Dict(d) if d.extra().is_empty() => {
                        Some(d.dict.iter().map(|s| text_hash(s, seed)).collect())
                    }
                    _ => None,
                })
                .collect();
            let of_code: Vec<Option<&[u64]>> = texts.iter().map(|t| t.as_deref()).collect();
            assert_eq!(rows_hash(&columns, &rows, &of_code, seed), by_row);
        }
    }
    // A column of codes alone (no text outside its dictionary), hashed from the codes.
    let mut codes = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
    for i in [3, 3, 39, 0] {
        codes.push(&Value::text(&format!("s{i:02}")));
    }
    codes.push(&Value::Null);
    let of_code: Vec<u64> = dict.iter().map(|s| text_hash(s, seed)).collect();
    let rows = [4, 0, 2, 1, 3];
    assert_eq!(
        rows_hash(&[&codes], &rows, &[Some(&of_code)], seed),
        rows.map(|r| key_hash(&[codes.get(r)], seed))
    );
    // Exactly at and just past the dense threshold (code_count <= 2 * rows + 64).
    let one: Arc<[Arc<str>]> = (0..66).map(|i| Arc::from(format!("{i:03}"))).collect();
    let mut d = Column::new(ColumnVec::Dict(Dict::new(one)), Vec::new());
    for i in [0, 5, 0, 65] {
        d.push(&Value::text(&format!("{i:03}")));
    }
    for rows in [&[0usize][..], &[0, 1], &[0, 1, 2, 3]] {
        assert_eq!(group(&[&d], rows), group_values(&[&d], rows));
    }
}

#[test]
fn dictionary_comparisons_match_text_comparisons() {
    let values = [Some("d"), None, Some("a"), Some("b"), Some("e"), Some("c")];
    for lit in ["a", "b", "c", "d", "e", "f", ""] {
        for op in [
            CmpOp::Eq,
            CmpOp::Ne,
            CmpOp::Lt,
            CmpOp::Le,
            CmpOp::Gt,
            CmpOp::Ge,
        ] {
            let lit = Value::text(lit);
            assert_eq!(
                cmp_typed(&dict_column(&values), op, &lit),
                cmp_typed(&text_column(&values), op, &lit),
                "{op:?} {lit:?}"
            );
        }
    }
    let empty = dict_column(&[None, None]);
    assert_eq!(
        cmp_typed(&empty, CmpOp::Eq, &Value::text("x")),
        Some(vec![None, None])
    );
}

/// A random orderable column: kind 0 `Int64`, 1 `Float64` (NaN, ±0.0,
/// ±inf), 2 `Bool`, 3 `Text`, 4 `Dict` over `b, d, f` (other strings are extras), 5 `Dict`
/// over an empty dictionary (extras only). NULL slots get garbage payloads, `u32::MAX` codes
/// for `Dict`.
fn orderable_column(kind: usize, seeds: &[Option<u8>]) -> Column {
    let mut col = match kind {
        4 => Column::new(
            ColumnVec::Dict(Dict::new(
                ["b", "d", "f"].into_iter().map(Arc::from).collect(),
            )),
            Vec::new(),
        ),
        5 => Column::new(ColumnVec::Dict(Dict::new(Vec::new().into())), Vec::new()),
        _ => Column::empty(
            [
                DataType::Int64,
                DataType::Float64,
                DataType::Bool,
                DataType::Text,
            ][kind],
        ),
    };
    for s in seeds {
        let v = s.map_or(Value::Null, |k| match kind {
            0 => Value::Int64([i64::MIN, -1, 0, 1, i64::MAX][usize::from(k % 5)]),
            1 => Value::float(
                [
                    f64::NAN,
                    -0.0,
                    0.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    -1.5,
                    2.0,
                ][usize::from(k % 7)],
            ),
            2 => Value::Bool(k % 2 == 0),
            _ => Value::text(["a", "b", "c", "d", "e", "f", "g", ""][usize::from(k % 8)]),
        });
        col.push(&v);
    }
    // Junk in the NULL slots' payloads (the parts, rebuilt into a checked column).
    let t = col.data_type();
    let (mut data, validity) = col.into_parts();
    for (i, s) in seeds.iter().enumerate() {
        if s.is_none() {
            match &mut data {
                ColumnVec::Int16(v) => v[i] = 42,
                ColumnVec::Int32(v) => v[i] = 42,
                ColumnVec::Int64(v) => v[i] = 42,
                ColumnVec::Int128(v) => v[i] = 42,
                ColumnVec::Interval(v) => v[i] = rizzdb_core::Interval::new(1, 2, 3),
                ColumnVec::Float32(v) => v[i] = rizzdb_core::F32::new(f32::NAN),
                ColumnVec::Float64(v) => v[i] = rizzdb_core::F64::new(f64::NAN),
                ColumnVec::Bool(v) => v[i] = true,
                ColumnVec::Text(v) => v[i] = Arc::from("junk"),
                ColumnVec::Dict(d) => d.codes[i] = u32::MAX,
                ColumnVec::Array(v) => {
                    v[i] = rizzdb_core::ArrayVal::empty(rizzdb_core::ArrayElemType::Text);
                }
                ColumnVec::Json(_) | ColumnVec::Bytes(_) => unreachable!("not orderable"),
            }
        }
    }
    Column::typed(t, data, validity)
}

proptest::proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    /// U6: the typed slot comparator equals `Value::cmp` on every pair of slots.
    #[test]
    fn cmp_slots_equals_value_order(
        kind in 0..6usize,
        seeds in proptest::collection::vec(
            proptest::option::weighted(0.8, proptest::prelude::any::<u8>()),
            0..16,
        ),
    ) {
        let col = orderable_column(kind, &seeds);
        for i in 0..col.len() {
            for j in 0..col.len() {
                proptest::prop_assert_eq!(
                    cmp_slots(&col, i, j),
                    col.get(i).cmp(&col.get(j)),
                    "slots {} and {}", i, j
                );
            }
        }
    }
}

#[test]
fn keyed_group_hashes_are_seed_sensitive_and_consistent() {
    let seed_a = (0x1020_3040_5060_7080, 0x90a0_b0c0_d0e0_f001);
    let seed_b = (0xfe12_dc34_ba56_9878, 0x769a_54bc_32de_10f3);

    let mut ints = Column::empty(DataType::Int64);
    let mut texts = Column::empty(DataType::Text);
    for i in 0..64i64 {
        ints.push(&Value::Int64(i));
        texts.push(&Value::text(&format!("k-{i:03}")));
    }
    let cols = [&ints, &texts];
    let rows: Vec<usize> = (0..64).collect();
    let none = [None, None];

    for seed in [seed_a, seed_b] {
        let bulk = rows_hash(&cols, &rows, &none, seed);
        for &r in &rows {
            let key = vec![ints.get(r), texts.get(r)];
            assert_eq!(slots_hash(&cols, r, seed), key_hash(&key, seed));
            assert_eq!(bulk[r], key_hash(&key, seed));
        }
    }

    assert_ne!(
        rows_hash(&cols, &rows, &none, seed_a),
        rows_hash(&cols, &rows, &none, seed_b)
    );
    assert_ne!(
        single_i64_key_hash(42, seed_a),
        single_i64_key_hash(42, seed_b)
    );
    assert_ne!(
        single_text_key_hash("alpha", seed_a),
        single_text_key_hash("alpha", seed_b)
    );
    assert_ne!(single_null_key_hash(seed_a), single_null_key_hash(seed_b));
    assert_ne!(
        crate::aggregator::sparse_hash(42, seed_a),
        crate::aggregator::sparse_hash(42, seed_b)
    );
}

#[test]
fn group_table_and_group_firsts_poll_cancellation() {
    use core::sync::atomic::{AtomicU64, Ordering};
    use rizzdb_core::ctx::{Resources, SharedResources};

    struct CancelAfter {
        limit: u64,
        calls: AtomicU64,
    }
    impl CancelAfter {
        fn new(limit: u64) -> Self {
            Self {
                limit,
                calls: AtomicU64::new(0),
            }
        }
    }
    impl Resources for CancelAfter {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.calls.fetch_add(1, Ordering::Relaxed) >= self.limit {
                return Err(rizzdb_core::Error::query_cancelled(
                    rizzdb_core::CancelKind::UserRequest,
                    "cancel after",
                ));
            }
            Ok(())
        }
        fn reserve(&self, _bytes: usize) -> rizzdb_core::Result<()> {
            self.check_cancel()
        }
        fn try_reserve(&self, _bytes: usize) -> rizzdb_core::Result<bool> {
            self.check_cancel()?;
            Ok(true)
        }
        fn release(&self, _bytes: usize) {}
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    // 1. `group_firsts` / `assign_hashed` polls cancellation on large inputs.
    let mut col = Column::empty(DataType::Int64);
    for i in 0..2_048i64 {
        col.push(&Value::Int64(i));
    }
    let rows: Vec<usize> = (0..2_048).collect();
    let cancel_gf = CancelAfter::new(3);
    let err =
        group_firsts(&[&col], &rows, &cancel_gf).expect_err("group_firsts must poll check_cancel");
    assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));

    // 2. `GroupTable::try_insert` polls cancellation inside the rehash loop (after `next_slots`
    //    reserves) and leaves existing entries and memory accounting intact.
    struct RehashCancelRes {
        armed: core::sync::atomic::AtomicBool,
        rehash_slots_reserved: core::sync::atomic::AtomicBool,
        tripped_in_rehash: core::sync::atomic::AtomicBool,
        held: AtomicU64,
        held_at_trip: AtomicU64,
    }
    impl Resources for RehashCancelRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.armed.load(Ordering::Relaxed)
                && self.rehash_slots_reserved.load(Ordering::Relaxed)
            {
                self.tripped_in_rehash.store(true, Ordering::Relaxed);
                self.held_at_trip
                    .store(self.held.load(Ordering::Relaxed), Ordering::Relaxed);
                return Err(rizzdb_core::Error::query_cancelled(
                    rizzdb_core::CancelKind::UserRequest,
                    "cancel inside rehash",
                ));
            }
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            self.check_cancel()?;
            self.held.fetch_add(bytes as u64, Ordering::Relaxed);
            if self.armed.load(Ordering::Relaxed) && bytes == 4_096 * core::mem::size_of::<u64>() {
                self.rehash_slots_reserved.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
        fn try_reserve(&self, bytes: usize) -> rizzdb_core::Result<bool> {
            self.reserve(bytes)?;
            Ok(true)
        }
        fn release(&self, bytes: usize) {
            self.held.fetch_sub(bytes as u64, Ordering::Relaxed);
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let rehash_res = Arc::new(RehashCancelRes {
        armed: core::sync::atomic::AtomicBool::new(false),
        rehash_slots_reserved: core::sync::atomic::AtomicBool::new(false),
        tripped_in_rehash: core::sync::atomic::AtomicBool::new(false),
        held: AtomicU64::new(0),
        held_at_trip: AtomicU64::new(0),
    });
    let mut table = GroupTable::new(SharedResources::new(
        Arc::clone(&rehash_res) as Arc<dyn Resources + Send + Sync>
    ));
    let key_hash_for = |i: u64| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    // Fill to exactly half of the 2048-slot table so the next insert triggers a resize to 4096.
    for i in 0..1_024u64 {
        assert_eq!(table.try_insert(key_hash_for(i)).unwrap(), i as u32);
    }
    let extra_hash = key_hash_for(1_024);
    rehash_res.armed.store(true, Ordering::Relaxed);
    let err = table
        .try_insert(extra_hash)
        .expect_err("GroupTable rehash loop must poll check_cancel");
    assert!(matches!(err, rizzdb_core::Error::QueryCancelled { .. }));
    assert!(
        rehash_res.tripped_in_rehash.load(Ordering::Relaxed),
        "cancellation must fire inside the rehash loop after next_slots reservation"
    );
    // Dropping `next_slots` releases the full 4096-slot temporary buffer.
    let rehash_bytes = (4_096 * core::mem::size_of::<u64>()) as u64;
    assert_eq!(
        rehash_res.held.load(Ordering::Relaxed),
        rehash_res.held_at_trip.load(Ordering::Relaxed) - rehash_bytes
    );
    // Existing entries remain intact and the aborted entry was not inserted.
    for i in 0..1_024u64 {
        let idx = i as usize;
        assert_eq!(table.find(key_hash_for(i), |g| g == idx), Some(i as u32));
    }
    assert_eq!(table.find(extra_hash, |_| true), None);
    // Disarming allows inserting the next group cleanly at index 1024.
    rehash_res.armed.store(false, Ordering::Relaxed);
    assert_eq!(table.try_insert(extra_hash).unwrap(), 1_024);
    assert_eq!(table.find(extra_hash, |g| g == 1_024), Some(1_024));
}
