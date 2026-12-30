//! Column-format runs: random row-tree entry sets round-trip through the column writer and
//! reader (cursors, point reads, lazy rows, raw blocks and their keys, zones); every truncation
//! and every bit flip is rejected; the block format must match the run (rule C1); entries runs
//! are unaffected.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{DataType, Error, Row, TableId, Timestamp, Value};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::RunRef;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec, Zone, zoned};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::encode_row_value;
use rizzdb_lsm::{
    BlockCache, RunCursor, RunHandle, RunOptions, RunValue, RunWriter, Seek, Tree, key_hash,
};

const TABLE: TableId = TableId::new(7);

type Entry = (u64, u64, Option<Row>);

fn specs() -> Arc<[ColumnSpec]> {
    vec![
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Text,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: true,
        },
    ]
    .into()
}

fn format() -> BlockFormat {
    BlockFormat::Columns(specs())
}

fn row(n: i64, s: &str, v: Option<i64>) -> Row {
    Row::new(vec![
        Value::Int64(n),
        Value::text(s),
        v.map_or(Value::Null, Value::Int64),
    ])
}

fn sorted(raw: Vec<Entry>) -> Vec<Entry> {
    let map: BTreeMap<(u64, std::cmp::Reverse<u64>), Option<Row>> = raw
        .into_iter()
        .map(|(k, t, v)| ((k, std::cmp::Reverse(t)), v))
        .collect();
    map.into_iter().map(|((k, t), v)| (k, t.0, v)).collect()
}

fn entries() -> impl Strategy<Value = Vec<Entry>> {
    prop::collection::vec(
        (
            0u64..60,
            1u64..20,
            prop::option::weighted(
                0.8,
                (
                    any::<i64>(),
                    "[a-c]{0,3}|[a-z]{10,30}",
                    prop::option::of(-5i64..5),
                )
                    .prop_map(|(n, s, v)| row(n, &s, v)),
            ),
        ),
        1..200,
    )
    .prop_map(sorted)
}

fn options(max_entries: usize, column_bytes: usize) -> RunOptions {
    RunOptions {
        format: format(),
        group_entries: max_entries,
        group_bytes: column_bytes,
        ..RunOptions::default()
    }
}

fn write(vfs: &dyn Vfs, id: u64, entries: &[Entry], opts: RunOptions) -> RunRef {
    let mut w = RunWriter::new(vfs, FileId(id), Tree::Rows, TABLE, 3, opts).unwrap();
    for (s, t, r) in entries {
        w.push(
            &row_key(*s),
            Timestamp::new(*t),
            r.as_ref().map(encode_row_value).as_deref(),
        )
        .unwrap();
    }
    w.finish().unwrap()
}

fn open(vfs: &dyn Vfs, run: &RunRef) -> rizzdb_core::Result<RunHandle> {
    RunHandle::open_format(vfs, run, Tree::Rows, TABLE, &format())
}

fn collect(mut c: RunCursor) -> Vec<Entry> {
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        let seq = rizzdb_lsm::key::row_sequence(e.key).unwrap();
        let row = e.value().map(|v| match v {
            RunValue::Row(r) => r.clone(),
            RunValue::Owner(_) => panic!("owner in the row tree"),
        });
        out.push((seq, e.ts.get(), row));
        c.advance().unwrap();
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Cursors, point reads, raw blocks, keys and zones agree with the entries, with and
    /// without a cache, at block bounds from 2 entries to the defaults.
    #[test]
    fn slow_column_runs_round_trip(
        entries in entries(),
        (max_entries, column_bytes) in prop_oneof![
            Just((2usize, 16 << 10)), Just((16, 1 << 10)), Just((1024, 300)), Just((1024, 16 << 10))
        ],
        cached in any::<bool>(),
    ) {
        let vfs = SimVfs::new(1);
        let run = write(&vfs, 5, &entries, options(max_entries, column_bytes));
        let mut h = open(&vfs, &run).unwrap();
        if cached {
            h = h.with_cache(Arc::new(BlockCache::new(1 << 20, rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache))));
        }
        let h = Arc::new(h);
        prop_assert_eq!(collect(RunCursor::seek(h.clone(), Seek::First).unwrap()), entries.clone());
        // Point reads at every key and a few timestamps.
        for (s, _, _) in &entries {
            for at in [1u64, 5, 10, 25] {
                let key = row_key(*s);
                let got = h.get(&key, key_hash(&key), Timestamp::new(at)).unwrap();
                let want = entries
                    .iter()
                    .find(|(k, t, _)| k == s && *t <= at)
                    .map(|(_, t, r)| (Timestamp::new(*t), r.clone().map(RunValue::Row)));
                prop_assert_eq!(got, want);
            }
        }
        // Raw blocks: keys checked against the run, zones equal to the values'.
        let mut seen = 0;
        for b in 0..h.block_count() {
            let raw = h.read_raw(b).unwrap();
            let keys = raw.decode_keys().unwrap();
            h.check_keys(b, &keys).unwrap();
            // A group passes `group_entries` only by its last sequence (it splits between
            // sequences).
            let n = keys.sequences.len();
            if n > max_entries {
                let last = keys.sequences[n - 1];
                prop_assert!(keys.sequences[max_entries - 1..].iter().all(|s| *s == last));
            }
            let zones = h.zones(b).unwrap().unwrap();
            let mut z = 0;
            for (c, spec) in specs().iter().enumerate() {
                let col = raw.decode_column(c, *spec, None).unwrap();
                let present: Vec<Value> = (0..col.len()).map(|j| col.get(j)).filter(|v| *v != Value::Null).collect();
                if zoned(spec.data_type) {
                    let refs: Vec<&Value> = present.iter().collect();
                    let nulls = u32::try_from(col.len() - present.len()).unwrap();
                    prop_assert_eq!(&zones[z], &Zone::of(&refs, nulls));
                    z += 1;
                }
            }
            seen += keys.sequences.len();
        }
        prop_assert_eq!(seen, entries.len());
    }
}

/// The lazily materialized rows equal the eager decode, and the fixed charge bounds what the
/// block holds once every row is materialized (the allocator delta is checked in
/// `block_charge.rs`; here the charge must cover raw bytes, keys, arrays and rows).
#[test]
fn lazy_rows_and_their_charge() {
    let entries: Vec<Entry> = (0..300u64)
        .map(|s| {
            (
                s,
                9,
                (s % 7 != 0).then(|| row(s as i64, &"x".repeat((s % 50) as usize), Some(1))),
            )
        })
        .collect();
    let vfs = SimVfs::new(1);
    let run = write(&vfs, 5, &entries, options(1024, 64 << 10));
    let h = open(&vfs, &run).unwrap();
    let block = h.read_block(0).unwrap();
    assert!(block.column_block().is_some());
    let raw = block.encoded_len() as u64;
    let rows: u64 = entries
        .iter()
        .filter_map(|e| e.2.as_ref())
        .map(|r| {
            let Value::Text(t) = &r.values()[1] else {
                unreachable!()
            };
            16 + 3 * std::mem::size_of::<Value>() as u64
                + (16u64 + t.len() as u64).next_multiple_of(8)
        })
        .sum();
    assert!(
        block.charge() >= raw + rows,
        "charge {} below raw {raw} + rows {rows}",
        block.charge()
    );
    assert_eq!(block.len(), entries.len());
    for (i, e) in entries.iter().enumerate() {
        let want = e.2.clone().map(RunValue::Row);
        assert_eq!(block.value(i).unwrap().cloned(), want, "entry {i}");
        assert_eq!(block.value(i).unwrap().cloned(), want, "again");
    }
}

fn content(vfs: &SimVfs) -> Vec<u8> {
    vfs.open(&file_name(FileId(5), FileKind::Run))
        .unwrap()
        .read_all()
        .unwrap()
}

fn with_content(data: &[u8]) -> SimVfs {
    let vfs = SimVfs::new(2);
    let mut f = vfs.create(&file_name(FileId(5), FileKind::Run)).unwrap();
    f.append(data).unwrap();
    vfs
}

fn reason(e: &Error) -> String {
    match e {
        Error::StorageCorrupted(c) => c.reason.clone(),
        e => panic!("not StorageCorrupted: {e:?}"),
    }
}

fn fixture() -> (Vec<Entry>, Vec<u8>, RunRef) {
    let entries: Vec<Entry> = sorted(
        (0..40u64)
            .flat_map(|s| {
                (1..=(s % 3 + 1)).map(move |t| {
                    (
                        s,
                        t * 3,
                        ((s + t) % 4 != 0).then(|| {
                            row(
                                s as i64,
                                if s % 2 == 0 {
                                    "a"
                                } else {
                                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                                },
                                Some(t as i64),
                            )
                        }),
                    )
                })
            })
            .collect(),
    );
    let vfs = SimVfs::new(1);
    let run = write(&vfs, 5, &entries, options(8, 16 << 10));
    (entries, content(&vfs), run)
}

/// Reads every block completely (keys against the run, every slot).
fn read_all(h: &Arc<RunHandle>) -> rizzdb_core::Result<usize> {
    let mut c = RunCursor::seek(h.clone(), Seek::First)?;
    let mut n = 0;
    while let Some(e) = c.entry() {
        let _ = e.value();
        n += 1;
        c.advance()?;
    }
    Ok(n)
}

#[test]
fn every_truncation_is_rejected() {
    let (_, data, run) = fixture();
    for cut in 0..data.len() {
        let vfs = with_content(&data[..cut]);
        assert!(open(&vfs, &run).is_err(), "cut {cut}");
        let mut short = run.clone();
        short.file.len = cut as u64;
        assert!(
            open(&vfs, &short).is_err(),
            "cut {cut} with a matching length"
        );
    }
}

/// Every single bit flip is caught at open (header, footer, meta and zone block) or when its
/// block is read, as `StorageCorrupted`.
#[test]
fn slow_every_bit_flip_is_rejected() {
    let (entries, data, run) = fixture();
    let h = open(&with_content(&data), &run).unwrap();
    assert!(h.block_count() >= 4, "{} blocks", h.block_count());
    drop(h);
    for i in 0..data.len() {
        for bit in 0..8 {
            let mut d = data.clone();
            d[i] ^= 1 << bit;
            let vfs = with_content(&d);
            let e = match open(&vfs, &run) {
                Err(e) => e,
                Ok(h) => {
                    read_all(&Arc::new(h)).expect_err(&format!("byte {i} bit {bit} not caught"))
                }
            };
            assert!(!reason(&e).is_empty());
        }
    }
    let h = Arc::new(open(&with_content(&data), &run).unwrap());
    assert_eq!(read_all(&h).unwrap(), entries.len());
}

/// C1: a column run opened as an entries run, and an entries run opened as a column run, are
/// rejected naming the rule; a 13b binary's check of the footer's reserved bytes is what a
/// column run's `zones_len` trips.
#[test]
fn the_block_format_must_match() {
    let (_, data, run) = fixture();
    let vfs = with_content(&data);
    let e = RunHandle::open(&vfs, &run, Tree::Rows, TABLE).unwrap_err();
    assert!(reason(&e).starts_with("C1"), "{e:?}");
    let entries_vfs = SimVfs::new(3);
    let mut w = RunWriter::new(
        &entries_vfs,
        FileId(5),
        Tree::Rows,
        TABLE,
        3,
        RunOptions::default(),
    )
    .unwrap();
    w.push(
        &row_key(1),
        Timestamp::new(1),
        Some(&encode_row_value(&row(1, "a", None))),
    )
    .unwrap();
    let entries_run = w.finish().unwrap();
    let e = open(&entries_vfs, &entries_run).unwrap_err();
    assert!(reason(&e).starts_with("C1"), "{e:?}");
    // An index tree is always entries-format, whatever the options say.
    let idx_tree = Tree::Index(rizzdb_core::IndexId::ZERO);
    let keys_vfs = SimVfs::new(4);
    let mut w = RunWriter::new(
        &keys_vfs,
        FileId(5),
        idx_tree,
        TABLE,
        3,
        options(16, 1 << 10),
    )
    .unwrap();
    let mut k = b"k".to_vec();
    k.extend_from_slice(&7u64.to_be_bytes());
    w.push(&k, Timestamp::new(1), Some(&7u64.to_le_bytes()))
        .unwrap();
    let key_run = w.finish().unwrap();
    RunHandle::open_format(&keys_vfs, &key_run, idx_tree, TABLE, &format()).unwrap();
    // Footer bytes 24–28 are the zone block length (non-zero for a column run).
    let footer = &data[data.len() - 64..];
    assert_ne!(&footer[24..28], &[0; 4]);
}

/// A row that does not fit the format poisons the writer with `StorageCorrupted`.
#[test]
fn a_row_that_does_not_fit_poisons_the_writer() {
    let vfs = SimVfs::new(1);
    let mut w =
        RunWriter::new(&vfs, FileId(5), Tree::Rows, TABLE, 3, options(16, 1 << 10)).unwrap();
    let bad = Row::new(vec![Value::Null, Value::text("a"), Value::Null]); // NULL in NOT NULL
    let e = w
        .push(
            &row_key(1),
            Timestamp::new(1),
            Some(&encode_row_value(&bad)),
        )
        .unwrap_err();
    assert!(matches!(e, Error::StorageCorrupted(_)), "{e:?}");
    assert!(
        w.push(&row_key(2), Timestamp::new(1), None).is_err(),
        "poisoned"
    );
}

/// `peek` returns a cached block without counting a hit or promoting it.
#[test]
fn read_raw_peeks_the_cache() {
    let (_, data, run) = fixture();
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = open(&with_content(&data), &run)
        .unwrap()
        .with_cache(cache.clone());
    let _ = h.block(0).unwrap();
    let before = cache.stats();
    let raw = h.read_raw(0).unwrap();
    assert_eq!(cache.stats().hits, before.hits);
    assert_eq!(cache.stats().misses, before.misses);
    assert!(raw.entries() > 0);
    let raw1 = h.read_raw(1).unwrap(); // not cached: read from the file, not inserted
    assert!(raw1.entries() > 0);
    assert_eq!(cache.stats().inserts, before.inserts);
}

/// A run whose `schema_columns` is below the format's (written before an `ADD COLUMN`) holds
/// rows of its own slots and opens under the longer format; one above the format's is rejected
/// at open (C13); a row wider than the run's slots is rejected by the writer. `push_value`
/// writes the same bytes as `push` of the encoded rows.
#[test]
fn schema_columns_and_push_value() {
    let vfs = SimVfs::new(1);
    let mut w =
        RunWriter::new(&vfs, FileId(5), Tree::Rows, TABLE, 2, options(16, 1 << 10)).unwrap();
    let short = Row::new(vec![Value::Int64(1), Value::text("a")]);
    w.push(
        &row_key(1),
        Timestamp::new(1),
        Some(&encode_row_value(&short)),
    )
    .unwrap();
    let run = w.finish().unwrap();
    let h = Arc::new(open(&vfs, &run).unwrap());
    assert_eq!(read_all(&h).unwrap(), 1);
    let narrow = BlockFormat::Columns(specs()[..2].into());
    let mut w =
        RunWriter::new(&vfs, FileId(6), Tree::Rows, TABLE, 3, options(16, 1 << 10)).unwrap();
    w.push(
        &row_key(1),
        Timestamp::new(1),
        Some(&encode_row_value(&row(1, "a", None))),
    )
    .unwrap();
    let wide = w.finish().unwrap();
    let e = RunHandle::open_format(&vfs, &wide, Tree::Rows, TABLE, &narrow).unwrap_err();
    assert!(reason(&e).starts_with("C13"), "{e:?}");
    let mut w =
        RunWriter::new(&vfs, FileId(7), Tree::Rows, TABLE, 2, options(16, 1 << 10)).unwrap();
    assert!(
        w.push(
            &row_key(1),
            Timestamp::new(1),
            Some(&encode_row_value(&row(1, "a", None)))
        )
        .is_err(),
        "a row wider than the run's slots"
    );

    let (entries, data, _) = fixture();
    let vfs = SimVfs::new(1);
    let mut w =
        RunWriter::new(&vfs, FileId(5), Tree::Rows, TABLE, 3, options(8, 16 << 10)).unwrap();
    for (s, t, r) in &entries {
        w.push_value(
            &row_key(*s),
            Timestamp::new(*t),
            r.clone().map(RunValue::Row).as_ref(),
        )
        .unwrap();
    }
    w.finish().unwrap();
    assert_eq!(content(&vfs), data, "push_value = push of the encoded rows");
}

/// A run written across an `ADD COLUMN` (rows of two slot counts) closes a block at each change
/// of slot count; every block holds its rows' count (C2: at most the run's), its zone entry has
/// that count (C11), and the rows read back as stored (short rows short).
#[test]
fn a_run_holds_blocks_of_two_slot_counts() {
    let vfs = SimVfs::new(2);
    let mut w =
        RunWriter::new(&vfs, FileId(9), Tree::Rows, TABLE, 3, options(16, 1 << 10)).unwrap();
    let mut expected = Vec::new();
    for s in 1..=12u64 {
        let k = i64::try_from(s).unwrap();
        let r = if s % 4 < 2 {
            Row::new(vec![Value::Int64(k), Value::text("old")])
        } else {
            row(k, "new", Some(k))
        };
        w.push(&row_key(s), Timestamp::new(s), Some(&encode_row_value(&r)))
            .unwrap();
        expected.push((s, s, Some(r)));
    }
    let run = w.finish().unwrap();
    let h = Arc::new(open(&vfs, &run).unwrap());
    assert!(h.block_count() >= 6, "a block per run of equal slot counts");
    let mut slots = Vec::new();
    for b in 0..h.block_count() {
        let raw = h.read_raw(b).unwrap();
        slots.push(raw.slots());
        let block = h.block(b).unwrap();
        for i in 0..block.len() {
            let Some(RunValue::Row(r)) = block.value(i).unwrap() else {
                panic!()
            };
            assert_eq!(r.values().len(), raw.slots());
        }
    }
    assert!(slots.contains(&2) && slots.contains(&3), "{slots:?}");
    assert_eq!(collect(RunCursor::seek(h, Seek::First).unwrap()), expected);
}

#[test]
fn enum_and_enum_array_column_runs_and_zones_roundtrip() {
    use rizzdb_core::{ArrayElemType, ArrayVal, ENUM_SORT_STEP, EnumTypeId};

    let eid = EnumTypeId::new(42);
    let enum_specs: Arc<[ColumnSpec]> = vec![
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Enum(eid),
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Array(ArrayElemType::Enum(eid)),
            nullable: true,
        },
    ]
    .into();

    let v_neg = Value::enum_val(eid, -ENUM_SORT_STEP);
    let v_high = Value::enum_val(eid, ENUM_SORT_STEP);
    let v_low = Value::enum_val(eid, 3 * ENUM_SORT_STEP);
    let arr1 = ArrayVal::from_values(
        ArrayElemType::Enum(eid),
        &[2],
        &[1],
        &[v_neg.clone(), v_low.clone()],
    )
    .unwrap();
    let arr_empty = ArrayVal::empty(ArrayElemType::Enum(eid));

    let rows = vec![
        (
            1u64,
            10u64,
            Some(Row::new(vec![
                Value::Int64(1),
                v_high.clone(),
                Value::Array(arr1),
            ])),
        ),
        (
            2u64,
            11u64,
            Some(Row::new(vec![
                Value::Int64(2),
                v_neg.clone(),
                Value::Array(arr_empty),
            ])),
        ),
        (
            3u64,
            12u64,
            Some(Row::new(vec![Value::Int64(3), Value::Null, Value::Null])),
        ),
        (
            4u64,
            13u64,
            Some(Row::new(vec![Value::Int64(4), v_low.clone(), Value::Null])),
        ),
    ];

    let vfs = SimVfs::new(77);
    let fmt = BlockFormat::Columns(enum_specs);
    let opts = RunOptions {
        format: fmt.clone(),
        group_entries: 16,
        group_bytes: 1 << 12,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(&vfs, FileId(55), Tree::Rows, TABLE, 3, opts).unwrap();
    for (s, t, r) in &rows {
        w.push(
            &row_key(*s),
            Timestamp::new(*t),
            r.as_ref().map(encode_row_value).as_deref(),
        )
        .unwrap();
    }
    let run = w.finish().unwrap();
    let h = Arc::new(RunHandle::open_format(&vfs, &run, Tree::Rows, TABLE, &fmt).unwrap());
    assert_eq!(
        collect(RunCursor::seek(h.clone(), Seek::First).unwrap()),
        rows
    );
    // Zone map on Enum column records exact signed min/max sort_order (-ENUM_SORT_STEP ..= 3*ENUM_SORT_STEP) + 1 NULL.
    let zones = h.zones(0).unwrap().expect("enum column has zone map");
    assert_eq!(zones[1], Zone::of(&[&v_neg, &v_high, &v_low], 1));
}
