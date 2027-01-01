//! Run format 2's row groups: group boundaries and continuations, the hard cap, the estimate's
//! determinism, the exact directory, the directory's golden bytes, one rejection per group rule,
//! and the refusal of a format-1 column run.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{Column, DataType, Error, Row, TableId, Timestamp, Value};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::RunRef;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::encoding::{Encoding, PackedU64};
use rizzdb_lsm::group::{
    ChunkId, GroupBuilder, GroupMeta, MAX_GROUP_ENTRIES, decode_directory, encode_directory,
};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::encode_row_value;
use rizzdb_lsm::{RunCursor, RunHandle, RunOptions, RunValue, RunWriter, Seek, Tree, key_hash};

const TABLE: TableId = TableId::new(7);

type Entry = (u64, u64, Option<Row>);

fn spec(data_type: DataType, nullable: bool) -> ColumnSpec {
    ColumnSpec {
        data_type,
        nullable,
    }
}

fn specs() -> Arc<[ColumnSpec]> {
    vec![spec(DataType::Int64, false), spec(DataType::Text, true)].into()
}

fn row(n: i64) -> Row {
    Row::new(vec![Value::Int64(n), Value::text(&format!("v{}", n % 7))])
}

fn options(group_entries: usize, group_bytes: usize, max: usize) -> RunOptions {
    RunOptions {
        format: BlockFormat::Columns(specs()),
        group_entries,
        group_bytes,
        max_group_entries: max,
        // Each group alone: these tests address a group's bytes where the index says (the
        // cluster layout has its own tests, `clusters_*`).
        cluster_bytes: 0,
        ..RunOptions::default()
    }
}

fn write_with(vfs: &dyn Vfs, specs: Arc<[ColumnSpec]>, entries: &[Entry], o: RunOptions) -> RunRef {
    let slots = u32::try_from(specs.len()).unwrap();
    let o = RunOptions {
        format: BlockFormat::Columns(specs),
        ..o
    };
    let mut w = RunWriter::new(vfs, FileId(5), Tree::Rows, TABLE, slots, o).unwrap();
    for (s, t, r) in entries {
        let v = r.as_ref().map(encode_row_value);
        w.push(&row_key(*s), Timestamp::new(*t), v.as_deref())
            .unwrap();
    }
    w.finish().unwrap()
}

fn write(vfs: &dyn Vfs, entries: &[Entry], o: RunOptions) -> RunRef {
    write_with(vfs, specs(), entries, o)
}

fn open_with(
    vfs: &dyn Vfs,
    run: &RunRef,
    specs: Arc<[ColumnSpec]>,
) -> rizzdb_core::Result<RunHandle> {
    RunHandle::open_format(vfs, run, Tree::Rows, TABLE, &BlockFormat::Columns(specs))
}

fn open(vfs: &dyn Vfs, run: &RunRef) -> rizzdb_core::Result<RunHandle> {
    open_with(vfs, run, specs())
}

fn collect(h: &Arc<RunHandle>) -> Vec<Entry> {
    let mut c = RunCursor::seek(h.clone(), Seek::First).unwrap();
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        let seq = u64::from_be_bytes(e.key.try_into().unwrap());
        let r = e.value().map(|v| match v {
            RunValue::Row(r) => r.clone(),
            RunValue::Owner(_) => panic!("a row tree"),
        });
        out.push((seq, e.ts.get(), r));
        c.advance().unwrap();
    }
    out
}

/// `versions` versions (ts descending) of each sequence in `seqs`.
fn versions(seqs: impl IntoIterator<Item = u64>, versions: u64) -> Vec<Entry> {
    let mut out = Vec::new();
    for s in seqs {
        for v in 0..versions {
            out.push((s, 1_000 - v, Some(row(i64::try_from(s * 10 + v).unwrap()))));
        }
    }
    out
}

/// Every group's directory entry, and their sizes.
fn groups(h: &RunHandle) -> Vec<GroupMeta> {
    h.groups().unwrap().to_vec()
}

/// Groups split only between sequences, at `group_entries`.
#[test]
fn groups_split_between_sequences() {
    let vfs = SimVfs::new(1);
    let entries = versions(0..200, 3);
    let run = write(&vfs, &entries, options(16, 1 << 20, 1 << 10));
    let h = Arc::new(open(&vfs, &run).unwrap());
    let g = groups(&h);
    assert!(g.len() > 10);
    for w in g.windows(2) {
        assert!(w[0].last_seq < w[1].first_seq, "{w:?}");
        assert!(!w[0].continued && !w[1].continues);
    }
    // 16 entries reached inside the sixth sequence: the group takes all 18.
    assert!(g[..g.len() - 1].iter().all(|m| m.entries == 18), "{g:?}");
    assert_eq!(collect(&h), entries);
}

/// A sequence with more versions than the target stays in one group.
#[test]
fn a_hot_sequence_stays_in_one_group() {
    let vfs = SimVfs::new(1);
    let mut entries = versions([1], 300);
    entries.extend(versions(2..10, 1));
    let run = write(&vfs, &entries, options(16, 1 << 20, 1 << 10));
    let h = Arc::new(open(&vfs, &run).unwrap());
    let g = groups(&h);
    assert_eq!(g[0].entries, 300);
    assert_eq!((g[0].first_seq, g[0].last_seq), (1, 1));
    assert_eq!(collect(&h), entries);
}

/// R2-M3 (lowered bound 64, targets 16): a sequence above the bound continues across groups
/// with both flags, every group at most the bound; cursors and point reads see every version.
#[test]
fn a_sequence_above_the_bound_continues() {
    let vfs = SimVfs::new(1);
    let mut entries = versions([1], 200);
    entries.extend(versions(2..4, 2));
    let run = write(&vfs, &entries, options(16, 1 << 20, 64));
    let h = Arc::new(open(&vfs, &run).unwrap());
    let g = groups(&h);
    assert_eq!(
        g.iter().map(|m| m.entries).collect::<Vec<_>>()[..4],
        [64, 64, 64, 8 + 4]
    );
    assert!(g[0].continued && !g[0].continues);
    assert!(g[1].continues && g[1].continued);
    assert!(g[3].continues && !g[3].continued);
    assert!(g.iter().all(|m| !m.clean || (!m.continues && !m.continued)));
    assert_eq!(collect(&h), entries);
    let key = row_key(1);
    for at in [1_000u64, 950, 870, 805, 801] {
        let got = h.get(&key, key_hash(&key), Timestamp::new(at)).unwrap();
        assert_eq!(got.map(|(t, _)| t.get()), Some(at), "at {at}");
    }
}

/// R2-M2: a hot sequence that follows other entries continues once the group's entries reach
/// the bound, whatever share of them that sequence holds.
#[test]
fn continuation_starts_when_the_group_reaches_the_bound() {
    let vfs = SimVfs::new(1);
    let mut entries = versions(0..50, 1);
    entries.extend(versions([50], 40));
    let run = write(&vfs, &entries, options(64, 1 << 20, 64));
    let h = Arc::new(open(&vfs, &run).unwrap());
    let g = groups(&h);
    assert_eq!(g[0].entries, 64);
    assert!(g[0].continued, "{g:?}");
    assert_eq!((g[1].first_seq, g[1].entries), (50, 26));
    assert!(g[1].continues);
    assert_eq!(collect(&h), entries);
}

/// R3-M5: tiny settings (16 and 64, the bound 128) continue at 128.
#[test]
fn tiny_settings_continue_at_128() {
    let vfs = SimVfs::new(1);
    let entries = versions([7], 300);
    for target in [16, 64] {
        let run = write(&vfs, &entries, options(target, 1 << 10, 128));
        let h = open(&vfs, &run).unwrap();
        let sizes: Vec<u32> = groups(&h).iter().map(|m| m.entries).collect();
        assert_eq!(sizes, [128, 128, 44], "target {target}");
        vfs.remove(&file_name(FileId(5), FileKind::Run)).unwrap();
    }
}

/// R3-M5: a bound below the target, or above the format's 2^20, is refused.
#[test]
fn max_group_entries_below_the_deep_target_is_refused() {
    let vfs = SimVfs::new(1);
    for o in [
        options(64, 1 << 10, 32),
        options(16, 1 << 10, MAX_GROUP_ENTRIES + 1),
    ] {
        match RunWriter::new(&vfs, FileId(9), Tree::Rows, TABLE, 2, o) {
            Err(Error::Unsupported { message }) => assert!(message.contains("max_group_entries")),
            other => panic!("expected Unsupported, got {:?}", other.map(|_| ())),
        }
    }
}

fn entries_strategy() -> impl Strategy<Value = Vec<Entry>> {
    proptest::collection::vec(
        (
            0u64..60,
            1u64..40,
            proptest::option::weighted(0.85, 0i64..1_000),
        ),
        1..400,
    )
    .prop_map(|raw| {
        let map: BTreeMap<(u64, std::cmp::Reverse<u64>), Option<Row>> = raw
            .into_iter()
            .map(|(s, t, v)| ((s, std::cmp::Reverse(t)), v.map(row)))
            .collect();
        map.into_iter().map(|((s, t), r)| (s, t.0, r)).collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// R2-M3: no group exceeds `max_group_entries`; and the directory is exact (exit 1): every
    /// group's entry equals the one recomputed from its chunks; the run round-trips.
    #[test]
    fn no_group_exceeds_max_group_entries(
        entries in entries_strategy(),
        (target, max) in prop_oneof![Just((2usize, 2usize)), Just((4, 8)), Just((16, 16)), Just((16, 64))],
        bytes in prop_oneof![Just(64usize), Just(1 << 20)],
    ) {
        let vfs = SimVfs::new(1);
        let run = write(&vfs, &entries, options(target, bytes, max));
        let h = Arc::new(open(&vfs, &run).unwrap());
        for (i, m) in h.groups().unwrap().iter().enumerate() {
            prop_assert!(m.entries as usize <= max);
            let block = h.read_block(i).unwrap();
            let g = block.column_block().unwrap();
            prop_assert_eq!(&g.recomputed_meta(&specs(), m), m);
        }
        prop_assert_eq!(collect(&h), entries);
    }
}

/// `order_lines`'s and `sel_col`'s schemas with values like the bench's.
/// A schema and its row generator.
type Schema = (Arc<[ColumnSpec]>, Box<dyn Fn(u64) -> Row>);

fn bench_schemas() -> [Schema; 2] {
    let money = DataType::decimal(14, 2).unwrap();
    let lines: Arc<[ColumnSpec]> = vec![
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(money, false),
        spec(money, false),
        spec(DataType::Date, false),
    ]
    .into();
    let mix = |i: u64, k: u64| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11) % k;
    let line = move |i: u64| {
        let qty = 1 + mix(i, 3);
        let price = 300 + mix(i ^ 1, 79_700);
        Row::new(vec![
            Value::Int64(i64::try_from(i / 3).unwrap()),
            Value::Int64(i64::try_from(i % 3).unwrap()),
            Value::Int64(i64::try_from(mix(i ^ 2, 200_000)).unwrap()),
            Value::Int64(i64::try_from(mix(i ^ 3, 500)).unwrap()),
            Value::Int64(i64::try_from(qty).unwrap()),
            Value::decimal(i128::from(price), 2).unwrap(),
            Value::decimal(i128::from(qty * price), 2).unwrap(),
            Value::date_days(i32::try_from(20_000 - mix(i ^ 4, 365)).unwrap()).unwrap(),
        ])
    };
    let sel: Arc<[ColumnSpec]> = vec![
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Text, false),
    ]
    .into();
    let sel_row = move |i: u64| {
        let id = i64::try_from(i).unwrap();
        Row::new(vec![
            Value::Int64(id),
            Value::Int64(i64::try_from(mix(i, 7)).unwrap()),
            Value::Int64(i64::try_from(mix(i ^ 1, 2)).unwrap()),
            Value::Int64(i64::try_from(mix(i ^ 2, 20)).unwrap()),
            Value::Int64(i64::try_from(mix(i ^ 3, 2)).unwrap()),
            Value::text(&format!("row {id:>9} of the sweep")),
        ])
    };
    [(lines, Box::new(line)), (sel, Box::new(sel_row))]
}

/// Decision 3 and R3-L1: the estimate closes groups deterministically: `order_lines` at the
/// shallow target's 4 096 entries and deep at the 65 536 entries (its rows fill 2 MiB later),
/// `sel_col` near 1 830 and, deep, four times the 14 600–14 900 of the spec's table (the deep
/// bound is 2 MiB: docs/internals/storage-and-wal.md, amendment of 2026-12-05), the same sizes on every write.
#[test]
fn slow_estimate_closes_groups_deterministically() {
    let [(lines, line), (sel, sel_row)] = bench_schemas();
    let size_of = |s: &Arc<[ColumnSpec]>, make: &dyn Fn(u64) -> Row, n: u64, deep: bool| {
        let vfs = SimVfs::new(1);
        let k = usize::from(deep);
        let o = RunOptions {
            group_entries: rizzdb_lsm::run::DEFAULT_GROUP_ENTRIES[k],
            group_bytes: rizzdb_lsm::run::DEFAULT_GROUP_BYTES[k],
            ..RunOptions::default()
        };
        let entries: Vec<Entry> = (1..=n).map(|i| (i, 3, Some(make(i)))).collect();
        let run = write_with(&vfs, s.clone(), &entries, o);
        let h = open_with(&vfs, &run, s.clone()).unwrap();
        h.groups()
            .unwrap()
            .iter()
            .map(|m| m.entries)
            .collect::<Vec<u32>>()
    };
    let shallow_lines = size_of(&lines, &*line, 20_000, false);
    assert!(
        shallow_lines[..4].iter().all(|e| *e == 4_096),
        "{shallow_lines:?}"
    );
    let deep_lines = size_of(&lines, &*line, 70_000, true);
    assert_eq!(deep_lines[0], 65_536, "{deep_lines:?}");
    let shallow_sel = size_of(&sel, &*sel_row, 10_000, false);
    assert!((1_700..=1_950).contains(&shallow_sel[0]), "{shallow_sel:?}");
    let deep_sel = size_of(&sel, &*sel_row, 64_000, true);
    assert!((54_000..=62_000).contains(&deep_sel[0]), "{deep_sel:?}");
    assert_eq!(
        size_of(&sel, &*sel_row, 64_000, true),
        deep_sel,
        "deterministic"
    );
    eprintln!(
        "order_lines: shallow {}, deep {}; sel_col: shallow {}, deep {}",
        shallow_lines[0], deep_lines[0], shallow_sel[0], deep_sel[0]
    );
}

// ---------------------------------------------------------------------------------------------
// Golden bytes and rejections

/// The run's file bytes.
fn content(vfs: &SimVfs) -> Vec<u8> {
    let f = vfs.open(&file_name(FileId(5), FileKind::Run)).unwrap();
    f.read_all().unwrap()
}

/// The directory block's range in a run file.
fn dir_range(bytes: &[u8]) -> std::ops::Range<usize> {
    let footer = bytes.len() - 64;
    let len = u32::from_le_bytes(bytes[footer + 24..footer + 28].try_into().unwrap()) as usize;
    footer - len..footer
}

/// `bytes` with the meta CRC and the footer CRC recomputed, written back; the new `RunRef`.
fn resealed(vfs: &SimVfs, run: &RunRef, mut bytes: Vec<u8>) -> RunRef {
    let footer = bytes.len() - 64;
    let index_at = u64::from_le_bytes(bytes[footer..footer + 8].try_into().unwrap()) as usize;
    let meta_crc = rizzdb_log::crc32c(&bytes[index_at..footer]);
    bytes[footer + 40..footer + 44].copy_from_slice(&meta_crc.to_le_bytes());
    let crc = rizzdb_log::crc32c(&bytes[footer..footer + 60]);
    bytes[footer + 60..footer + 64].copy_from_slice(&crc.to_le_bytes());
    let name = file_name(FileId(5), FileKind::Run);
    vfs.remove(&name).unwrap();
    let mut f = vfs.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    let mut r = run.clone();
    r.file.footer_crc = crc;
    r
}

/// Rewrites one chunk of group 0 (its CRC recomputed) at `range` in the file.
fn rechunked(bytes: &mut [u8], range: std::ops::Range<usize>, chunk: &[u8]) {
    assert_eq!(chunk.len(), range.len());
    bytes[range].copy_from_slice(chunk);
}

fn le(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// Exit 1 (golden bytes, by hand): the directory of a clean group of two sequences and one of
/// two versions with a tombstone, continuing across a lowered bound, and their key chunks.
#[test]
fn row_group_golden_bytes() {
    let vfs = SimVfs::new(1);
    let s: Arc<[ColumnSpec]> = vec![spec(DataType::Int64, false)].into();
    let r = |n: i64| Some(Row::new(vec![Value::Int64(n)]));
    // Group 0: (10, 5, 7), (11, 5, 8): clean. Group 1: (12, 9, 1), (12, 8, tombstone),
    // continued at the bound 2; group 2: (12, 7, 3), continues.
    let entries: Vec<Entry> = vec![
        (10, 5, r(7)),
        (11, 5, r(8)),
        (12, 9, r(1)),
        (12, 8, None),
        (12, 7, r(3)),
    ];
    let o = RunOptions {
        format: BlockFormat::Columns(s.clone()),
        group_entries: 2,
        group_bytes: 1 << 20,
        max_group_entries: 2,
        cluster_bytes: 0,
        ..RunOptions::default()
    };
    let run = write_with(&vfs, s.clone(), &entries, o);
    let bytes = content(&vfs);
    let mut want = vec![3, 0, 0, 0]; // group_count
    // Group 0: first_seq 10, entries 2, distinct 2, puts 2, clean, ts 5..5, 1 slot.
    want.extend_from_slice(&le(10));
    want.extend_from_slice(&[2, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1]);
    want.extend_from_slice(&le(5));
    want.extend_from_slice(&le(5));
    want.extend_from_slice(&[1, 0]);
    // Chunk lengths: sequences 1 + 9 + 1 + 4, timestamps 1 + 9 + 0 + 4, no kinds, the slot
    // 2 + 9 + 1 + 4.
    for l in [15u32, 14, 0, 16] {
        want.extend_from_slice(&l.to_le_bytes());
    }
    // The slot's zone: 0 NULLs, values, 7 and 8.
    want.extend_from_slice(&[0, 0, 0, 0, 1]);
    want.extend_from_slice(&7i64.to_le_bytes());
    want.extend_from_slice(&8i64.to_le_bytes());
    // Group 1: first_seq 12, entries 2, distinct 1, puts 1, continued (bit 2), ts 8..9.
    want.extend_from_slice(&le(12));
    want.extend_from_slice(&[2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 4]);
    want.extend_from_slice(&le(8));
    want.extend_from_slice(&le(9));
    want.extend_from_slice(&[1, 0]);
    // Sequences 1 + 9 + 0 + 4, timestamps 1 + 9 + 1 + 4, kinds 1 + 4, the slot 2 + 9 + 0 + 4.
    for l in [14u32, 15, 5, 15] {
        want.extend_from_slice(&l.to_le_bytes());
    }
    want.extend_from_slice(&[0, 0, 0, 0, 1]);
    want.extend_from_slice(&1i64.to_le_bytes());
    want.extend_from_slice(&1i64.to_le_bytes());
    // Group 2: first_seq 12, entries 1, distinct 1, puts 1, continues (bit 1), ts 7..7.
    want.extend_from_slice(&le(12));
    want.extend_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2]);
    want.extend_from_slice(&le(7));
    want.extend_from_slice(&le(7));
    want.extend_from_slice(&[1, 0]);
    for l in [14u32, 14, 5, 15] {
        want.extend_from_slice(&l.to_le_bytes());
    }
    want.extend_from_slice(&[0, 0, 0, 0, 1]);
    want.extend_from_slice(&3i64.to_le_bytes());
    want.extend_from_slice(&3i64.to_le_bytes());
    assert_eq!(&bytes[dir_range(&bytes)], &want[..]);
    // Group 0's key chunks, by hand: FOR [10, 11] = base 10, width 1, 0b10; [5, 5] = base 5,
    // width 0.
    let g0 = 32..32 + 15 + 14;
    let mut keys = vec![1];
    keys.extend_from_slice(&le(10));
    keys.extend_from_slice(&[1, 0b10]);
    keys.extend_from_slice(&rizzdb_log::crc32c(&keys).to_le_bytes());
    let mut ts = vec![1];
    ts.extend_from_slice(&le(5));
    ts.push(0);
    ts.extend_from_slice(&rizzdb_log::crc32c(&ts).to_le_bytes());
    assert_eq!(&bytes[g0], &[keys, ts].concat()[..]);
    // Group 1's kinds chunk: put, tombstone → 0b01.
    let h = Arc::new(open_with(&vfs, &run, s).unwrap());
    let g1 = h.groups().unwrap()[1].chunk_range(ChunkId::Kinds);
    let at = 32 + h.groups().unwrap()[0].encoded_len();
    assert_eq!(&bytes[at + g1.start..at + g1.end - 4], &[0b01]);
    assert_eq!(collect(&h), entries);
}

/// G0: a legacy format-1 column run is `StorageCorrupted` naming G0.
#[test]
fn format_1_column_run_is_corrupt_under_v6() {
    let vfs = SimVfs::new(1);
    let run = write(&vfs, &versions(0..4, 1), options(16, 1 << 20, 64));
    let mut bytes = content(&vfs);
    bytes[17] = 1;
    let name = file_name(FileId(5), FileKind::Run);
    vfs.remove(&name).unwrap();
    vfs.create(&name).unwrap().append(&bytes).unwrap();
    match open(&vfs, &run) {
        Err(Error::StorageCorrupted(c)) => {
            assert!(c.reason.starts_with("G0"), "{}", c.reason)
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
}

/// Every `.run` format (0, 2, 3, and 4) carries a non-zero header CRC in bytes `28..32` covering
/// bytes `0..28`, rejecting single-bit header corruption and zeroed legacy padding (`docs/internals/storage-and-wal.md`).
#[test]
fn run_header_crc_covers_formats_0_2_3_and_4() {
    use rizzdb_core::IndexId;
    use rizzdb_lsm::run::{BlockCompression, RunWriter};

    let check_case = |label: &str,
                      tree: Tree,
                      format: BlockFormat,
                      compression: BlockCompression,
                      expect_fmt: u8| {
        let vfs = SimVfs::new(0x0053_0001);
        let opts = RunOptions {
            format: format.clone(),
            compression,
            group_entries: 16,
            group_bytes: 1 << 20,
            max_group_entries: 64,
            ..RunOptions::default()
        };
        let mut w = RunWriter::new(&vfs, FileId(5), tree, TableId::new(1), 2, opts).unwrap();
        match tree {
            Tree::Rows => {
                let row = rizzdb_core::Row::new(vec![
                    rizzdb_core::Value::Int64(10),
                    rizzdb_core::Value::text("hello"),
                ]);
                let val = rizzdb_lsm::run::encode_row_value(&row);
                w.push(&1u64.to_be_bytes(), Timestamp::new(1), Some(&val))
                    .unwrap();
            }
            Tree::Index(_) => {
                let mut key = b"alpha".to_vec();
                key.extend_from_slice(&1u64.to_be_bytes());
                w.push(&key, Timestamp::new(1), Some(&1u64.to_le_bytes()))
                    .unwrap();
            }
        }
        let run = w.finish().unwrap();
        let name = file_name(FileId(5), FileKind::Run);
        let orig = vfs.open_read(&name).unwrap().read_all().unwrap();
        assert_eq!(orig[17], expect_fmt, "{label}: unexpected format byte");
        assert_ne!(
            &orig[28..32],
            &[0u8; 4],
            "{label}: header CRC must be non-zero"
        );

        // Clean open passes.
        RunHandle::open_format(&vfs, &run, tree, TableId::new(1), &format).unwrap();

        let rewrite = |bytes: &[u8]| {
            vfs.remove(&name).unwrap();
            vfs.create(&name).unwrap().append(bytes).unwrap();
        };

        // Zeroing bytes 28..32 (legacy Format-0/2/3 padding) must fail header CRC check.
        let mut zeroed = orig.clone();
        zeroed[28..32].copy_from_slice(&[0u8; 4]);
        rewrite(&zeroed);
        let err = RunHandle::open_format(&vfs, &run, tree, TableId::new(1), &format)
            .err()
            .unwrap();
        assert!(
            matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("header CRC")),
            "{label}: expected header CRC error on zeroed CRC, got {err:?}"
        );

        // Flipping any byte in header_crc (28..32) must fail.
        let mut bad_crc = orig.clone();
        bad_crc[30] ^= 0x80;
        rewrite(&bad_crc);
        assert!(RunHandle::open_format(&vfs, &run, tree, TableId::new(1), &format).is_err());

        // Flipping format byte between valid entries formats (e.g. 0 <-> 3 or 4 <-> 0) must fail.
        if expect_fmt == 0 || expect_fmt == 3 || expect_fmt == 4 {
            let mut flipped_fmt = orig;
            flipped_fmt[17] = if expect_fmt == 0 { 3 } else { 0 };
            rewrite(&flipped_fmt);
            let err = RunHandle::open_format(&vfs, &run, tree, TableId::new(1), &format)
                .err()
                .unwrap();
            assert!(
                matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("header CRC")),
                "{label}: expected header CRC error on format flip, got {err:?}"
            );
        }
    };

    check_case(
        "format-0",
        Tree::Rows,
        BlockFormat::Entries,
        BlockCompression::None,
        0,
    );
    check_case(
        "format-2",
        Tree::Rows,
        BlockFormat::Columns(specs()),
        BlockCompression::Lz4,
        2,
    );
    check_case(
        "format-3",
        Tree::Rows,
        BlockFormat::Entries,
        BlockCompression::Lz4,
        3,
    );
    check_case(
        "format-4",
        Tree::Index(IndexId::new(7)),
        BlockFormat::Entries,
        BlockCompression::Lz4,
        4,
    );
}

fn corrupt_reason(r: rizzdb_core::Result<impl Sized>) -> String {
    match r {
        Err(Error::StorageCorrupted(c)) => c.reason,
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("accepted"),
    }
}

/// One rejection per group rule: G1, G2 (with the continuation pairing and a continued last
/// group, review of A3–A4 M1 and L4), G3, G4, G5, G7 for a key chunk on the cache path (L2),
/// G13 through the directory's zone (for a FOR slot and a PLAIN Text one, L4) and G14. The
/// directory is rewritten under recomputed meta and footer CRCs, a chunk under its own CRC.
///
/// G15 has no case of its own: the directory fields it covers are each checked against the
/// chunks by another rule when those are decoded (`first_seq` and the last sequence by G3,
/// `min_ts`/`max_ts` by G4, `puts` by G5, the zones by G13), and `clean` is then implied by G2
/// (set iff the directory's counts are equal and no flag is set) with G3 and G5. Its decode
/// check of `clean` is defense in depth and cannot fail after G2. G15's dense-group sequences
/// rule is the scan's (item A6a).
#[test]
#[allow(clippy::too_many_lines)]
fn group_rules_reject() {
    // Group 0: sequences 0..4 once (clean); group 1: sequence 4 with three versions.
    let mut entries = versions(0..4, 1);
    entries.extend(versions([4], 3));
    let setup = || {
        let vfs = SimVfs::new(1);
        let run = write(&vfs, &entries, options(4, 1 << 20, 64));
        let bytes = content(&vfs);
        (vfs, run, bytes)
    };
    let dir_at = |b: &[u8]| dir_range(b).start + 4;
    // Directory offsets of group 0's fields, and of group 1's entry.
    let (first_seq, n, distinct, flags, slots_at) = (0, 8, 12, 20, 37);
    let g1_at = {
        let (vfs, run, _) = setup();
        let h = open(&vfs, &run).unwrap();
        let mut e = Vec::new();
        h.groups().unwrap()[0].encode(&mut e);
        e.len()
    };
    type Edit = Box<dyn Fn(&mut Vec<u8>, usize)>;
    let cases: Vec<(&str, Edit)> = vec![
        ("G2", Box::new(move |b, d| b[d + flags] |= 8)),
        (
            "G2",
            Box::new(move |b, d| b[d + n..d + n + 4].copy_from_slice(&0u32.to_le_bytes())),
        ),
        ("G2", Box::new(move |b, d| b[d + flags] ^= 1)), // clean cleared
        ("G2", Box::new(move |b, d| b[d + flags] |= 2)), // the first group continues
        (
            "G2",
            Box::new(move |b, d| b[d + first_seq..d + first_seq + 8].copy_from_slice(&le(9))),
        ),
        ("G2", Box::new(move |b, d| b[d + slots_at] = 3)),
        // L4: the pairing of `continues` with the previous group's `continued` and equal
        // sequences: group 1 continues (first_seq 4 after 3, group 0 not continued).
        (
            "with continues true",
            Box::new(move |b, d| b[d + g1_at + flags] |= 2),
        ),
        // ... and an equal sequence without the flags (group 1's first_seq 3 after 3).
        (
            "with continues false",
            Box::new(move |b, d| {
                b[d + g1_at + first_seq..d + g1_at + first_seq + 8].copy_from_slice(&le(3));
            }),
        ),
        // M1: the last group is continued.
        (
            "the last group is continued",
            Box::new(move |b, d| b[d + g1_at + flags] |= 4),
        ),
        (
            "G1",
            Box::new(move |b, d| {
                let at = d + slots_at + 2;
                let l = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
                b[at..at + 4].copy_from_slice(&(l + 1).to_le_bytes());
            }),
        ),
        (
            "G2",
            Box::new(move |b, d| {
                b[d + distinct..d + distinct + 4].copy_from_slice(&3u32.to_le_bytes());
            }),
        ),
    ];
    for (rule, edit) in cases {
        let (vfs, run, mut bytes) = setup();
        let d = dir_at(&bytes);
        edit(&mut bytes, d);
        let run = resealed(&vfs, &run, bytes);
        let r = corrupt_reason(open(&vfs, &run));
        assert!(r.contains(rule), "{rule}: {r}");
    }
    // Chunk rules, read at decode: G3 (a sequence that decreases), G4 (timestamps that do not
    // descend within a sequence), G5 (the kinds' puts), the zone (G13).
    let (vfs, run, bytes) = setup();
    let h = open(&vfs, &run).unwrap();
    let g = h.groups().unwrap().to_vec();
    let base1 = 32 + g[0].encoded_len();
    drop(h);
    let decode_err = |bytes: Vec<u8>| {
        let run = resealed(&vfs, &run, bytes);
        let h = open(&vfs, &run).unwrap();
        let e = h.read_block(0).err().or_else(|| h.read_block(1).err());
        match e {
            Some(Error::StorageCorrupted(c)) => c.reason,
            other => panic!("{other:?}"),
        }
    };
    // G3: group 0's sequences [0, 1, 2, 3] → [0, 2, 1, 3] at the same width (the ends kept).
    let mut b = bytes.clone();
    let seqs = g[0].chunk_range(ChunkId::Sequences);
    let mut chunk = Vec::new();
    PackedU64::encode(&[0, 2, 1, 3], &mut chunk);
    rechunked(&mut b, 32 + seqs.start..32 + seqs.end, &chunk);
    assert!(decode_err(b).starts_with("G3"));
    // G4: group 1's timestamps [1000, 999, 998] → [1000, 1000, 998].
    let mut b = bytes.clone();
    let ts = g[1].chunk_range(ChunkId::Timestamps);
    let mut chunk = Vec::new();
    PackedU64::encode(&[1_000, 1_000, 998], &mut chunk);
    rechunked(&mut b, base1 + ts.start..base1 + ts.end, &chunk);
    assert!(decode_err(b).starts_with("G4"));
    // G5: group 1's kinds [1, 1, 1] → [1, 0, 1].
    let mut b = bytes.clone();
    let kinds = g[1].chunk_range(ChunkId::Kinds);
    let mut chunk = vec![0b101];
    chunk.extend_from_slice(&rizzdb_log::crc32c(&[0b101]).to_le_bytes());
    rechunked(&mut b, base1 + kinds.start..base1 + kinds.end, &chunk);
    assert!(decode_err(b).starts_with("G5"));
    // G13 through the directory: group 0's Int64 zone minimum 0 → -1 (not tight).
    let mut b = bytes.clone();
    let d = dir_at(&b);
    let zone_min = d + slots_at + 2 + 4 * 5 + 5;
    b[zone_min..zone_min + 8].copy_from_slice(&(-1i64).to_le_bytes());
    let r = decode_err(b);
    assert!(r.contains("G13"), "{r}");
    // G13 for a PLAIN Text slot (exempt from the fused G13, checked by `check_zone` at the
    // decode; L4): group 0's Text zone minimum "v0" → "v/" (not tight).
    let h = open(&vfs, &resealed(&vfs, &run, bytes.clone())).unwrap();
    let text = specs()[1];
    assert_eq!(
        h.read_raw(0).unwrap().slot(1, text).unwrap().encoding(),
        Encoding::Plain
    );
    drop(h);
    let mut b = bytes.clone();
    let text_min = d + slots_at + 2 + 4 * 5 + 21 + 6;
    assert_eq!(&b[text_min..text_min + 2], b"v0");
    b[text_min + 1] = b'/';
    let r = decode_err(b);
    assert!(r.contains("G13"), "{r}");
    // G14: group 0's sequences chunk at width 0 with its packed byte left over (same length).
    let mut b = bytes.clone();
    let mut chunk = vec![1];
    chunk.extend_from_slice(&le(0));
    chunk.extend_from_slice(&[0, 0]);
    chunk.extend_from_slice(&rizzdb_log::crc32c(&chunk).to_le_bytes());
    rechunked(&mut b, 32 + seqs.start..32 + seqs.end, &chunk);
    let r = decode_err(b);
    assert!(r.contains("G14"), "{r}");
    // G7 on the cache path (L2): group 1's timestamps [1000, 999, 998] with base 997 (deltas
    // 3, 2, 1 at width 2, the same values): a scan's structural decode accepts them, the cache
    // path's full check does not.
    let mut b = bytes.clone();
    let mut chunk = vec![1];
    chunk.extend_from_slice(&le(997));
    chunk.extend_from_slice(&[2, 3 | (2 << 2) | (1 << 4)]);
    chunk.extend_from_slice(&rizzdb_log::crc32c(&chunk).to_le_bytes());
    rechunked(&mut b, base1 + ts.start..base1 + ts.end, &chunk);
    let run2 = resealed(&vfs, &run, b);
    let h = open(&vfs, &run2).unwrap();
    let keys = h.read_raw(1).unwrap().decode_keys().unwrap();
    assert_eq!(
        keys.ts.iter().map(|t| t.get()).collect::<Vec<_>>(),
        [1_000, 999, 998]
    );
    match h.read_block(1) {
        Err(Error::StorageCorrupted(c)) => {
            assert!(c.reason.contains("G7"), "{}", c.reason);
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
}

/// The open checks of finding M1 (review of A3–A4, L1): `Σ entries = props.entries` and
/// `Σ distinct − continues = props.distinct_keys`, through a rewritten directory at open and
/// through `decode_directory` directly.
#[test]
fn open_checks_reject_the_sums() {
    // Group 0: sequences 0..4 (clean); group 1: sequence 4 three times and 5 once (4
    // entries, 2 distinct).
    let mut entries = versions(0..4, 1);
    entries.extend(versions([4], 3));
    entries.extend(versions([5], 1));
    let vfs = SimVfs::new(1);
    let run = write(&vfs, &entries, options(4, 1 << 20, 64));
    let bytes = content(&vfs);
    let h = open(&vfs, &run).unwrap();
    let g = groups(&h);
    assert_eq!((g[1].entries, g[1].distinct), (4, 2));
    let mut e = Vec::new();
    g[0].encode(&mut e);
    let g1 = dir_range(&bytes).start + 4 + e.len();
    drop(h);
    // Group 1's entries 4 → 5 (still consistent within the entry): Σ entries 9 ≠ 8.
    let mut b = bytes.clone();
    b[g1 + 8..g1 + 12].copy_from_slice(&5u32.to_le_bytes());
    let r = corrupt_reason(open(&vfs, &resealed(&vfs, &run, b)));
    assert!(r.contains("Σ entries"), "{r}");
    // Group 1's distinct 2 → 1: Σ distinct 5 ≠ 6.
    let mut b = bytes.clone();
    b[g1 + 12..g1 + 16].copy_from_slice(&1u32.to_le_bytes());
    let r = corrupt_reason(open(&vfs, &resealed(&vfs, &run, b)));
    assert!(r.contains("Σ distinct"), "{r}");
    // Directly, with a continuation (whose shared sequence counts once).
    let mut dir = Vec::new();
    for m in &g {
        m.encode(&mut dir);
    }
    let mut block = Vec::new();
    encode_directory(&dir, g.len(), &mut block);
    let last: Vec<u64> = g.iter().map(|m| m.last_seq).collect();
    let lens: Vec<u32> = g
        .iter()
        .map(|m| u32::try_from(m.encoded_len()).unwrap())
        .collect();
    let s = specs();
    assert!(decode_directory(&block, &s, &last, &lens, 8, 6).is_ok());
    let e = decode_directory(&block, &s, &last, &lens, 9, 6)
        .unwrap_err()
        .to_string();
    assert!(e.contains("Σ entries"), "{e}");
    let e = decode_directory(&block, &s, &last, &lens, 8, 7)
        .unwrap_err()
        .to_string();
    assert!(e.contains("Σ distinct"), "{e}");
}

/// Review of A3–A4 (L5): a group spanning every sequence (`first_seq` 0, last `u64::MAX`)
/// neither overflows the span in G2 nor in `dense`.
#[test]
fn a_full_span_does_not_overflow() {
    let m = GroupMeta {
        first_seq: 0,
        last_seq: u64::MAX,
        entries: 2,
        distinct: 2,
        puts: 2,
        clean: true,
        continues: false,
        continued: false,
        clustered: false,
        min_ts: Timestamp::new(1),
        max_ts: Timestamp::new(1),
        slots: 0,
        chunk_lens: vec![20, 14, 0].into(),
        zones: Vec::new().into(),
    };
    assert!(!m.dense());
    let mut dir = Vec::new();
    m.encode(&mut dir);
    let mut block = Vec::new();
    encode_directory(&dir, 1, &mut block);
    let got = decode_directory(&block, &[], &[u64::MAX], &[34], 2, 2).unwrap();
    assert_eq!(got, [m]);
}

/// Review of A3–A4 (H1): the estimate is computed from running state, so building a deep
/// group costs O(slots) per entry, not O(entries) (262 144 entries took 6.5 s before and
/// 0.12 s after, release). Debug builds count the estimate's work: one unit per entry or slot
/// it visits.
#[cfg(debug_assertions)]
#[test]
fn group_estimate_is_constant_per_entry() {
    use rizzdb_lsm::group::{Close, GroupBounds};
    let s: Arc<[ColumnSpec]> =
        vec![spec(DataType::Int64, false), spec(DataType::Text, true)].into();
    let bounds = GroupBounds {
        group_entries: 65_536,
        group_bytes: usize::MAX,
        max_group_entries: MAX_GROUP_ENTRIES,
        max_group_bytes: rizzdb_lsm::group::MAX_GROUP_BYTES,
    };
    let mut b = GroupBuilder::new(s);
    let n: u64 = 20_000;
    for seq in 0..n {
        let r = row(i64::try_from(seq).unwrap());
        assert_eq!(b.close_before(seq, Some(2), &bounds), Close::No);
        b.push(seq, Timestamp::new(1_000 + seq % 3), Some(&r))
            .unwrap();
        let _ = b.estimate();
    }
    // Two estimates per entry (`close_before` and the writer's `bytes`), each 1 + 2 slots.
    let work = b.estimate_work();
    assert!(work <= 2 * n * 3, "estimate work {work} for {n} entries");
    // The running extremes are the directory's timestamps.
    let (_, meta) = b.finish(false);
    assert_eq!(meta.min_ts.get(), 1_000);
    assert_eq!(meta.max_ts.get(), 1_002);
}

/// Item A6b: `GroupBuilder::last_sequence_bytes` (`L` of the scan's memory bound) is what the
/// last sequence adds to the estimate at the group's widths (up to the rounding of four
/// bit-packed arrays), 0 for an empty builder, and starts again after `finish`.
#[test]
fn last_sequence_bytes_is_the_estimate_of_the_last_sequence() {
    let s: Arc<[ColumnSpec]> =
        vec![spec(DataType::Int64, false), spec(DataType::Text, true)].into();
    let mut b = GroupBuilder::new(s);
    assert_eq!(b.last_sequence_bytes(), 0);
    let r = |k: i64| {
        let text = if k % 4 == 0 {
            Value::Null
        } else {
            Value::text(&"x".repeat(usize::try_from(k % 9).unwrap()))
        };
        Row::new(vec![Value::Int64(k % 1_000), text])
    };
    // Sequence 0 has two versions, so the group is not clean before the last sequence.
    b.push(0, Timestamp::new(1_403), Some(&r(999))).unwrap();
    b.push(0, Timestamp::new(1_000), Some(&r(0))).unwrap();
    for seq in 1..50u64 {
        b.push(
            seq,
            Timestamp::new(1_001),
            Some(&r(i64::try_from(seq).unwrap() * 7)),
        )
        .unwrap();
    }
    let short = b.last_sequence_bytes();
    let before = b.estimate();
    for v in 0..400i64 {
        // Descending within the sequence, inside the timestamps' width so far.
        let ts = Timestamp::new(1_402 - u64::try_from(v).unwrap());
        if v % 50 == 7 {
            b.push(50, ts, None).unwrap();
        } else {
            b.push(50, ts, Some(&r(v * 13))).unwrap();
        }
    }
    let l = b.last_sequence_bytes();
    let added = b.estimate() - before;
    assert!(
        l.abs_diff(added) <= 4,
        "L {l}, the estimate grew by {added}"
    );
    assert!(
        l > 400 * 2 && l > 20 * short,
        "L {l} of 400 versions, {short} of one"
    );
    b.finish(false);
    assert_eq!(b.last_sequence_bytes(), 0);
    b.push(51, Timestamp::new(1), Some(&r(5))).unwrap();
    assert!(b.last_sequence_bytes() > 0);
}

/// Review of A6b (4d): a compaction's copy by index (`push_columns`) marks a sequence's first
/// entry as `push` does, so `last_sequence_bytes` is the same either way, at every entry.
#[test]
fn last_sequence_bytes_is_the_same_through_push_columns() {
    let s: Arc<[ColumnSpec]> =
        vec![spec(DataType::Int64, false), spec(DataType::Text, true)].into();
    // Entries: (sequence, timestamp, key, text); sequences 0..5 with 1, 3, 1, 40, 2 versions.
    let mut entries = Vec::new();
    for (seq, versions) in [(0u64, 1u64), (1, 3), (2, 1), (3, 40), (4, 2)] {
        for v in 0..versions {
            entries.push((seq, 100 - v, i64::try_from(seq * 10 + v).unwrap()));
        }
    }
    let text = |k: i64| {
        if k % 3 == 0 {
            Value::Null
        } else {
            Value::text(&"y".repeat(usize::try_from(k % 7).unwrap()))
        }
    };
    let mut keys = Column::empty(DataType::Int64);
    let mut texts = Column::empty(DataType::Text);
    for (_, _, k) in &entries {
        keys.push(&Value::Int64(*k));
        texts.push(&text(*k));
    }
    let columns = [keys, texts];
    let mut by_row = GroupBuilder::new(s.clone());
    let mut by_index = GroupBuilder::new(s);
    for (j, (seq, ts, k)) in entries.iter().enumerate() {
        let r = Row::new(vec![Value::Int64(*k), text(*k)]);
        by_row.push(*seq, Timestamp::new(*ts), Some(&r)).unwrap();
        by_index
            .push_columns(*seq, Timestamp::new(*ts), &columns, j, &[])
            .unwrap();
        assert_eq!(
            by_index.last_sequence_bytes(),
            by_row.last_sequence_bytes(),
            "entry {j}"
        );
        assert_eq!(by_index.estimate(), by_row.estimate(), "entry {j}");
    }
    assert!(by_row.last_sequence_bytes() > 0);
}

/// Finding R2-H3 (item A5): a cold 1 M-row table of `sel_col`'s schema, `pad` included, in
/// deep groups, held in the cache as checked chunks at encoded size: the chunks a lookup
/// reads (sequences, `id`, `f`) total ≤ 8 MiB (estimate ≈ 4.1 MB) and all chunks ≤ 48 MiB
/// (estimate ≈ 34 MB), both within the bench's 128 MiB cache.
#[test]
fn slow_cold_column_table_fits_the_cache_at_encoded_size() {
    let [_, (sel, sel_row)] = bench_schemas();
    let vfs = SimVfs::new(1);
    let o = RunOptions {
        group_entries: rizzdb_lsm::run::DEFAULT_GROUP_ENTRIES[1],
        group_bytes: rizzdb_lsm::run::DEFAULT_GROUP_BYTES[1],
        max_group_entries: MAX_GROUP_ENTRIES,
        ..RunOptions::default()
    };
    let n = 1_000_000u64;
    let entries: Vec<Entry> = (0..n).map(|i| (i, 5, Some(sel_row(i)))).collect();
    let run = write_with(&vfs, sel.clone(), &entries, o);
    drop(entries);
    let cache = Arc::new(rizzdb_lsm::BlockCache::new(
        128 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = open_with(&vfs, &run, sel.clone())
        .unwrap()
        .with_cache(cache.clone());
    let (mut lookup, mut all) = (0u64, 0u64);
    let groups = h.groups().unwrap();
    let meta = cache.stats().bytes;
    for (g, m) in groups.iter().enumerate() {
        let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps];
        if !m.clean {
            ids.push(ChunkId::Kinds);
        }
        ids.extend((0..m.slots).map(ChunkId::Slot));
        for c in ids {
            let charge = h.chunk(g, c).unwrap().charge();
            all += charge;
            if matches!(c, ChunkId::Sequences | ChunkId::Slot(0 | 3)) {
                lookup += charge;
            }
        }
    }
    println!(
        "{} groups: lookup chunks {lookup} bytes, all {all} bytes, group dir {meta} bytes",
        groups.len()
    );
    assert!(lookup <= 8 << 20, "lookup chunks {lookup}");
    assert!(all <= 48 << 20, "all chunks {all}");
    let s = cache.stats();
    assert_eq!(
        s.bytes,
        meta + all,
        "group directory and every chunk are resident"
    );
}

// ---------------------------------------------------------------------------------------------
// The chunk path's rules (review of A5, 1)

/// The rule a chunk read through the cache (`RunHandle::chunk`) reports for `bytes`, and the
/// one a fetch of `seq` at `at` (projected to `slots`) reports.
fn chunk_and_fetch_errors(
    vfs: &SimVfs,
    run: &RunRef,
    s: Arc<[ColumnSpec]>,
    bytes: Vec<u8>,
    (g, c): (usize, ChunkId),
    (seq, at, slots): (u64, u64, &[usize]),
) -> (String, String) {
    // An empty projection asks for the whole row (and its timestamp).
    let slots = (!slots.is_empty()).then_some(slots);
    let run = resealed(vfs, run, bytes);
    let open = || {
        Arc::new(
            open_with(vfs, &run, s.clone())
                .unwrap()
                .with_cache(Arc::new(rizzdb_lsm::BlockCache::new(
                    1 << 20,
                    rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
                ))),
        )
    };
    let h = open();
    let chunk = corrupt_reason(h.chunk(g, c));
    let h = open();
    let key = row_key(seq);
    let refs = [&key[..]];
    let mut out = vec![None];
    let fetch = corrupt_reason(h.get_sorted(
        &refs,
        &[key_hash(&key)],
        &[0],
        Timestamp::new(at),
        slots,
        &mut out,
    ));
    (chunk, fetch)
}

/// `bytes` with chunk `c` of group `g` (of `groups`) rewritten by `edit` on its body, its CRC
/// recomputed (same length).
fn edit_chunk(
    bytes: &mut [u8],
    groups: &[GroupMeta],
    (g, c): (usize, ChunkId),
    edit: impl FnOnce(&mut Vec<u8>),
) {
    let base = 32
        + groups[..g]
            .iter()
            .map(GroupMeta::encoded_len)
            .sum::<usize>();
    let r = groups[g].chunk_range(c);
    let range = base + r.start..base + r.end;
    let mut body = bytes[range.start..range.end - 4].to_vec();
    edit(&mut body);
    body.extend_from_slice(&rizzdb_log::crc32c(&body).to_le_bytes());
    rechunked(bytes, range, &body);
}

/// Review of A5 (1): every rule a chunk read checks, through the cache (`RunHandle::chunk`)
/// and through a fetch (`get_sorted`), each reason starting with its rule: G3; G4 within a
/// sequence, against the index's last timestamp and across a continuation; G5; and on a slot
/// G7 (a non-minimal base, and an overflowing one: G16's checked addition reports G7), G8 (an
/// unused dictionary entry), G9, G11, G12 and G13. G10 (RLE) is item A8's.
#[test]
#[allow(clippy::too_many_lines)]
fn chunk_reads_check_every_rule() {
    // Group 0: sequences 0..4 once (clean); group 1: sequence 4 with three versions.
    let mut entries = versions(0..4, 1);
    entries.extend(versions([4], 3));
    let vfs = SimVfs::new(1);
    let run = write(&vfs, &entries, options(4, 1 << 20, 64));
    let bytes = content(&vfs);
    let g = open(&vfs, &run).unwrap().groups().unwrap().to_vec();
    let check = |rule: &str, b: Vec<u8>, at: (usize, ChunkId), fetch: (u64, u64, &[usize])| {
        let (chunk, fetched) = chunk_and_fetch_errors(&vfs, &run, specs(), b, at, fetch);
        assert!(chunk.starts_with(rule), "{rule} (chunk): {chunk}");
        assert!(fetched.starts_with(rule), "{rule} (fetch): {fetched}");
    };
    // G3: group 1's sequences [4, 4, 4] (base 4, width 0) → [5, 5, 5]: the ends differ.
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (1, ChunkId::Sequences), |body| {
        body[1..9].copy_from_slice(&le(5));
    });
    check("G3", b, (1, ChunkId::Sequences), (4, 2_000, &[0]));
    // G4 within a sequence: group 1's timestamps [1000, 999, 998] → [1000, 1000, 998].
    let mut b = bytes.clone();
    let mut chunk = Vec::new();
    PackedU64::encode(&[1_000, 1_000, 998], &mut chunk);
    edit_chunk(&mut b, &g, (1, ChunkId::Timestamps), |body| {
        *body = chunk[..chunk.len() - 4].to_vec();
    });
    check("G4", b, (1, ChunkId::Timestamps), (4, 999, &[0]));
    // G5: group 1's kinds [1, 1, 1] → [1, 0, 1].
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (1, ChunkId::Kinds), |body| body[0] = 0b101);
    check("G5", b, (1, ChunkId::Kinds), (4, 999, &[0]));
    // Slot 0 (FOR) of group 0: a base one below the minimum (G7, full check only).
    let mut b = bytes.clone();
    // The values 0, 10, 20, 30 kept: base − 1 with deltas 1, 11, 21, 31 at width 5.
    edit_chunk(&mut b, &g, (0, ChunkId::Slot(0)), |body| {
        let base = u64::from_le_bytes(body[2..10].try_into().unwrap());
        assert_eq!(body[10], 5);
        body.truncate(2);
        body.extend_from_slice(&le(base - 1));
        body.push(5);
        rizzdb_lsm::colblock::pack([1u64, 11, 21, 31], 5, body);
    });
    check("G7", b.clone(), (0, ChunkId::Slot(0)), (1, 2_000, &[0]));
    // ... while a scan's structural read accepts it.
    let h = open(&vfs, &resealed(&vfs, &run, b)).unwrap();
    assert!(h.chunk_for_scan(0, ChunkId::Slot(0)).is_ok());
    // An overflowing base (G16: checked addition, reported as G7).
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (0, ChunkId::Slot(0)), |body| {
        body[2..10].copy_from_slice(&le(u64::MAX - 3));
    });
    check("G7", b, (0, ChunkId::Slot(0)), (1, 2_000, &[0]));
    // Slot 1 (PLAIN Text, nullable) of group 0: a nulls byte 2 (G11), a first offset 1 (G9),
    // invalid UTF-8 (G12).
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (0, ChunkId::Slot(1)), |body| body[1] = 2);
    check("G11", b, (0, ChunkId::Slot(1)), (1, 2_000, &[1]));
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (0, ChunkId::Slot(1)), |body| body[2] = 1);
    check("G9", b, (0, ChunkId::Slot(1)), (1, 2_000, &[1]));
    let mut b = bytes.clone();
    edit_chunk(&mut b, &g, (0, ChunkId::Slot(1)), |body| {
        let n = body.len();
        body[n - 1] = 0xFF;
    });
    check("G12", b, (0, ChunkId::Slot(1)), (1, 2_000, &[1]));
    // G13: group 0's Int64 zone minimum 0 → -1 in the directory (not tight).
    let mut b = bytes.clone();
    let zone_min = dir_range(&b).start + 4 + 37 + 2 + 4 * 5 + 5;
    b[zone_min..zone_min + 8].copy_from_slice(&(-1i64).to_le_bytes());
    check("G13", b, (0, ChunkId::Slot(0)), (1, 2_000, &[0]));

    // G4 against the index: one group of (0, ts 5), (1, ts 9) → timestamps [9, 5]: the
    // extremes stand, the last differs from the index entry's.
    let vfs = SimVfs::new(1);
    let two: Vec<Entry> = vec![(0, 5, Some(row(0))), (1, 9, Some(row(1)))];
    let run2 = write(&vfs, &two, options(4, 1 << 20, 64));
    let mut b = content(&vfs);
    let g2 = open(&vfs, &run2).unwrap().groups().unwrap().to_vec();
    let mut chunk = Vec::new();
    PackedU64::encode(&[9, 5], &mut chunk);
    edit_chunk(&mut b, &g2, (0, ChunkId::Timestamps), |body| {
        *body = chunk[..chunk.len() - 4].to_vec();
    });
    let (c, f) = chunk_and_fetch_errors(
        &vfs,
        &run2,
        specs(),
        b,
        (0, ChunkId::Timestamps),
        (1, 10, &[]),
    );
    assert!(c.starts_with("G4") && c.contains("index"), "{c}");
    assert!(f.starts_with("G4") && f.contains("index"), "{f}");

    // G4 across a continuation: sequence 1's 20 versions continue at 16; group 1's timestamps
    // [84, 83, 82, 81] (base 81) → [85, 84, 83, 82] (base 82), its first equal to group 0's
    // last, with the directory's extremes moved along.
    let vfs = SimVfs::new(1);
    let hot: Vec<Entry> = (0..20u64)
        .map(|v| (1, 100 - v, Some(row(i64::try_from(v).unwrap()))))
        .collect();
    let run3 = write(&vfs, &hot, options(16, 1 << 20, 16));
    let mut b = content(&vfs);
    let g3 = open(&vfs, &run3).unwrap().groups().unwrap().to_vec();
    assert!(g3[1].continues && g3[1].min_ts.get() == 81);
    edit_chunk(&mut b, &g3, (1, ChunkId::Timestamps), |body| {
        body[1..9].copy_from_slice(&le(82));
    });
    let mut e = Vec::new();
    g3[0].encode(&mut e);
    let min_ts = dir_range(&b).start + 4 + e.len() + 8 + 12 + 1;
    b[min_ts..min_ts + 8].copy_from_slice(&le(82));
    b[min_ts + 8..min_ts + 16].copy_from_slice(&le(85));
    let (c, f) = chunk_and_fetch_errors(
        &vfs,
        &run3,
        specs(),
        b,
        (1, ChunkId::Timestamps),
        (1, 83, &[0]),
    );
    assert!(c.starts_with("G4") && c.contains("continuation"), "{c}");
    assert!(f.starts_with("G4") && f.contains("continuation"), "{f}");

    // G8: a DICT slot with an unused entry (eight values of two, every code set to 0).
    let vfs = SimVfs::new(1);
    let s: Arc<[ColumnSpec]> = vec![spec(DataType::Int64, false)].into();
    let r = |n: i64| Some(Row::new(vec![Value::Int64(n)]));
    let dict: Vec<Entry> = (0..8u64)
        .map(|i| (i, 5, r(if i % 2 == 0 { 0 } else { 1_000_000_000 })))
        .collect();
    let o = RunOptions {
        format: BlockFormat::Columns(s.clone()),
        group_entries: 16,
        group_bytes: 1 << 20,
        max_group_entries: 16,
        ..RunOptions::default()
    };
    let run4 = write_with(&vfs, s.clone(), &dict, o);
    let mut b = content(&vfs);
    let h = open_with(&vfs, &run4, s.clone()).unwrap();
    assert_eq!(
        h.read_raw(0).unwrap().slot(0, s[0]).unwrap().encoding(),
        Encoding::Dict
    );
    let g4 = h.groups().unwrap().to_vec();
    drop(h);
    edit_chunk(&mut b, &g4, (0, ChunkId::Slot(0)), |body| {
        let n = body.len();
        body[n - 1] = 0;
    });
    let (c, f) = chunk_and_fetch_errors(&vfs, &run4, s, b, (0, ChunkId::Slot(0)), (1, 9, &[0]));
    assert!(c.starts_with("G8"), "{c}");
    assert!(f.starts_with("G8"), "{f}");
}

// ---------------------------------------------------------------------------------------------
// Clusters of groups (docs/internals/storage-and-wal.md, amendment of 2026-12-04)

/// Sequences 0..40 once, 40..44 with three versions and a tombstone each, 44..80 once: clean
/// groups (no kinds chunk) next to groups with one.
fn cluster_entries() -> Vec<Entry> {
    let mut entries = versions(0..40, 1);
    for s in 40..44u64 {
        entries.extend(versions([s], 3));
        entries.push((s, 900, None));
    }
    entries.extend(versions(44..80, 1));
    entries
}

fn chunk_ids(m: &GroupMeta) -> Vec<ChunkId> {
    let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps, ChunkId::Kinds];
    ids.extend((0..m.slots).map(ChunkId::Slot));
    ids.retain(|c| !m.chunk_range(*c).is_empty());
    ids
}

/// The clusters of a directory: each one's groups.
fn clusters(groups: &[GroupMeta]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    for (g, m) in groups.iter().enumerate() {
        match out.last_mut() {
            Some(last) if m.clustered => last.push(g),
            _ => out.push(vec![g]),
        }
    }
    out
}

/// A run of several clusters holds the bytes of the same run written group by group, each
/// chunk where the layout says: after the cluster's chunks of the columns before it and its
/// own column's chunks of the groups before. Cursors, chunk reads and fetches return the same.
#[test]
fn clusters_hold_the_same_chunks_column_by_column() {
    let entries = cluster_entries();
    let plain_vfs = SimVfs::new(1);
    let plain_run = write(&plain_vfs, &entries, options(4, 1 << 20, 64));
    let plain = Arc::new(open(&plain_vfs, &plain_run).unwrap());
    let plain_bytes = content(&plain_vfs);
    assert!(plain.groups().unwrap().iter().all(|m| !m.clustered));

    let vfs = SimVfs::new(1);
    let bound = 400;
    let o = RunOptions {
        cluster_bytes: bound,
        ..options(4, 1 << 20, 64)
    };
    let run = write(&vfs, &entries, o);
    let h = Arc::new(open(&vfs, &run).unwrap());
    let bytes = content(&vfs);
    assert_eq!(bytes.len(), plain_bytes.len());
    assert_eq!(run.file.len, plain_run.file.len);

    // The same directory but for the flag; group 0 starts a cluster.
    let unflagged: Vec<GroupMeta> = h
        .groups()
        .unwrap()
        .iter()
        .map(|m| GroupMeta {
            clustered: false,
            ..m.clone()
        })
        .collect();
    let plain_groups = plain.groups().unwrap();
    assert_eq!(unflagged.as_slice(), plain_groups.as_slice());
    let h_groups = h.groups().unwrap();
    assert!(!h_groups[0].clustered);

    // Several clusters of several groups, none above the bound, some with a kinds chunk.
    let cl = clusters(&h_groups);
    assert!(cl.len() > 2, "{cl:?}");
    assert!(cl.iter().any(|c| c.len() > 2), "{cl:?}");
    for c in &cl {
        let len: usize = c.iter().map(|&g| h_groups[g].encoded_len()).sum();
        assert!(len <= bound || c.len() == 1, "cluster {c:?} of {len} bytes");
    }
    assert!(h_groups.iter().any(|m| m.clustered && !m.clean));

    // Each chunk's place and bytes.
    let mut base = 32u64;
    for c in &cl {
        let mut at = base;
        let chunks = c
            .iter()
            .map(|&g| h_groups[g].chunk_lens.len())
            .max()
            .unwrap();
        for i in 0..chunks {
            let id = match i {
                0 => ChunkId::Sequences,
                1 => ChunkId::Timestamps,
                2 => ChunkId::Kinds,
                s => ChunkId::Slot(u16::try_from(s - 3).unwrap()),
            };
            for &g in c {
                let m = &h_groups[g];
                let len = m.chunk_lens.get(i).map_or(0, |l| *l as usize);
                if len == 0 {
                    continue;
                }
                assert_eq!(h.chunk_offset(g, id), at, "group {g} chunk {id:?}");
                let there = plain.chunk_offset(g, id) as usize;
                assert_eq!(
                    bytes[at as usize..at as usize + len],
                    plain_bytes[there..there + len],
                    "group {g} chunk {id:?}"
                );
                at += len as u64;
            }
        }
        base = at;
    }
    // The data ends where the plain run's does (the index follows).
    let data_end: usize = 32
        + plain
            .groups()
            .unwrap()
            .iter()
            .map(GroupMeta::encoded_len)
            .sum::<usize>();
    assert_eq!(base as usize, data_end);

    // Reads: the cursor (groups read whole), each chunk, a fetch.
    assert_eq!(collect(&h), entries);
    assert_eq!(collect(&h), collect(&plain));
    for (g, m) in h.groups().unwrap().iter().enumerate() {
        for c in chunk_ids(m) {
            assert_eq!(
                h.chunk(g, c).unwrap().charge(),
                plain.chunk(g, c).unwrap().charge()
            );
        }
        assert_eq!(
            h.read_raw(g).unwrap().bytes()[..],
            plain.read_raw(g).unwrap().bytes()[..]
        );
    }
    let key = row_key(41);
    // A point read hints the slot chunks of its row in a group of a cluster (they lie apart);
    // in a group that lies in one piece it hints nothing.
    let hints = |p: &rizzdb_core::profile::QueryProfile| {
        p.counter(rizzdb_core::profile::Counter::FileHints)
    };
    let mut out = vec![None];
    let (r, profile) = rizzdb_core::profile::capture(|| {
        h.get_sorted(
            &[&key[..]],
            &[key_hash(&key)],
            &[0],
            Timestamp::new(999),
            None,
            &mut out,
        )
    });
    r.unwrap();
    assert_eq!(hints(&profile), 2, "the row's two slot chunks");
    let mut want = vec![None];
    let (r, profile) = rizzdb_core::profile::capture(|| {
        plain.get_sorted(
            &[&key[..]],
            &[key_hash(&key)],
            &[0],
            Timestamp::new(999),
            None,
            &mut want,
        )
    });
    r.unwrap();
    assert_eq!(hints(&profile), 0);
    assert!(out[0].is_some());
    assert_eq!(format!("{out:?}"), format!("{want:?}"));
}

/// The first group of a run joins no cluster (G2), and a flipped byte in a clustered chunk is
/// reported for its group.
#[test]
fn clusters_reject_a_flag_on_the_first_group_and_a_corrupt_chunk() {
    let entries = cluster_entries();
    let vfs = SimVfs::new(1);
    let o = RunOptions {
        cluster_bytes: 400,
        ..options(4, 1 << 20, 64)
    };
    let run = write(&vfs, &entries, o);
    let bytes = content(&vfs);
    let h = open(&vfs, &run).unwrap();
    let g = h
        .groups()
        .unwrap()
        .iter()
        .position(|m| m.clustered)
        .unwrap();
    let at = h.chunk_offset(g, ChunkId::Slot(0)) as usize;
    drop(h);

    // Group 0's flags byte: after the group count (4) and first_seq, entries, distinct, puts.
    let mut b = bytes.clone();
    let flags = dir_range(&b).start + 4 + 8 + 4 + 4 + 4;
    b[flags] |= 8;
    let r = resealed(&vfs, &run, b);
    let reason = corrupt_reason(open(&vfs, &r));
    assert!(
        reason.contains("G2: the first group joins a cluster"),
        "{reason}"
    );

    let mut b = bytes;
    b[at + 1] ^= 0x40;
    let r = resealed(&vfs, &run, b);
    let h = open(&vfs, &r).unwrap();
    let reason = corrupt_reason(h.chunk(g, ChunkId::Slot(0)));
    assert!(!reason.is_empty(), "the corrupt chunk was accepted");
    assert!(h.chunk(g.saturating_sub(1), ChunkId::Slot(0)).is_ok());
}

/// `RunHandle::chunks` probes the cache once per missed chunk (never double-counting misses)
/// and greedily coalesces adjacent missed chunks even when another requested chunk lies more
/// than `COALESCE_SPAN` bytes away.
#[test]
fn chunks_counts_each_miss_once_and_coalesces_adjacent_subsets() {
    use rizzdb_core::profile::{Counter, capture};

    let specs: Arc<[ColumnSpec]> = vec![
        spec(DataType::Int64, false),
        spec(DataType::Int64, false),
        spec(DataType::Text, false),
        spec(DataType::Int64, false),
    ]
    .into();
    // Make Slot(2) incompressible and larger than `COALESCE_SPAN` (64 KiB) so Slot(0) and
    // Slot(1) are adjacent while Slot(3) lies more than `COALESCE_SPAN` bytes past them.
    let mut entries = Vec::with_capacity(128);
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    for s in 0..128u64 {
        let mut text = String::with_capacity(800);
        for _ in 0..100 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let bytes = rng.to_le_bytes();
            for b in bytes {
                text.push((b'a' + (b % 26)) as char);
            }
        }
        entries.push((
            s,
            100,
            Some(Row::new(vec![
                Value::Int64(s as i64),
                Value::Int64((s * 3) as i64),
                Value::text(&text),
                Value::Int64((s * 7) as i64),
            ])),
        ));
    }
    let vfs = SimVfs::new(1);
    let o = RunOptions {
        format: BlockFormat::Columns(specs.clone()),
        group_entries: 128,
        group_bytes: 1 << 20,
        max_group_entries: 256,
        cluster_bytes: 0,
        ..RunOptions::default()
    };
    let run = write_with(&vfs, specs.clone(), &entries, o);
    let cache = Arc::new(rizzdb_lsm::BlockCache::new(
        4 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = open_with(&vfs, &run, specs).unwrap().with_cache(cache);
    assert_eq!(h.groups().unwrap().len(), 1);
    assert!(
        h.groups().unwrap()[0].chunk_range(ChunkId::Slot(2)).len() > rizzdb_lsm::run::COALESCE_SPAN,
        "Slot(2) must exceed COALESCE_SPAN to separate Slot(0..=1) from Slot(3)"
    );

    let want = [ChunkId::Slot(0), ChunkId::Slot(1), ChunkId::Slot(3)];
    let (chunks, cold) = capture(|| h.chunks(0, &want).unwrap());
    assert_eq!(chunks.len(), 3);
    assert_eq!(
        cold.counter(Counter::BlockCacheMisses),
        3,
        "each missed chunk must be counted once, not twice"
    );
    assert_eq!(cold.counter(Counter::BlockCacheHits), 0);
    assert_eq!(
        cold.counter(Counter::FileReads),
        2,
        "Slot(0)+Slot(1) must coalesce into 1 read while distant Slot(3) takes 1 read"
    );

    let (warm_chunks, warm) = capture(|| h.chunks(0, &want).unwrap());
    assert_eq!(warm_chunks.len(), 3);
    assert_eq!(warm.counter(Counter::FileReads), 0);
    assert_eq!(warm.counter(Counter::BlockCacheMisses), 0);
    assert_eq!(warm.counter(Counter::BlockCacheHits), 3);
}

/// Adjacent requested chunks that each exceed `COALESCE_SPAN` (64 KiB) still coalesce into one
/// read as long as their skipped gap is `<= COALESCE_SPAN` and combined span stays within
/// `COALESCE_MAX_SPAN` (512 KiB), while a chunk past an unwanted `> COALESCE_SPAN` gap stays split.
#[test]
fn chunks_coalesces_adjacent_large_chunks_past_gap_limit() {
    use rizzdb_core::profile::{Counter, capture};

    let specs: Arc<[ColumnSpec]> = vec![
        spec(DataType::Text, false),
        spec(DataType::Text, false),
        spec(DataType::Text, false),
        spec(DataType::Int64, false),
    ]
    .into();
    let mut entries = Vec::with_capacity(128);
    let mut rng = 0x517C_C1B7_2722_0A95u64;
    let mut rand_text = |len: usize| -> String {
        let mut s = String::with_capacity(len);
        while s.len() < len {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            for b in rng.to_le_bytes() {
                if s.len() < len {
                    s.push((b'a' + (b % 26)) as char);
                }
            }
        }
        s
    };
    for s in 0..128u64 {
        entries.push((
            s,
            100,
            Some(Row::new(vec![
                Value::text(&rand_text(700)),
                Value::text(&rand_text(700)),
                Value::text(&rand_text(700)),
                Value::Int64(s as i64),
            ])),
        ));
    }
    let vfs = SimVfs::new(1);
    let o = RunOptions {
        format: BlockFormat::Columns(specs.clone()),
        group_entries: 128,
        group_bytes: 2 << 20,
        max_group_entries: 256,
        cluster_bytes: 0,
        ..RunOptions::default()
    };
    let run = write_with(&vfs, specs.clone(), &entries, o);
    let cache = Arc::new(rizzdb_lsm::BlockCache::new(
        4 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = open_with(&vfs, &run, specs).unwrap().with_cache(cache);
    assert_eq!(h.groups().unwrap().len(), 1);
    let len0 = h.groups().unwrap()[0].chunk_range(ChunkId::Slot(0)).len();
    let len1 = h.groups().unwrap()[0].chunk_range(ChunkId::Slot(1)).len();
    let len2 = h.groups().unwrap()[0].chunk_range(ChunkId::Slot(2)).len();
    assert!(
        len0 > rizzdb_lsm::run::COALESCE_SPAN
            && len1 > rizzdb_lsm::run::COALESCE_SPAN
            && len2 > rizzdb_lsm::run::COALESCE_SPAN,
        "each large text slot must exceed COALESCE_SPAN ({len0}, {len1}, {len2})"
    );
    assert!(
        len0 + len1 <= rizzdb_lsm::run::COALESCE_MAX_SPAN,
        "adjacent requested slots must fit within COALESCE_MAX_SPAN"
    );

    // Slot(0) and Slot(1) are adjacent (gap = 0) and coalesce into 1 read despite > 64 KiB each;
    // Slot(3) lies across the unwanted > 64 KiB Slot(2) gap, so it stays a separate read.
    let want = [ChunkId::Slot(0), ChunkId::Slot(1), ChunkId::Slot(3)];
    let (chunks, cold) = capture(|| h.chunks(0, &want).unwrap());
    assert_eq!(chunks.len(), 3);
    assert_eq!(cold.counter(Counter::BlockCacheMisses), 3);
    assert_eq!(
        cold.counter(Counter::FileReads),
        2,
        "adjacent large Slot(0)+Slot(1) must coalesce into 1 read while distant Slot(3) takes 1 read"
    );
}

#[test]
fn push_encoded_group_matches_push_value_byte_for_byte() {
    let specs: Arc<[ColumnSpec]> =
        vec![spec(DataType::Int64, false), spec(DataType::Text, true)].into();
    let opts = RunOptions {
        format: BlockFormat::Columns(specs.clone()),
        group_entries: 64,
        group_bytes: 1 << 20,
        max_group_entries: 128,
        cluster_bytes: 4_096,
        ..RunOptions::default()
    };
    let rows: Vec<Row> = (0..200i64).map(row).collect();
    let ts = Timestamp::new(77);

    let vfs_a = SimVfs::new(1);
    let mut w_a = RunWriter::new(
        &vfs_a,
        FileId(1),
        Tree::Rows,
        TableId::new(1),
        2,
        opts.clone(),
    )
    .unwrap();
    for (seq, r) in rows.iter().enumerate() {
        let rk = rizzdb_lsm::key::row_key(seq as u64);
        w_a.push_value(&rk, ts, Some(&rizzdb_lsm::RunValue::Row(r.clone())))
            .unwrap();
    }
    let ref_a = w_a.finish().unwrap();

    let vfs_b = SimVfs::new(1);
    let mut w_b = RunWriter::new(
        &vfs_b,
        FileId(1),
        Tree::Rows,
        TableId::new(1),
        2,
        opts.clone(),
    )
    .unwrap();
    let bounds = opts.group_bounds();
    let mut gb = GroupBuilder::new(specs.clone());
    let mut g_bytes = 0u64;
    for (seq, r) in rows.iter().enumerate() {
        if gb.close_before(seq as u64, Some(r.values().len()), &bounds)
            != rizzdb_lsm::group::Close::No
        {
            let (bytes, meta) = gb.finish(false);
            w_b.push_encoded_group(bytes, meta, std::mem::take(&mut g_bytes))
                .unwrap();
        }
        gb.push(seq as u64, ts, Some(r)).unwrap();
        g_bytes += rizzdb_log::codec::row_len(r) as u64;
    }
    if !gb.is_empty() {
        let (bytes, meta) = gb.finish(false);
        w_b.push_encoded_group(bytes, meta, g_bytes).unwrap();
    }
    let ref_b = w_b.finish().unwrap();

    assert_eq!(ref_a, ref_b);
    let name = rizzdb_log::files::file_name(FileId(1), rizzdb_log::files::FileKind::Run);
    let f_a = vfs_a.open_read(&name).unwrap();
    let f_b = vfs_b.open_read(&name).unwrap();
    let bytes_a = f_a.read_at(0, f_a.len().unwrap() as usize).unwrap();
    let bytes_b = f_b.read_at(0, f_b.len().unwrap() as usize).unwrap();
    assert_eq!(
        bytes_a, bytes_b,
        "push_encoded_group must produce byte-identical run files"
    );
}

#[test]
fn single_sequence_splits_at_max_group_bytes_and_admits_single_oversized_row() {
    use rizzdb_lsm::group::MAX_GROUP_BYTES;

    let vfs = SimVfs::new(1);
    // Reject invalid max_group_bytes (< group_bytes or > MAX_GROUP_BYTES).
    for bad in [
        RunOptions {
            format: BlockFormat::Columns(specs()),
            group_bytes: 4_096,
            max_group_bytes: 2_048,
            ..RunOptions::default()
        },
        RunOptions {
            format: BlockFormat::Columns(specs()),
            group_bytes: 4_096,
            max_group_bytes: MAX_GROUP_BYTES + 1,
            ..RunOptions::default()
        },
    ] {
        match RunWriter::new(&vfs, FileId(99), Tree::Rows, TABLE, 2, bad) {
            Err(Error::Unsupported { message }) => assert!(message.contains("max_group_bytes")),
            other => panic!("expected Unsupported, got {:?}", other.map(|_| ())),
        }
    }

    // 1. Many large MVCC versions of one RowId (sequence 7) split across multiple continuation
    //    groups when `max_group_bytes` is reached, even with `max_group_entries = MAX_GROUP_ENTRIES`.
    let cap = 2_048usize;
    let opts = RunOptions {
        format: BlockFormat::Columns(specs()),
        group_entries: 1_024,
        group_bytes: 1_024,
        max_group_entries: MAX_GROUP_ENTRIES,
        max_group_bytes: cap,
        cluster_bytes: 0,
        ..RunOptions::default()
    };
    let mut entries: Vec<Entry> = (1..=10u64)
        .rev()
        .map(|ts| {
            let payload = format!("v{ts:02}-{}", "x".repeat(480));
            (
                7,
                ts,
                Some(Row::new(vec![
                    Value::Int64(ts as i64),
                    Value::text(&payload),
                ])),
            )
        })
        .collect();
    // 2. Also include a single oversized row on sequence 8 (> max_group_bytes, < MAX_GROUP_BYTES),
    //    followed by another version on sequence 8 so the oversized row sits in its own 1-entry
    //    group and continues cleanly.
    let huge = Row::new(vec![Value::Int64(80), Value::text(&"H".repeat(cap * 2))]);
    let small = Row::new(vec![Value::Int64(81), Value::text("tail")]);
    entries.push((8, 20, Some(huge)));
    entries.push((8, 19, Some(small)));

    let run = write(&vfs, &entries, opts);
    let h = Arc::new(open(&vfs, &run).unwrap());
    let dir = h.groups().unwrap();
    let seq7_groups: Vec<&GroupMeta> = dir.iter().filter(|g| g.first_seq == 7).collect();
    assert!(
        seq7_groups.len() >= 3,
        "expected sequence 7 to split across >= 3 groups, got {}",
        seq7_groups.len()
    );
    assert!(!seq7_groups.first().unwrap().continues);
    assert!(seq7_groups.first().unwrap().continued);
    for mid in &seq7_groups[1..seq7_groups.len() - 1] {
        assert!(mid.continues && mid.continued);
    }
    assert!(seq7_groups.last().unwrap().continues);
    assert!(!seq7_groups.last().unwrap().continued);
    for g in &seq7_groups {
        assert!(
            g.encoded_len() <= cap,
            "sequence 7 group encoded_len {} exceeded strict cap {}",
            g.encoded_len(),
            cap
        );
    }

    let seq8_groups: Vec<&GroupMeta> = dir.iter().filter(|g| g.first_seq == 8).collect();
    assert_eq!(
        seq8_groups.len(),
        2,
        "oversized row gets its own 1-entry group"
    );
    assert_eq!(seq8_groups[0].entries, 1);
    assert!(seq8_groups[0].continued && seq8_groups[1].continues);
    assert_eq!(collect(&h), entries);

    // 3. Sudden 0-to-64-bit FOR widening on timestamps and Int64 slots closes before finish() can
    // exceed `max_group_bytes`.
    use rizzdb_lsm::group::{Close, GroupBounds};
    let widen_bounds = GroupBounds {
        group_entries: 10_000,
        group_bytes: 2_048,
        max_group_entries: 10_000,
        max_group_bytes: 2_048,
    };
    let mut wb = GroupBuilder::new(specs());
    for seq in 0..180u64 {
        let r = Row::new(vec![Value::Int64(0), Value::text("x")]);
        let ts = Timestamp::new(10);
        let hint = wb.entry_bytes_hint(seq, ts, Some(&r));
        assert_eq!(
            wb.close_before_with_bytes(seq, Some(2), hint, &widen_bounds),
            Close::No,
            "entry {seq} at 0-bit timestamp/Int64 width fits"
        );
        wb.push(seq, ts, Some(&r)).unwrap();
    }
    // Pushing i64::MAX + u64::MAX timestamp would widen 181 entries from 0-bit to 64-bit FOR
    // (> 2_800 bytes > 2_048 cap): `close_before_with_bytes` must close first!
    let wide_row = Row::new(vec![Value::Int64(i64::MAX), Value::text("x")]);
    let wide_ts = Timestamp::new(u64::MAX - 1);
    let wide_hint = wb.entry_bytes_hint(180, wide_ts, Some(&wide_row));
    assert_eq!(
        wb.close_before_with_bytes(180, Some(2), wide_hint, &widen_bounds),
        Close::Boundary
    );
    let (closed_bytes, _) = wb.finish(false);
    assert!(closed_bytes.len() <= 2_048);

    // 4. G2 rejects directories whose chunk_lens exceed MAX_GROUP_BYTES or overflow usize/u32 sum.
    let over = u32::try_from(MAX_GROUP_BYTES / 2 + 16).unwrap();
    for lens in [vec![over, over, 0], vec![u32::MAX, u32::MAX, 0]] {
        let bad_meta = GroupMeta {
            first_seq: 1,
            last_seq: 2,
            entries: 2,
            distinct: 2,
            puts: 2,
            clean: true,
            continues: false,
            continued: false,
            clustered: false,
            min_ts: Timestamp::new(1),
            max_ts: Timestamp::new(1),
            slots: 0,
            chunk_lens: lens.into(),
            zones: Vec::new().into(),
        };
        let mut dir = Vec::new();
        bad_meta.encode(&mut dir);
        let mut block = Vec::new();
        encode_directory(&dir, 1, &mut block);
        let err = decode_directory(&block, &[], &[2], &[34], 2, 2)
            .unwrap_err()
            .to_string();
        assert!(err.contains("G2:"), "unexpected error: {err}");
    }
}

#[test]
fn group_directory_is_evictable_and_checks_crc_on_reload() {
    let entries: Vec<Entry> = (0..600u64).map(|i| (i, 10, Some(row(i as i64)))).collect();
    let vfs = SimVfs::new(91);
    let run = write(&vfs, &entries, options(32, 1 << 20, 64));
    let pinned = open(&vfs, &run).unwrap();
    let pinned_bytes = pinned.metadata_bytes();
    let expected_groups = pinned.group_count();
    assert!(
        expected_groups >= 10,
        "expected multi-group run, got {expected_groups}"
    );

    let cache = Arc::new(rizzdb_lsm::BlockCache::with_shards(
        1 << 20,
        1,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = pinned.with_cache(cache.clone());
    assert!(
        h.metadata_bytes() < pinned_bytes / 2,
        "cached column run should drop pinned group directory: pinned={pinned_bytes}, cached={}",
        h.metadata_bytes()
    );
    assert!(h.is_grouped());
    assert_eq!(h.group_count(), expected_groups);
    assert_eq!(
        cache.stats().meta_entries,
        0,
        "is_grouped/group_count do no I/O"
    );

    // First read loads filter, index, and group directory into BlockCache.
    let key = rizzdb_lsm::key::row_key(300);
    let v = h
        .get(&key, rizzdb_lsm::bloom::key_hash(&key), Timestamp::new(10))
        .unwrap();
    assert!(v.is_some());
    assert_eq!(
        cache.stats().meta_entries,
        3,
        "filter + index + group dir cached"
    );

    // Evict everything and verify reload returns exact same group directory and row value.
    cache.set_effective_capacity(0);
    cache.set_effective_capacity(1 << 20);
    assert_eq!(cache.stats().meta_entries, 0);
    assert_eq!(cache.used_bytes(), 0);
    assert_eq!(h.groups().unwrap().len(), expected_groups);
    assert_eq!(
        h.get(&key, rizzdb_lsm::bloom::key_hash(&key), Timestamp::new(10))
            .unwrap(),
        v
    );

    // Isolated cursor and uncached get_sorted_with_cache leave BlockCache untouched and hoist
    // Index + GroupDir once per run (O(G) reads, not O(G^2)).
    cache.set_effective_capacity(0);
    cache.set_effective_capacity(1 << 20);
    assert_eq!(cache.used_bytes(), 0);
    let h_arc = Arc::new(h);
    let ops_before_iso = vfs.ops();
    let mut iso = RunCursor::seek_isolated(h_arc.clone(), Seek::First).unwrap();
    let mut iso_count = 0usize;
    while iso.entry().is_some() {
        iso_count += 1;
        iso.advance().unwrap();
    }
    let iso_ops = vfs.ops() - ops_before_iso;
    assert_eq!(iso_count, entries.len());
    assert_eq!(
        cache.used_bytes(),
        0,
        "isolated format-2 cursor must not insert into BlockCache"
    );
    assert!(
        iso_ops <= (expected_groups as u64) * 2 + 4,
        "isolated format-2 cursor must hoist Index and GroupDir once (ops={iso_ops}, groups={expected_groups})"
    );
    let k0 = rizzdb_lsm::key::row_key(300);
    let keys_slice: [&[u8]; 1] = [&k0];
    let hashes = [rizzdb_lsm::bloom::key_hash(&k0)];
    let mut out = vec![None];
    h_arc
        .get_sorted_with_cache(
            &keys_slice,
            &hashes,
            &[0],
            Timestamp::new(10),
            None,
            false,
            &mut out,
        )
        .unwrap();
    assert!(out[0].is_some());
    assert_eq!(
        cache.used_bytes(),
        0,
        "uncached format-2 get_sorted_with_cache must not insert chunks or metadata"
    );

    // Corrupt 1 bit in the evicted group directory on disk and confirm reload rejects it.
    let raw = content(&vfs);
    let footer_at = raw.len() - 64;
    let props_off =
        u64::from_le_bytes(raw[footer_at + 28..footer_at + 36].try_into().unwrap()) as usize;
    let props_len =
        u32::from_le_bytes(raw[footer_at + 36..footer_at + 40].try_into().unwrap()) as usize;
    let dir_off = props_off + props_len;
    let name = file_name(run.file.id, FileKind::Run);
    assert!(vfs.corrupt_synced_bit(&name, dir_off + 2, 6));

    let err = h_arc.groups().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("directory CRC")),
        "expected directory CRC error on reload, got {err:?}"
    );
}
