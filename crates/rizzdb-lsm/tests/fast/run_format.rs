//! Run format and `RunRef` cross-check: random entry sets round-trip through the writer and the
//! reader (point reads, cursors from every position, properties); every truncation and every bit
//! flip is rejected with `StorageCorrupted` naming the check; the decoders are total; a `RunRef`
//! that disagrees with the run fails `open`.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use rizzdb_core::{Error, Row, TableId, Timestamp, Value};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::RunRef;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::{encode_owner_value, encode_row_value};
use rizzdb_lsm::{
    Block, BlockCache, Origin, RunCursor, RunHandle, RunOptions, RunProps, RunValue, RunWriter,
    Seek, Tree, key_hash,
};

const TABLE: TableId = TableId::new(7);
const IDX: Tree = Tree::Index(rizzdb_core::IndexId::ZERO);

/// A model entry: key, ts, value (`None`: tombstone), in entry order.
type Entry = (Vec<u8>, u64, Option<RunValue>);

fn encode(v: &RunValue) -> Vec<u8> {
    match v {
        RunValue::Row(r) => encode_row_value(r),
        RunValue::Owner(o) => encode_owner_value(*o).to_vec(),
    }
}

/// Sorts and dedups `(key, ts)`, newest first per key.
fn sorted(raw: Vec<(Vec<u8>, u64, Option<RunValue>)>) -> Vec<Entry> {
    let map: BTreeMap<(Vec<u8>, std::cmp::Reverse<u64>), Option<RunValue>> = raw
        .into_iter()
        .map(|(k, t, v)| ((k, std::cmp::Reverse(t)), v))
        .collect();
    map.into_iter().map(|((k, t), v)| (k, t.0, v)).collect()
}

fn write(vfs: &dyn Vfs, id: u64, tree: Tree, entries: &[Entry], block_bytes: usize) -> RunRef {
    let options = RunOptions {
        block_bytes,
        origin: Origin::Compaction,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(vfs, FileId(id), tree, TABLE, 3, options).unwrap();
    for (k, t, v) in entries {
        w.push(k, Timestamp::new(*t), v.as_ref().map(encode).as_deref())
            .unwrap();
    }
    assert_eq!(w.entries(), entries.len() as u64);
    w.finish().unwrap()
}

fn row(n: i64, s: &str) -> Row {
    Row::new(vec![Value::Int64(n), Value::text(s), Value::Null])
}

fn idx_key(prefix: &[u8], owner: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 8);
    out.extend_from_slice(prefix);
    out.extend_from_slice(&owner.to_be_bytes());
    out
}

fn key_entries() -> impl Strategy<Value = Vec<Entry>> {
    prop::collection::vec(
        (
            "[a-c]{0,3}".prop_map(String::into_bytes),
            0u64..8,
            1u64..20,
            prop::bool::weighted(0.75),
        )
            .prop_map(|(prefix, owner, ts, put)| {
                (
                    idx_key(&prefix, owner),
                    ts,
                    put.then_some(RunValue::Owner(owner)),
                )
            }),
        1..120,
    )
    .prop_map(sorted)
}

fn row_entries() -> impl Strategy<Value = Vec<Entry>> {
    prop::collection::vec(
        (
            (0u64..40).prop_map(|s| row_key(s).to_vec()),
            1u64..20,
            prop::option::weighted(
                0.75,
                (any::<i64>(), "[a-z]{0,40}").prop_map(|(n, s)| RunValue::Row(row(n, &s))),
            ),
        ),
        1..120,
    )
    .prop_map(sorted)
}

/// The model's newest entry of `key` at or below `at`.
fn model_get(entries: &[Entry], key: &[u8], at: u64) -> Option<(Timestamp, Option<RunValue>)> {
    entries
        .iter()
        .find(|(k, t, _)| k == key && *t <= at)
        .map(|(_, t, v)| (Timestamp::new(*t), v.clone()))
}

fn collect(mut c: RunCursor) -> Vec<Entry> {
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        out.push((e.key.to_vec(), e.ts.get(), e.value().cloned()));
        c.advance().unwrap();
    }
    out
}

fn expected_props(entries: &[Entry]) -> (u64, u64, u64, u64, u64) {
    let distinct = entries
        .iter()
        .map(|(k, _, _)| k)
        .collect::<std::collections::BTreeSet<_>>()
        .len() as u64;
    let tombstones = entries.iter().filter(|e| e.2.is_none()).count() as u64;
    let max_shadow = entries
        .windows(2)
        .filter(|w| w[0].0 == w[1].0)
        .map(|w| w[0].1)
        .max()
        .unwrap_or(0);
    let data: u64 = entries
        .iter()
        .filter_map(|e| e.2.as_ref())
        .map(|v| encode(v).len() as u64)
        .sum();
    (distinct, tombstones, max_shadow, data, entries.len() as u64)
}

fn check_round_trip(
    tree: Tree,
    entries: &[Entry],
    block_bytes: usize,
) -> Result<(), TestCaseError> {
    let vfs = SimVfs::new(1);
    let run = write(&vfs, 5, tree, entries, block_bytes);
    let h = Arc::new(RunHandle::open(&vfs, &run, tree, TABLE).unwrap());
    let (distinct, tombstones, max_shadow, data, n) = expected_props(entries);
    let p: &RunProps = h.props();
    prop_assert_eq!(
        (p.entries, p.distinct_keys, p.tombstones, p.shadowed),
        (n, distinct, tombstones, n - distinct)
    );
    prop_assert_eq!(p.max_shadow_ts.get(), max_shadow);
    prop_assert_eq!(p.data_bytes, data);
    prop_assert_eq!((p.schema_columns, p.origin), (3, Origin::Compaction));
    prop_assert_eq!(&*p.min_key, &entries[0].0[..]);
    prop_assert_eq!(&*p.max_key, &entries[entries.len() - 1].0[..]);
    prop_assert_eq!(p.min_ts.get(), entries.iter().map(|e| e.1).min().unwrap());
    prop_assert_eq!(p.max_ts.get(), entries.iter().map(|e| e.1).max().unwrap());
    if block_bytes <= 64 && n > 4 {
        prop_assert!(h.block_count() > 1, "small blocks split the run");
    }
    // Point reads of every key (present or not) at every snapshot.
    let mut keys: Vec<Vec<u8>> = entries.iter().map(|e| e.0.clone()).collect();
    keys.extend([
        b"".to_vec(),
        b"zz".to_vec(),
        row_key(41).to_vec(),
        b"b".to_vec(),
    ]);
    for k in &keys {
        let hash = key_hash(tree.filter_key(k));
        for at in 0..=21 {
            prop_assert_eq!(
                h.get(k, hash, Timestamp::new(at)).unwrap(),
                model_get(entries, k, at),
                "key {:?} at {}",
                k,
                at
            );
        }
    }
    // Cursors from every position.
    prop_assert_eq!(
        collect(RunCursor::seek(h.clone(), Seek::First).unwrap()),
        entries.to_vec()
    );
    for (j, (k, t, _)) in entries.iter().enumerate() {
        let c = RunCursor::seek(h.clone(), Seek::At(k, Timestamp::new(*t))).unwrap();
        prop_assert_eq!(collect(c), entries[j..].to_vec());
    }
    for k in &keys {
        for at in [0u64, 5, 10, 25] {
            let from = entries
                .iter()
                .position(|(ek, et, _)| {
                    (ek.as_slice(), std::cmp::Reverse(*et)) >= (k.as_slice(), std::cmp::Reverse(at))
                })
                .unwrap_or(entries.len());
            let c = RunCursor::seek(h.clone(), Seek::At(k, Timestamp::new(at))).unwrap();
            prop_assert_eq!(collect(c), entries[from..].to_vec());
        }
        let from = entries
            .iter()
            .position(|(ek, _, _)| ek > k)
            .unwrap_or(entries.len());
        let c = RunCursor::seek(h.clone(), Seek::AfterKey(k)).unwrap();
        prop_assert_eq!(collect(c), entries[from..].to_vec());
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..rizzdb_seed::proptest_config() })]

    /// Index-tree runs round-trip: properties, point reads, cursors.
    #[test]
    fn slow_key_runs_round_trip(entries in key_entries(), block_bytes in prop_oneof![Just(1usize), 16usize..200, Just(4096usize)]) {
        check_round_trip(IDX, &entries, block_bytes)?;
    }

}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..rizzdb_seed::proptest_config() })]

    /// Row-tree runs round-trip, rows decoded once per block.
    #[test]
    fn slow_row_runs_round_trip(entries in row_entries(), block_bytes in prop_oneof![Just(1usize), 16usize..400, Just(4096usize)]) {
        check_round_trip(Tree::Rows, &entries, block_bytes)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..rizzdb_seed::proptest_config() })]

    /// `Block::decode` and `RunProps::decode` are total on random bytes, and on random bodies
    /// with a valid CRC and count.
    #[test]
    fn decoders_are_total(bytes in prop::collection::vec(any::<u8>(), 0..300), count in 0u32..40) {
        let _ = Block::decode(&bytes, Tree::Rows);
        let _ = Block::decode(&bytes, IDX);
        let _ = RunProps::decode(&bytes);
        let mut b = bytes.clone();
        b.extend_from_slice(&count.to_le_bytes());
        let crc = rizzdb_log::crc32c(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        let _ = Block::decode(&b, Tree::Rows);
        let _ = Block::decode(&b, IDX);
    }

    /// A run whose block or meta region was changed and whose CRCs (block, meta, footer) were
    /// recomputed, with the manifest's `footer_crc` updated, never panics: open and a full
    /// scan return `Ok` or `StorageCorrupted`.
    #[test]
    fn semantic_decoders_are_total(
        entries in key_entries(),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
    ) {
        let vfs = SimVfs::new(1);
        let run = write(&vfs, 5, IDX, &entries, 48);
        let data = content(&vfs);
        let len = data.len();
        let mut d = data.clone();
        let i = at.index(len - 64);
        d[i] = byte;
        let (data_end, meta_end) = (u64_at(&d, len - 64) as usize, len - 64);
        if i < data_end {
            // Recompute the CRC of the block holding byte `i`.
            let h = RunHandle::open(&vfs, &run, IDX, TABLE).unwrap();
            let mut off = 32;
            for b in 0..h.block_count() {
                let blen = block_len(&h, b);
                if (off..off + blen).contains(&i) {
                    let crc = rizzdb_log::crc32c(&d[off..off + blen - 4]);
                    d[off + blen - 4..off + blen].copy_from_slice(&crc.to_le_bytes());
                }
                off += blen;
            }
        } else {
            let crc = rizzdb_log::crc32c(&d[data_end..meta_end]);
            d[len - 24..len - 20].copy_from_slice(&crc.to_le_bytes());
        }
        let fcrc = rizzdb_log::crc32c(&d[len - 64..len - 4]);
        d[len - 4..].copy_from_slice(&fcrc.to_le_bytes());
        let mut run = run;
        run.file.footer_crc = fcrc;
        let vfs = with_content(&d);
        match RunHandle::open(&vfs, &run, IDX, TABLE) {
            Ok(h) => {
                let h = Arc::new(h);
                if let Err(e) = scan(&h) {
                    prop_assert!(matches!(e, Error::StorageCorrupted { .. }), "{:?}", e);
                }
            }
            Err(e) => prop_assert!(matches!(e, Error::StorageCorrupted { .. }), "{:?}", e),
        }
    }
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Length of block `b` on disk: the distance to the next block (or the index).
fn block_len(h: &RunHandle, b: usize) -> usize {
    // Blocks are contiguous from the header; reading each one tells its length.
    let mut off = 24usize;
    for i in 0..=b {
        let len = h.read_block(i).unwrap().encoded_len();
        if i == b {
            return len;
        }
        off += len;
    }
    unreachable!("{off}")
}

/// The bytes of run 5.
fn content(vfs: &SimVfs) -> Vec<u8> {
    vfs.open(&file_name(FileId(5), FileKind::Run))
        .unwrap()
        .read_all()
        .unwrap()
}

/// A file system holding only run 5 with `data`.
fn with_content(data: &[u8]) -> SimVfs {
    let vfs = SimVfs::new(2);
    let mut f = vfs.create(&file_name(FileId(5), FileKind::Run)).unwrap();
    f.append(data).unwrap();
    vfs
}

/// Reads every entry.
fn scan(h: &Arc<RunHandle>) -> rizzdb_core::Result<usize> {
    let mut c = RunCursor::seek(h.clone(), Seek::First)?;
    let mut n = 0;
    while c.entry().is_some() {
        n += 1;
        c.advance()?;
    }
    Ok(n)
}

fn fixture() -> (Vec<Entry>, Vec<u8>, RunRef) {
    let raw = (0..40u64)
        .flat_map(|k| {
            (1..=(k % 3 + 1)).map(move |t| {
                let v = (t + k) % 4 != 0;
                (
                    idx_key(format!("key{k:02}").as_bytes(), k),
                    t * 3,
                    v.then_some(RunValue::Owner(k)),
                )
            })
        })
        .collect();
    let entries = sorted(raw);
    let vfs = SimVfs::new(1);
    let run = write(&vfs, 5, IDX, &entries, 200);
    let data = content(&vfs);
    (entries, data, run)
}

fn reason(e: &Error) -> String {
    match e {
        Error::StorageCorrupted { reason, .. } => reason.clone(),
        e => panic!("not StorageCorrupted: {e:?}"),
    }
}

/// Every truncation fails `open`, whether the manifest's length is the original one (length
/// check) or the truncated one (footer checks).
#[test]
fn every_truncation_is_rejected() {
    let (_, data, run) = fixture();
    for cut in 0..data.len() {
        let vfs = with_content(&data[..cut]);
        let e = RunHandle::open(&vfs, &run, IDX, TABLE).unwrap_err();
        assert!(reason(&e).starts_with("length"), "cut {cut}: {e:?}");
        let mut short = run.clone();
        short.file.len = cut as u64;
        let e = RunHandle::open(&vfs, &short, IDX, TABLE).unwrap_err();
        assert!(!reason(&e).is_empty(), "cut {cut}");
    }
}

/// Every single bit flip anywhere in the file is caught: by `open` (header, footer, meta
/// region) or by reading the flipped block (its CRC), always as `StorageCorrupted` naming the
/// check; the flipped block's offset is the error's.
#[test]
fn slow_every_bit_flip_is_rejected() {
    let (entries, data, run) = fixture();
    let h = RunHandle::open(&with_content(&data), &run, IDX, TABLE).unwrap();
    assert!(h.block_count() >= 4, "{} blocks", h.block_count());
    drop(h);
    let data_end = u64_at(&data, data.len() - 64) as usize;
    for i in 0..data.len() {
        for bit in 0..8 {
            let mut d = data.clone();
            d[i] ^= 1 << bit;
            let vfs = with_content(&d);
            let e = match RunHandle::open(&vfs, &run, IDX, TABLE) {
                Err(e) => {
                    assert!(
                        i < 32 || i >= data_end,
                        "byte {i}: a block flip caught at open"
                    );
                    e
                }
                Ok(h) => {
                    assert!(
                        (32..data_end).contains(&i),
                        "byte {i} bit {bit} not caught at open"
                    );
                    let e = scan(&Arc::new(h)).unwrap_err();
                    let Error::StorageCorrupted { offset, .. } = &e else {
                        panic!("{e:?}")
                    };
                    assert!(*offset as usize <= i, "byte {i} reported at {offset}");
                    e
                }
            };
            assert!(!reason(&e).is_empty());
        }
    }
    // The unmodified file still reads.
    let h = Arc::new(RunHandle::open(&with_content(&data), &run, IDX, TABLE).unwrap());
    assert_eq!(scan(&h).unwrap(), entries.len());
}

/// Fast push-gate CRC coverage: targeted single-bit flips in a data block's CRC trailer,
/// data block payload, meta region, and footer `meta_crc` (with valid footer CRC) must all
/// fail with `StorageCorrupted` naming the exact CRC check, for both key and row runs.
#[test]
fn block_and_meta_crc_bit_flips_are_rejected() {
    let (_, key_data, key_run) = fixture();
    let row_entries = sorted(
        (0..24u64)
            .map(|k| {
                (
                    row_key(k).to_vec(),
                    (k % 5) + 1,
                    Some(RunValue::Row(row(k as i64, &format!("payload-{k:02}")))),
                )
            })
            .collect(),
    );
    let row_vfs = SimVfs::new(11);
    let row_run = write(&row_vfs, 5, Tree::Rows, &row_entries, 128);
    let row_data = content(&row_vfs);

    for (tree, data, run) in [(IDX, key_data, key_run), (Tree::Rows, row_data, row_run)] {
        let h = RunHandle::open(&with_content(&data), &run, tree, TABLE).unwrap();
        let b0_len = block_len(&h, 0);
        drop(h);

        let footer_at = data.len() - 64;
        let index_offset = u64_at(&data, footer_at) as usize;
        assert!(index_offset >= 32 + b0_len);

        // 1. Flip a bit in block 0's 4-byte CRC trailer only (block payload stays valid).
        let mut bad_block_crc = data.clone();
        bad_block_crc[32 + b0_len - 1] ^= 0x01;
        let h = RunHandle::open(&with_content(&bad_block_crc), &run, tree, TABLE).unwrap();
        let e = h.read_block(0).unwrap_err();
        assert!(
            reason(&e).contains("block CRC"),
            "{tree:?} block CRC trailer flip: {e:?}"
        );

        // 2. Flip a bit inside block 0's payload.
        let mut bad_block_body = data.clone();
        bad_block_body[32] ^= 0x80;
        let h = RunHandle::open(&with_content(&bad_block_body), &run, tree, TABLE).unwrap();
        let e = h.read_block(0).unwrap_err();
        assert!(
            reason(&e).contains("block CRC"),
            "{tree:?} block payload flip: {e:?}"
        );

        // 3. Flip a bit in the meta region (footer CRC stays untouched and valid).
        let mut bad_meta = data.clone();
        bad_meta[index_offset] ^= 0x04;
        let e = RunHandle::open(&with_content(&bad_meta), &run, tree, TABLE).unwrap_err();
        assert!(
            reason(&e).contains("meta CRC"),
            "{tree:?} meta region flip: {e:?}"
        );

        // 4. Flip a bit in footer `meta_crc` and re-sign `footer_crc` so the meta region itself
        // remains completely decodable and only the `meta_crc` verification can reject open.
        let mut bad_meta_crc = data.clone();
        bad_meta_crc[footer_at + 40] ^= 0x01;
        let new_footer_crc = rizzdb_log::crc32c(&bad_meta_crc[footer_at..footer_at + 60]);
        bad_meta_crc[footer_at + 60..footer_at + 64].copy_from_slice(&new_footer_crc.to_le_bytes());
        let mut run_resigned = run.clone();
        run_resigned.file.footer_crc = new_footer_crc;
        let e =
            RunHandle::open(&with_content(&bad_meta_crc), &run_resigned, tree, TABLE).unwrap_err();
        assert!(
            reason(&e).contains("meta CRC"),
            "{tree:?} footer meta_crc flip: {e:?}"
        );
    }
}

/// A manifest whose `RunRef` disagrees with the run's properties (or names another tree or
/// table) fails `open`, naming the field.
#[test]
fn run_ref_cross_check() {
    let (_, data, run) = fixture();
    let vfs = with_content(&data);
    assert!(RunHandle::open(&vfs, &run, IDX, TABLE).is_ok());
    type Change = Box<dyn Fn(&mut RunRef)>;
    let changes: Vec<(&str, Change)> = vec![
        ("entries", Box::new(|r| r.entries += 1)),
        ("data_bytes", Box::new(|r| r.data_bytes -= 1)),
        ("min_ts", Box::new(|r| r.min_ts = Timestamp::new(1))),
        ("max_ts", Box::new(|r| r.max_ts = r.max_ts.next())),
        ("min_key", Box::new(|r| r.min_key = b"key".to_vec().into())),
        (
            "max_key",
            Box::new(|r| r.max_key = b"key99".to_vec().into()),
        ),
        ("footer CRC", Box::new(|r| r.file.footer_crc ^= 1)),
        ("length", Box::new(|r| r.file.len += 1)),
    ];
    for (field, change) in changes {
        let mut bad = run.clone();
        change(&mut bad);
        let e = RunHandle::open(&vfs, &bad, IDX, TABLE).unwrap_err();
        assert!(reason(&e).contains(field), "{field}: {e:?}");
    }
    let e = RunHandle::open(&vfs, &run, Tree::Rows, TABLE).unwrap_err();
    assert!(reason(&e).contains("tree"), "{e:?}");
    let e = RunHandle::open(&vfs, &run, IDX, TableId::new(8)).unwrap_err();
    assert!(reason(&e).contains("table"), "{e:?}");
    let mut other = run.clone();
    other.file.id = FileId(6);
    assert!(matches!(
        RunHandle::open(&vfs, &other, IDX, TABLE),
        Err(Error::Io {
            op: "open_read",
            ..
        })
    ));
}

/// Rewrites the meta region of `data` with `edit` applied to the filter bytes and the
/// properties, recomputing the meta CRC, the footer and its CRC: a CRC-valid run, with the
/// `RunRef` the manifest would name.
fn recraft(
    data: &[u8],
    run: &RunRef,
    edit: impl FnOnce(&mut Vec<u8>, &mut RunProps),
) -> (Vec<u8>, RunRef) {
    let f = data.len() - 64;
    let u32_at = |at: usize| u32::from_le_bytes(data[f + at..f + at + 4].try_into().unwrap());
    let index_offset = u64_at(data, f) as usize;
    let index_len = u32_at(8) as usize;
    let filter_len = u32_at(20) as usize;
    let props_len = u32_at(36) as usize;
    let filter_offset = index_offset + index_len;
    let props_offset = filter_offset + filter_len;
    let mut filter = data[filter_offset..props_offset].to_vec();
    let mut props = RunProps::decode(&data[props_offset..props_offset + props_len]).unwrap();
    edit(&mut filter, &mut props);
    let mut out = data[..filter_offset].to_vec();
    out.extend_from_slice(&filter);
    let props_offset = out.len();
    props.encode_into(&mut out);
    let mut footer = data[f..].to_vec();
    footer[12..20].copy_from_slice(&(filter_offset as u64).to_le_bytes());
    footer[20..24].copy_from_slice(&(filter.len() as u32).to_le_bytes());
    footer[28..36].copy_from_slice(&(props_offset as u64).to_le_bytes());
    footer[36..40].copy_from_slice(&((out.len() - props_offset) as u32).to_le_bytes());
    let meta_crc = rizzdb_log::crc32c(&out[index_offset..]);
    footer[40..44].copy_from_slice(&meta_crc.to_le_bytes());
    let footer_crc = rizzdb_log::crc32c(&footer[..60]);
    footer[60..64].copy_from_slice(&footer_crc.to_le_bytes());
    out.extend_from_slice(&footer);
    let mut run = run.clone();
    run.file.len = out.len() as u64;
    run.file.footer_crc = footer_crc;
    run.entries = props.entries;
    run.min_key = props.min_key.clone();
    run.max_key = props.max_key.clone();
    (out, run)
}

/// Review of 13b items 2–3: CRC-valid runs whose skipping properties disagree with their data
/// fail as `StorageCorrupted`: a `min_key` below block 0's first key (when block 0 is read), a
/// filter with fewer bits than distinct keys and an entry count outside what the blocks can
/// hold (at open), and (debug builds) an entry count the blocks do not sum to (at the end of a
/// full scan).
#[test]
fn properties_are_tied_to_the_data() {
    let (entries, data, run) = fixture();
    // The recrafted original opens and scans.
    let (same, same_run) = recraft(&data, &run, |_, _| {});
    assert_eq!(same, data);
    let h = Arc::new(RunHandle::open(&with_content(&same), &same_run, IDX, TABLE).unwrap());
    assert_eq!(scan(&h).unwrap(), entries.len());
    let blocks = h.block_count() as u64;
    drop(h);

    let (d, r) = recraft(&data, &run, |_, p| p.min_key = b"key".to_vec().into());
    let h = RunHandle::open(&with_content(&d), &r, IDX, TABLE).unwrap();
    let e = h.read_block(0).unwrap_err();
    assert!(reason(&e).contains("min_key"), "{e:?}");
    assert!(h.read_block(1).is_ok());

    // A 64-bit filter of all ones for 70 distinct keys.
    let (d, r) = recraft(&data, &run, |f, p| {
        *f = [1u8]
            .into_iter()
            .chain(64u64.to_le_bytes())
            .chain([0xff; 8])
            .collect();
        p.shadowed -= 70 - p.distinct_keys;
        p.distinct_keys = 70;
    });
    let e = RunHandle::open(&with_content(&d), &r, IDX, TABLE).unwrap_err();
    assert!(reason(&e).contains("filter of 64 bits"), "{e:?}");

    let (d, r) = recraft(&data, &run, |_, p| {
        p.entries += 1024 * blocks;
        p.shadowed += 1024 * blocks;
    });
    let e = RunHandle::open(&with_content(&d), &r, IDX, TABLE).unwrap_err();
    assert!(reason(&e).contains("properties entries"), "{e:?}");

    let (d, r) = recraft(&data, &run, |_, p| {
        p.entries += 1;
        p.shadowed += 1;
    });
    let h = Arc::new(RunHandle::open(&with_content(&d), &r, IDX, TABLE).unwrap());
    let scanned = scan(&h);
    if cfg!(debug_assertions) {
        let e = scanned.unwrap_err();
        assert!(reason(&e).contains("entries in the blocks"), "{e:?}");
    } else {
        assert_eq!(scanned.unwrap(), entries.len());
    }
}

/// The header carries the file envelope, the tree, the table and the index id; the footer
/// carries the id and magic; a handle calls its retire hook once, with its id, when it drops.
#[test]
fn layout_and_retire_hook() {
    let (_, data, run) = fixture();
    assert_eq!(&data[..8], b"RZRUN\0\0\x01");
    assert_eq!(u64_at(&data, 8), 5);
    assert_eq!(&data[16..24], &[3, 4, 0, 0, 7, 0, 0, 0]);
    assert_eq!(&data[24..28], &[0; 4], "index id 0");
    assert_ne!(&data[28..32], &[0; 4], "format 4 header CRC");
    let n = data.len();
    assert_eq!(&data[n - 8..n - 4], b"RZRF");
    assert_eq!(u64_at(&data, n - 16), 5);
    assert_eq!(run.file.len, n as u64);
    let retired = Arc::new(AtomicU64::new(0));
    let seen = retired.clone();
    let h = RunHandle::open(&with_content(&data), &run, IDX, TABLE)
        .unwrap()
        .on_drop(Arc::new(move |id: FileId| {
            seen.fetch_add(id.get() * 10 + 1, Ordering::Relaxed);
        }));
    assert!(h.metadata_bytes() > 0);
    assert_eq!(retired.load(Ordering::Relaxed), 0);
    drop(h);
    assert_eq!(retired.load(Ordering::Relaxed), 51);
}

/// A failed append poisons the writer: nothing is finished from unknown bytes.
#[test]
fn failed_append_poisons_the_writer() {
    let vfs = SimVfs::new(9);
    let mut w = RunWriter::new(
        &vfs,
        FileId(3),
        IDX,
        TABLE,
        1,
        RunOptions {
            block_bytes: 16,
            ..RunOptions::default()
        },
    )
    .unwrap();
    w.push(&idx_key(b"a", 0), Timestamp::new(2), None).unwrap();
    vfs.fail_writes(1.0);
    assert!(
        w.push(
            &idx_key(b"b", 7),
            Timestamp::new(2),
            Some(&7u64.to_le_bytes())
        )
        .is_err()
    );
    vfs.clear_faults();
    assert!(w.push(&idx_key(b"c", 0), Timestamp::new(2), None).is_err());
    assert!(w.finish().is_err());
}

/// Entries out of order are a caller bug.
#[test]
#[should_panic(expected = "ts desc) order")]
fn out_of_order_push_panics() {
    let vfs = SimVfs::new(9);
    let mut w = RunWriter::new(&vfs, FileId(3), IDX, TABLE, 1, RunOptions::default()).unwrap();
    let ka = idx_key(b"a", 0);
    w.push(&ka, Timestamp::new(2), None).unwrap();
    w.push(&ka, Timestamp::new(3), None).unwrap();
}

/// Reads go through an attached block cache (a repeated point read hits it; a cursor fills it
/// block by block) and a dropped handle evicts its blocks while a cursor's block stays usable.
#[test]
fn reads_use_the_block_cache_and_drops_evict() {
    let (entries, data, run) = fixture();
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let vfs = with_content(&data);
    let h = Arc::new(
        RunHandle::open(&vfs, &run, IDX, TABLE)
            .unwrap()
            .with_cache(cache.clone()),
    );
    let (k, t, v) = &entries[10];
    let at = Timestamp::new(*t);
    let hash = key_hash(IDX.filter_key(k));
    assert_eq!(h.get(k, hash, at).unwrap(), Some((at, v.clone())));
    let ops = vfs.ops();
    assert_eq!(h.get(k, hash, at).unwrap(), Some((at, v.clone())));
    assert_eq!(vfs.ops(), ops, "the second read is served by the cache");
    let s = cache.stats();
    assert_eq!((s.hits, s.misses, s.blocks), (1, 1, 1));
    assert_eq!(scan(&h).unwrap(), entries.len());
    assert_eq!(cache.stats().blocks as usize, h.block_count());
    let c = RunCursor::seek(h.clone(), Seek::First).unwrap();
    drop(h);
    // The cursor still holds the handle: nothing is evicted yet.
    assert!(cache.stats().blocks > 0);
    assert_eq!(collect(c), entries);
    assert_eq!(
        cache.stats().blocks,
        0,
        "evicted when the last reference dropped"
    );
    assert_eq!(cache.used_bytes(), 0);
}

#[test]
fn isolated_cursor_and_uncached_get_sorted_bypass_block_cache_insert() {
    let (entries, data, run) = fixture();
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let vfs = with_content(&data);
    let h = Arc::new(
        RunHandle::open(&vfs, &run, IDX, TABLE)
            .unwrap()
            .with_cache(cache.clone()),
    );

    // 1. An isolated cursor (compaction / GC input) scans the entire entries-format run without
    //    inserting blocks into `BlockCache`.
    let c = RunCursor::seek_isolated(h.clone(), Seek::First).unwrap();
    assert_eq!(collect(c), entries);
    assert_eq!(cache.stats().blocks, 0);
    assert_eq!(cache.used_bytes(), 0);

    // 2. `get_sorted_with_cache(..., fill_cache = false)` reads cold blocks without caching them,
    //    and still serves warm hits from blocks already present in `BlockCache`.
    let keys: Vec<&[u8]> = vec![&entries[0].0, &entries[entries.len() - 1].0];
    let hashes: Vec<u64> = keys.iter().map(|k| key_hash(IDX.filter_key(k))).collect();
    let pending = [0usize, 1usize];
    let at = Timestamp::new(u64::MAX);
    let mut out = vec![None; 2];
    h.get_sorted_with_cache(&keys, &hashes, &pending, at, None, false, &mut out)
        .unwrap();
    assert!(out[0].is_some() && out[1].is_some());
    assert_eq!(cache.stats().blocks, 0);
    assert_eq!(cache.used_bytes(), 0);

    // Warm the first block, then verify uncached `get_sorted_with_cache` hits it without caching
    // the second block.
    let (k0, t0, _) = &entries[0];
    let _ = h
        .get(k0, key_hash(IDX.filter_key(k0)), Timestamp::new(*t0))
        .unwrap();
    assert_eq!(cache.stats().blocks, 1);
    let hits_before = cache.stats().hits;
    out.fill(None);
    h.get_sorted_with_cache(&keys, &hashes, &pending, at, None, false, &mut out)
        .unwrap();
    assert!(out[0].is_some() && out[1].is_some());
    assert_eq!(cache.stats().hits, hits_before + 1);
    assert_eq!(cache.stats().blocks, 1);
}

/// An index tree's run (ADR-0029): the header names the index (bytes 24–28), a run opened for
/// another tree, table or index is `StorageCorrupted`, the filter holds the tuple prefixes (a
/// prefix passes `may_contain_prefix`, a run's keys outside the prefix do not), and an entry
/// whose owner differs from its key's `RowId` suffix is corrupt at decode.
#[test]
fn index_tree_runs() {
    let index = rizzdb_core::IndexId::new(3);
    let tree = Tree::Index(index);
    let entry = |prefix: &[u8], seq: u64| {
        let mut k = prefix.to_vec();
        k.extend_from_slice(&seq.to_be_bytes());
        k
    };
    let write_with = |compression: rizzdb_lsm::run::BlockCompression,
                      owner_of: &dyn Fn(u64) -> u64| {
        let vfs = SimVfs::new(3);
        let opts = RunOptions {
            compression,
            ..RunOptions::default()
        };
        let mut w = RunWriter::new(&vfs, FileId(5), tree, TABLE, 1, opts).unwrap();
        for (p, seq) in [(&b"aa"[..], 1u64), (b"aa", 2), (b"ab", 3), (b"b", 4)] {
            w.push(
                &entry(p, seq),
                Timestamp::new(2),
                Some(&encode_owner_value(owner_of(seq))),
            )
            .unwrap();
        }
        (vfs, w.finish().unwrap())
    };
    let (vfs, run) = write_with(rizzdb_lsm::run::BlockCompression::Lz4, &|seq| seq);
    let data = vfs
        .open(&file_name(FileId(5), FileKind::Run))
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(data[16], 3, "tree tag 3");
    assert_eq!(data[17], 4, "format 4 delta-compressed index entries");
    assert_eq!(&data[24..28], &[3, 0, 0, 0]);
    assert_ne!(&data[28..32], &[0; 4], "format 4 header CRC");
    let h = RunHandle::open(&vfs, &run, tree, TABLE).unwrap();
    for prefix in [&b"aa"[..], b"ab", b"b"] {
        assert!(h.may_contain_prefix(prefix, key_hash(prefix)).unwrap());
    }
    assert!(
        !h.may_contain_prefix(b"c", key_hash(b"c")).unwrap(),
        "beyond max_key"
    );
    assert!(
        !h.may_contain_prefix(b"0", key_hash(b"0")).unwrap(),
        "below min_key"
    );
    assert_eq!(scan(&Arc::new(h)).unwrap(), 4);
    for (other, table) in [
        (Tree::Index(rizzdb_core::IndexId::new(4)), TABLE),
        (IDX, TABLE),
        (tree, TableId::new(8)),
    ] {
        let e = RunHandle::open(&vfs, &run, other, table).unwrap_err();
        assert!(!reason(&e).is_empty(), "{other:?} {table:?}");
    }
    // Format 0 (legacy uncompressed) stores the owner on disk and rejects a mismatch at decode.
    let (vfs, run) = write_with(rizzdb_lsm::run::BlockCompression::None, &|seq| seq + 100);
    let h = Arc::new(RunHandle::open(&vfs, &run, tree, TABLE).unwrap());
    let e = scan(&h).unwrap_err();
    assert!(reason(&e).contains("owner"), "{e:?}");
}

/// A scan's blocks ([`RunHandle::block_from`]) stay in the cache only when the table's runs
/// are small against it ([`RunHandle::scan_keeps`]); a point read's block
/// ([`RunHandle::block`]) always does.
#[test]
fn a_scan_fills_the_cache_only_with_runs_small_against_it() {
    let (_, data, run) = fixture();
    let vfs = with_content(&data);
    // A scan of this run and of `others` more bytes of the same table.
    let scan = |capacity: u64, others: u64| {
        let cache = Arc::new(BlockCache::with_shards(
            capacity,
            1,
            rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
        ));
        let h = RunHandle::open(&vfs, &run, IDX, TABLE)
            .unwrap()
            .with_cache(cache.clone());
        let mut buf = Vec::new();
        let ranges = h.read_block_span(0, 1 << 20, &mut buf).unwrap();
        assert_eq!(ranges.len(), h.block_count());
        let stored: u64 = ranges.iter().map(|r| r.len() as u64).sum();
        assert_eq!(stored, h.data_bytes());
        let keep = h.scan_keeps(stored + others);
        for (i, range) in ranges.into_iter().enumerate() {
            let block = h.block_from(i, buf[range].to_vec(), keep).unwrap();
            assert!(!block.is_empty());
        }
        let scanned = cache.stats().inserts;
        // A point read after the scan: a hit if the scan left the block, else a read and an
        // insert.
        let _ = h.block(0).unwrap();
        (stored, h.block_count() as u64, scanned, cache.stats())
    };
    let (stored, blocks, scanned, after) = scan(1 << 24, 0);
    assert!(blocks > 1);
    assert_eq!((scanned, after.inserts, after.hits), (blocks, blocks, 1));
    // Exactly at the share and just past it, by the cache's size and by the other runs.
    let share = rizzdb_lsm::run::SCAN_CACHE_SHARE;
    assert_eq!(scan(stored * share, 0).2, blocks);
    let (_, _, scanned, after) = scan(stored * share - 1, 0);
    assert_eq!((scanned, after.inserts, after.misses), (0, 1, 1));
    assert_eq!(scan(stored * share * 3, stored * 2).2, blocks);
    assert_eq!(scan(stored * share * 3, stored * 2 + 1).2, 0);
    // Without a cache nothing is kept.
    let h = RunHandle::open(&vfs, &run, IDX, TABLE).unwrap();
    assert!(!h.scan_keeps(0));
}

/// Format 3 (key prefix compression + varints + LZ4) compresses row runs and ordered index runs
/// by at least 3x compared to legacy format 0, while both formats decode to identical entries.
#[test]
fn format_3_compresses_rows_and_ordered_indexes_and_reads_format_0() {
    use rizzdb_lsm::run::BlockCompression;

    // 1. Row tree with realistic repeated-structure JSON/text values.
    let rows: Vec<Entry> = (0u64..1000)
        .map(|i| {
            let payload = format!(
                "{{\"region\":\"us-east-{}\",\"service\":\"checkout-api\",\"status\":\"ok\",\"seq\":{i}}}",
                i % 8
            );
            (
                row_key(i).to_vec(),
                100 + (i / 100),
                Some(RunValue::Row(row(i as i64, &payload))),
            )
        })
        .collect();
    let vfs = SimVfs::new(42);
    let write_with_comp = |id: u64, tree: Tree, entries: &[Entry], compression| {
        let mut w = RunWriter::new(
            &vfs,
            FileId(id),
            tree,
            TABLE,
            1,
            RunOptions {
                compression,
                ..RunOptions::default()
            },
        )
        .unwrap();
        for (k, t, v) in entries {
            w.push(k, Timestamp::new(*t), v.as_ref().map(encode).as_deref())
                .unwrap();
        }
        w.finish().unwrap()
    };

    let row_v0 = write_with_comp(1, Tree::Rows, &rows, BlockCompression::None);
    let row_v3 = write_with_comp(2, Tree::Rows, &rows, BlockCompression::Lz4);
    assert!(
        row_v3.file.len * 3 <= row_v0.file.len,
        "expected >=3x compression on rows: v0={} v3={}",
        row_v0.file.len,
        row_v3.file.len
    );
    let h_v0 = Arc::new(RunHandle::open(&vfs, &row_v0, Tree::Rows, TABLE).unwrap());
    let h_v3 = Arc::new(RunHandle::open(&vfs, &row_v3, Tree::Rows, TABLE).unwrap());
    assert_eq!(
        collect(RunCursor::seek(h_v0.clone(), Seek::First).unwrap()),
        rows
    );
    assert_eq!(
        collect(RunCursor::seek(h_v3.clone(), Seek::First).unwrap()),
        rows
    );
    // Point reads and RowBlockScratch work identically on both format 0 and format 3.
    for sample in [0usize, 17, 500, 999] {
        let (ref k, t, ref v) = rows[sample];
        assert_eq!(
            h_v0.get(k, key_hash(k), Timestamp::new(t)).unwrap(),
            Some((Timestamp::new(t), v.clone()))
        );
        assert_eq!(
            h_v3.get(k, key_hash(k), Timestamp::new(t)).unwrap(),
            Some((Timestamp::new(t), v.clone()))
        );
    }
    let mut span = Vec::new();
    let mut scratch = rizzdb_lsm::run::RowBlockScratch::default();
    for h in [&h_v0, &h_v3] {
        let ranges = h.read_block_span(0, 1 << 20, &mut span).unwrap();
        let mut total = 0;
        for (b, r) in ranges.iter().enumerate() {
            h.decode_row_block_into(b, &span[r.clone()], &mut scratch)
                .unwrap();
            total += scratch.len();
        }
        assert_eq!(total, rows.len());
    }

    // 2. Ordered index tree with shared key prefixes (e.g. URL/path + category + RowId).
    let idx_tree = Tree::Index(rizzdb_core::IndexId::new(1));
    let idx_entries: Vec<Entry> = (0u64..2000)
        .map(|i| {
            let mut k = format!(
                "https://cdn.example.com/assets/v2/region-{:02}/item-{:05}",
                i / 200,
                i
            )
            .into_bytes();
            k.extend_from_slice(&i.to_be_bytes());
            (k, 50, Some(RunValue::Owner(i)))
        })
        .collect();
    let idx_v0 = write_with_comp(3, idx_tree, &idx_entries, BlockCompression::None);
    let idx_v3 = write_with_comp(4, idx_tree, &idx_entries, BlockCompression::Lz4);
    assert!(
        idx_v3.file.len * 3 <= idx_v0.file.len,
        "expected >=3x compression on ordered index: v0={} v3={}",
        idx_v0.file.len,
        idx_v3.file.len
    );
    let hi_v0 = Arc::new(RunHandle::open(&vfs, &idx_v0, idx_tree, TABLE).unwrap());
    let hi_v3 = Arc::new(RunHandle::open(&vfs, &idx_v3, idx_tree, TABLE).unwrap());
    assert_eq!(
        collect(RunCursor::seek(hi_v0, Seek::First).unwrap()),
        idx_entries
    );
    assert_eq!(
        collect(RunCursor::seek(hi_v3, Seek::First).unwrap()),
        idx_entries
    );
}

/// Format 3 block decoders are total on arbitrary byte inputs and reject corrupt LZ4/varint/prefix
/// payloads cleanly without panicking.
#[test]
fn format_3_decoders_are_total_on_corrupt_blocks() {
    let mut seed = 0x51a7_2026_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut scratch = rizzdb_lsm::run::RowBlockScratch::default();
    for _ in 0..200 {
        let len = (next() % 128) as usize;
        let mut buf: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        // Also craft valid-CRC buffers with LZ4 flag toggled.
        if buf.len() >= 8 && next() & 1 == 0 {
            let n = buf.len();
            let crc = rizzdb_log::crc32c(&buf[..n - 4]);
            buf[n - 4..].copy_from_slice(&crc.to_le_bytes());
        }
        let _ = Block::decode_v3_owned(buf.clone(), Tree::Rows);
        let _ = Block::decode_v3_eager(buf.clone(), IDX);
        let _ = Block::decode_v3_owned(buf.clone(), Tree::Index(rizzdb_core::IndexId::new(1)));
        let _ = Block::decode_v4_owned(buf.clone(), IDX);
        let _ = Block::decode_v4_owned(buf.clone(), Tree::Index(rizzdb_core::IndexId::new(1)));
        let _ = Block::decode_v4_owned(buf.clone(), Tree::Rows);
        let _ = scratch.decode_into_v3(&buf);
    }
}

/// Crafted `.run` footers with `u64::MAX` offset + nonzero length must return `StorageCorrupted`
/// cleanly without arithmetic overflow panic.
#[test]
fn footer_offset_overflow_is_rejected_without_panic() {
    for (idx_off, idx_len, flt_off, flt_len) in [
        (u64::MAX, 1u32, 0u64, 0u32),
        (u64::MAX, 0u32, u64::MAX, 1u32),
    ] {
        let (_, mut data, mut run) = fixture();
        let n = data.len();
        let footer_at = n - 64;
        data[footer_at..footer_at + 8].copy_from_slice(&idx_off.to_le_bytes());
        data[footer_at + 8..footer_at + 12].copy_from_slice(&idx_len.to_le_bytes());
        data[footer_at + 12..footer_at + 20].copy_from_slice(&flt_off.to_le_bytes());
        data[footer_at + 20..footer_at + 24].copy_from_slice(&flt_len.to_le_bytes());
        let crc = rizzdb_log::crc32c(&data[footer_at..n - 4]);
        data[n - 4..].copy_from_slice(&crc.to_le_bytes());
        run.file.footer_crc = crc;
        let vfs = with_content(&data);
        let err = RunHandle::open(&vfs, &run, IDX, TABLE).unwrap_err();
        assert!(
            reason(&err).contains("meta region layout"),
            "expected meta region layout corruption, got {err:?}"
        );
    }
}

/// Forged `.run` timestamps outside `[props.min_ts, props.max_ts]` are rejected cleanly at open
/// (index `last_ts`) and at block decode (`decode_block` and `decode_row_block_into`), and
/// overlapping runs carrying a duplicate `(key, ts)` return `StorageCorrupted` during merge /
/// compaction instead of panicking in release builds.
#[test]
fn run_rejects_forged_entry_timestamps_and_merge_rejects_duplicate_key_ts() {
    use rizzdb_lsm::{Compaction, CompactionConfig, MergeCursor};

    // 1. Single-block row run where entry 0 has ts=500 and entry 1 (last_ts) has ts=100.
    // Recrafting `props.max_ts = 200` leaves `index.last_ts = 100` inside `[100, 200]`, so open
    // passes and block decode must catch entry 0's forged ts=500.
    let entries = vec![
        (row_key(1).to_vec(), 500, Some(RunValue::Row(row(1, "hi")))),
        (row_key(2).to_vec(), 100, Some(RunValue::Row(row(2, "lo")))),
    ];
    let vfs = SimVfs::new(71);
    let run = write(&vfs, 5, Tree::Rows, &entries, 64 * 1024);
    let data = content(&vfs);

    // Case 1a: `index.last_ts` outside `[props.min_ts, props.max_ts]` rejected at open.
    let (bad_open_data, mut bad_open_run) = recraft(&data, &run, |_, props| {
        props.min_ts = Timestamp::new(200);
        props.max_ts = Timestamp::new(500);
    });
    bad_open_run.min_ts = Timestamp::new(200);
    bad_open_run.max_ts = Timestamp::new(500);
    let err = RunHandle::open(
        &with_content(&bad_open_data),
        &bad_open_run,
        Tree::Rows,
        TABLE,
    )
    .unwrap_err();
    assert!(
        reason(&err).contains("outside properties"),
        "expected index last_ts corruption at open, got {err:?}"
    );

    // Case 1b: interior entry `ts=500 > props.max_ts=200` rejected in both `decode_block` and
    // `decode_row_block_into`.
    let (bad_block_data, mut bad_block_run) = recraft(&data, &run, |_, props| {
        props.min_ts = Timestamp::new(100);
        props.max_ts = Timestamp::new(200);
    });
    bad_block_run.min_ts = Timestamp::new(100);
    bad_block_run.max_ts = Timestamp::new(200);
    let h = Arc::new(
        RunHandle::open(
            &with_content(&bad_block_data),
            &bad_block_run,
            Tree::Rows,
            TABLE,
        )
        .unwrap(),
    );
    let err = h.read_block(0).unwrap_err();
    assert!(
        reason(&err).contains("outside run [min_ts, max_ts]"),
        "expected decode_block timestamp bound error, got {err:?}"
    );
    let mut span = Vec::new();
    let ranges = h.read_block_span(0, 1 << 20, &mut span).unwrap();
    let mut scratch = rizzdb_lsm::run::RowBlockScratch::default();
    let err = h
        .decode_row_block_into(0, &span[ranges[0].clone()], &mut scratch)
        .unwrap_err();
    assert!(
        reason(&err).contains("outside run [min_ts, max_ts]"),
        "expected decode_row_block_into timestamp bound error, got {err:?}"
    );

    // 2. Two overlapping runs across L0 (`[50, 60]`) and L1 (`[40, 50]`) sharing the exact same
    // `(key, ts=50)` with `ts > horizon`: `Levels::new` accepts non-decreasing level ranges, so
    // `MergeCursor::over_runs` and `Compaction::step` must return `StorageCorrupted` rather than
    // panicking in `RunWriter::push_any`.
    let l0_entries = vec![
        (row_key(10).to_vec(), 60, Some(RunValue::Row(row(10, "a")))),
        (
            row_key(10).to_vec(),
            50,
            Some(RunValue::Row(row(10, "dup"))),
        ),
    ];
    let l1_entries = vec![
        (
            row_key(10).to_vec(),
            50,
            Some(RunValue::Row(row(10, "dup"))),
        ),
        (row_key(10).to_vec(), 40, Some(RunValue::Row(row(10, "b")))),
    ];
    let vfs2 = SimVfs::new(72);
    let r1 = write(&vfs2, 10, Tree::Rows, &l0_entries, 4096);
    let r2 = write(&vfs2, 11, Tree::Rows, &l1_entries, 4096);
    let h1 = Arc::new(RunHandle::open(&vfs2, &r1, Tree::Rows, TABLE).unwrap());
    let h2 = Arc::new(RunHandle::open(&vfs2, &r2, Tree::Rows, TABLE).unwrap());
    let mut mc = MergeCursor::over_runs(std::slice::from_ref(&h1), &[vec![h2.clone()]]).unwrap();
    // Entry 0 is (k10, ts=60); advancing exposes duplicate (k10, ts=50) in both L0 and L1.
    let err = mc.advance().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted { .. }),
        "expected StorageCorrupted from MergeCursor on duplicate (key, ts), got {err:?}"
    );
    let mut vecs: Vec<Vec<Arc<RunHandle>>> = vec![Vec::new(); rizzdb_lsm::LEVELS];
    vecs[0] = vec![h1];
    vecs[1] = vec![h2];
    let levels = rizzdb_lsm::Levels::new(Tree::Rows, TABLE, vecs).unwrap();
    let plan = rizzdb_lsm::Picker::level0(&levels, Timestamp::new(10)).unwrap();
    let mut comp = Compaction::new(plan, &CompactionConfig::default());
    let mut next_id = 20u64;
    let err = comp
        .step(&vfs2, &mut || {
            next_id += 1;
            Ok(FileId(next_id))
        })
        .unwrap_err();
    let _ = comp.take_files();
    assert!(
        matches!(err, Error::StorageCorrupted { .. }),
        "expected StorageCorrupted from Compaction on duplicate (key, ts), got {err:?}"
    );
}

#[test]
fn run_metadata_is_evictable_and_o1_pinned_and_checks_crc_on_reload() {
    // Build a multi-block run with a non-trivial Bloom filter and block index.
    let vfs = SimVfs::new(41);
    let mut entries = Vec::new();
    for i in 0..800u64 {
        let key = idx_key(format!("k{i:06}").as_bytes(), i);
        entries.push((key, 10, Some(RunValue::Owner(i))));
    }
    let run = write(&vfs, 1, IDX, &entries, 512);

    // 1. Attaching a BlockCache drops pinned index & filter so `metadata_bytes()` stays O(1).
    let pinned_h = RunHandle::open(&vfs, &run, IDX, TABLE).unwrap();
    let pinned_bytes = pinned_h.metadata_bytes();
    let cache = Arc::new(BlockCache::with_shards(
        1 << 20,
        1,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let cached_h = pinned_h.with_cache(cache.clone());
    let cached_bytes = cached_h.metadata_bytes();
    assert!(
        cached_bytes < pinned_bytes / 2,
        "expected cached handle to drop pinned index/filter: pinned={pinned_bytes}, cached={cached_bytes}"
    );
    assert_eq!(
        cache.stats().meta_entries,
        0,
        "with_cache does not eagerly fill cache"
    );

    // 2. Point read loads filter + index into BlockCache; second read hits with zero disk I/O.
    let k0 = &entries[0].0;
    let h0 = key_hash(IDX.filter_key(k0));
    assert_eq!(
        cached_h.get(k0, h0, Timestamp::new(10)).unwrap(),
        Some((Timestamp::new(10), Some(RunValue::Owner(0))))
    );
    assert_eq!(cache.stats().meta_entries, 2, "filter + index cached");
    let ops_warm = vfs.ops();
    assert_eq!(
        cached_h.get(k0, h0, Timestamp::new(10)).unwrap(),
        Some((Timestamp::new(10), Some(RunValue::Owner(0))))
    );
    assert_eq!(
        vfs.ops(),
        ops_warm,
        "warm read hits cached filter, index, and data block"
    );
    assert!(cache.stats().meta_hits >= 2);

    // 3. Tight cache evicts metadata across many open runs while keeping memory bounded and
    //    reloading evicted metadata cleanly on demand.
    let tight_vfs = SimVfs::new(42);
    let tight_cache = Arc::new(BlockCache::with_shards(
        4 * 1024,
        1,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let mut handles = Vec::new();
    for r_idx in 0..8u64 {
        let r_entries: Vec<_> = (0..250u64)
            .map(|i| {
                (
                    idx_key(format!("r{r_idx:02}-k{i:04}").as_bytes(), i),
                    10,
                    Some(RunValue::Owner(i)),
                )
            })
            .collect();
        let r = write(&tight_vfs, 100 + r_idx, IDX, &r_entries, 512);
        let h = RunHandle::open(&tight_vfs, &r, IDX, TABLE)
            .unwrap()
            .with_cache(tight_cache.clone());
        handles.push((h, r_entries));
    }
    for _round in 0..2 {
        for (h, r_entries) in &handles {
            let (k, _, v) = &r_entries[125];
            assert_eq!(
                h.get(k, key_hash(IDX.filter_key(k)), Timestamp::new(10))
                    .unwrap(),
                Some((Timestamp::new(10), v.clone()))
            );
            assert!(
                tight_cache.used_bytes() <= tight_cache.capacity(),
                "cache exceeded capacity: {} > {}",
                tight_cache.used_bytes(),
                tight_cache.capacity()
            );
        }
    }
    assert!(
        tight_cache.stats().evictions > 0,
        "tight cache must evict metadata/blocks"
    );
    assert!(
        tight_cache.stats().meta_misses > handles.len() as u64,
        "evicted metadata reloaded"
    );

    // 4. Dropping a handle evicts all its cached metadata and data blocks with zero disk I/O.
    let ops_before_drop = vfs.ops();
    drop(cached_h);
    assert_eq!(
        vfs.ops(),
        ops_before_drop,
        "RunHandle::drop must not perform disk I/O"
    );
    assert_eq!(cache.stats().meta_entries, 0);
    assert_eq!(cache.stats().blocks, 0);
    assert_eq!(cache.used_bytes(), 0);

    // 5. Bit-rot in an evicted filter or index section is caught on reload via per-section CRC32C.
    let raw = vfs
        .open(&file_name(FileId(1), FileKind::Run))
        .unwrap()
        .read_all()
        .unwrap();
    let footer_at = raw.len() - 64;
    let index_off = u64::from_le_bytes(raw[footer_at..footer_at + 8].try_into().unwrap()) as usize;
    let filter_off =
        u64::from_le_bytes(raw[footer_at + 12..footer_at + 20].try_into().unwrap()) as usize;

    for (label, flip_at, expected_substr) in [
        ("filter", filter_off + 2, "filter CRC"),
        ("index", index_off + 2, "index CRC"),
    ] {
        let vfs_c = SimVfs::new(77);
        let name = file_name(run.file.id, FileKind::Run);
        let mut init_f = vfs_c.create(&name).unwrap();
        init_f.append(&raw).unwrap();
        init_f.sync().unwrap();
        let cache_c = Arc::new(BlockCache::with_shards(
            1 << 20,
            1,
            rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
        ));
        let h_c = RunHandle::open(&vfs_c, &run, IDX, TABLE)
            .unwrap()
            .with_cache(cache_c.clone());
        // Warm once, then evict everything by shrinking effective capacity to 0 and restoring.
        assert!(h_c.get(k0, h0, Timestamp::new(10)).unwrap().is_some());
        cache_c.set_effective_capacity(0);
        cache_c.set_effective_capacity(1 << 20);
        assert_eq!(cache_c.stats().meta_entries, 0);

        // Flip 1 bit in the backing file on disk while the handle stays open.
        assert!(vfs_c.corrupt_synced_bit(&name, flip_at, 7));

        let err = h_c.get(k0, h0, Timestamp::new(10)).unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains(expected_substr)),
            "{label}: expected {expected_substr}, got {err:?}"
        );
    }
}

/// Zero-alloc `prefix_probe` and `multi_prefix_probe` resolve MVCC delete-and-reinsert cycles
/// across unsealed key-log tails, sealed key runs, L0 runs, L1 runs, and cross-block splits.
#[test]
fn prefix_probe_resolves_mvcc_delete_reinsert_across_mem_and_runs() {
    use rizzdb_lsm::{KeyLogWriter, LEVELS, Levels, Mem, multi_prefix_probe, prefix_probe};

    let vfs = SimVfs::new(88);
    // L1: pk="a" -> seq=1 at ts=2; pk="b" -> seq=10 at ts=2; pk="split" has multiple historical
    // seqs spanning small blocks.
    let l1_entries = sorted(vec![
        (idx_key(b"a", 1), 2, Some(RunValue::Owner(1))),
        (idx_key(b"b", 10), 2, Some(RunValue::Owner(10))),
        (idx_key(b"split", 20), 2, Some(RunValue::Owner(20))),
        (idx_key(b"split", 20), 3, None),
        (idx_key(b"split", 21), 4, Some(RunValue::Owner(21))),
        (idx_key(b"split", 21), 5, None),
        (idx_key(b"split", 22), 6, Some(RunValue::Owner(22))),
    ]);
    let l1_ref = write(&vfs, 1, IDX, &l1_entries, 32);
    let l1 = Arc::new(RunHandle::open(&vfs, &l1_ref, IDX, TABLE).unwrap());
    assert!(l1.block_count() >= 2, "small blocks split the prefix");

    // L0: pk="a" deleted (seq=1 at ts=5) and reinserted (seq=2 at ts=8).
    let l0_entries = sorted(vec![
        (idx_key(b"a", 1), 5, None),
        (idx_key(b"a", 2), 8, Some(RunValue::Owner(2))),
    ]);
    let l0_ref = write(&vfs, 2, IDX, &l0_entries, 64);
    let l0 = Arc::new(RunHandle::open(&vfs, &l0_ref, IDX, TABLE).unwrap());

    let mut vecs: Vec<Vec<Arc<RunHandle>>> = vec![Vec::new(); LEVELS];
    vecs[0] = vec![l0];
    vecs[1] = vec![l1];
    let levels = Levels::new(IDX, TABLE, vecs).unwrap();

    // Memtable with tiny tail_bound=2 so sealed runs + unsealed tail both exist:
    // pk="a" seq=2 deleted at ts=12, reinserted as seq=3 at ts=15; pk="b" deleted at ts=11.
    let mut kl = KeyLogWriter::new(4, 2);
    kl.append(idx_key(b"b", 10).into(), Timestamp::new(11), None);
    kl.append(idx_key(b"a", 2).into(), Timestamp::new(12), None);
    kl.append(idx_key(b"a", 3).into(), Timestamp::new(15), Some(3));
    let root = kl.root();
    let mems = [Mem::Keys(&root)];

    // Snapshot sweep for pk="a":
    // ts=1 -> None, ts=2..4 -> Some(1), ts=5..7 -> None, ts=8..11 -> Some(2),
    // ts=12..14 -> None, ts=15.. -> Some(3)
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(1)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(2)).unwrap(),
        Some(1)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(4)).unwrap(),
        Some(1)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(5)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(7)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(8)).unwrap(),
        Some(2)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(11)).unwrap(),
        Some(2)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(12)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(14)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"a", Timestamp::new(15)).unwrap(),
        Some(3)
    );

    // Snapshot sweep for pk="b" and pk="split" and missing key:
    assert_eq!(
        prefix_probe(&mems, &levels, b"b", Timestamp::new(10)).unwrap(),
        Some(10)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"b", Timestamp::new(11)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"split", Timestamp::new(2)).unwrap(),
        Some(20)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"split", Timestamp::new(3)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"split", Timestamp::new(4)).unwrap(),
        Some(21)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"split", Timestamp::new(5)).unwrap(),
        None
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"split", Timestamp::new(6)).unwrap(),
        Some(22)
    );
    assert_eq!(
        prefix_probe(&mems, &levels, b"missing", Timestamp::new(20)).unwrap(),
        None
    );

    // Batched multi_prefix_probe agrees in input order.
    let mut out = Vec::new();
    multi_prefix_probe(
        &mems,
        &levels,
        &[b"missing", b"split", b"a", b"b"],
        Timestamp::new(15),
        &mut out,
    )
    .unwrap();
    assert_eq!(out, vec![None, Some(22), Some(3), None]);
}
