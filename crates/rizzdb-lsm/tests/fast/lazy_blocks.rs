//! Lazy decoding of entries-format row blocks: the block decode checks the framing and keeps the
//! raw bytes; a value is decoded, with every check, on first access. Decoding is total (no panic
//! on any bytes, valid CRC or not), the projected decode equals the whole decode, and a corrupt
//! value under a valid CRC surfaces at access as an error naming the run and the block, through
//! `get` and cursors alike.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{Error, Row, TableId, Timestamp, Value};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::encode_row_value;
use rizzdb_lsm::{
    Block, BlockCache, RunCursor, RunHandle, RunOptions, RunValue, RunWriter, Seek, Tree, key_hash,
};

const TABLE: TableId = TableId::new(7);

fn row(n: i64, s: &str, wide: bool) -> Row {
    let mut values = vec![Value::Int64(n), Value::text(s), Value::Null];
    if wide {
        values.push(Value::Bool(n % 2 == 0));
        values.push(Value::float(0.25));
    }
    Row::new(values)
}

/// Writes `rows` (one per sequence, every third a tombstone) as run 5 and returns the file
/// system and the handle.
fn write_rows(rows: &[Option<Row>], raw: Option<(usize, Vec<u8>)>) -> (SimVfs, Arc<RunHandle>) {
    let vfs = SimVfs::new(3);
    let mut w = RunWriter::new(
        &vfs,
        FileId(5),
        Tree::Rows,
        TABLE,
        3,
        RunOptions {
            block_bytes: 256,
            ..RunOptions::default()
        },
    )
    .unwrap();
    for (s, r) in rows.iter().enumerate() {
        let value = match (&raw, r) {
            (Some((i, bytes)), _) if *i == s => Some(bytes.clone()),
            (_, Some(r)) => Some(encode_row_value(r)),
            (_, None) => None,
        };
        w.push(&row_key(s as u64), Timestamp::new(2), value.as_deref())
            .unwrap();
    }
    let run = w.finish().unwrap();
    let h = RunHandle::open(&vfs, &run, Tree::Rows, TABLE).unwrap();
    (vfs, Arc::new(h))
}

/// The raw bytes of every data block of `h` (contiguous from the 32-byte header).
fn raw_blocks(vfs: &SimVfs, h: &RunHandle) -> Vec<Vec<u8>> {
    let data = vfs
        .open(&file_name(FileId(5), FileKind::Run))
        .unwrap()
        .read_all()
        .unwrap();
    let mut off = 32;
    (0..h.block_count())
        .map(|b| {
            let len = h.read_block(b).unwrap().encoded_len();
            let bytes = data[off..off + len].to_vec();
            off += len;
            bytes
        })
        .collect()
}

/// Every access of a decoded block: whole values and projected ones; never a panic.
fn touch(block: &Block) {
    for i in 0..block.len() {
        let _ = block.value(i);
        let _ = block.value_columns(i, &[0]);
        let _ = block.value_columns(i, &[4, 1, 0]);
        let _ = block.is_put(i);
    }
}

fn rows_strategy() -> impl Strategy<Value = Vec<Option<Row>>> {
    prop::collection::vec(
        prop::option::weighted(
            0.7,
            (any::<i64>(), "[a-zé]{0,30}", any::<bool>()).prop_map(|(n, s, w)| row(n, &s, w)),
        ),
        1..80,
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

    /// Arbitrary bytes, and valid blocks with a byte flipped and the CRC recomputed: decoding
    /// and every value access return `Ok` or `Err`, never panic.
    #[test]
    fn lazy_decoding_is_total(
        rows in rows_strategy(),
        junk in prop::collection::vec(any::<u8>(), 0..300),
        flips in prop::collection::vec((any::<usize>(), any::<u8>()), 1..4),
    ) {
        for tree in [Tree::Rows, Tree::Index(rizzdb_core::IndexId::ZERO)] {
            if let Ok(block) = Block::decode(&junk, tree) {
                touch(&block);
            }
        }
        let (vfs, h) = write_rows(&rows, None);
        for mut bytes in raw_blocks(&vfs, &h) {
            let body = bytes.len() - 4;
            for (at, x) in &flips {
                bytes[at % body] ^= x | 1;
            }
            let crc = rizzdb_log::crc32c(&bytes[..body]);
            bytes[body..].copy_from_slice(&crc.to_le_bytes());
            if let Ok(block) = Block::decode(&bytes, Tree::Rows) {
                touch(&block);
            }
        }
    }

    /// On valid blocks the projected decode equals the whole decode, before and after the
    /// whole value was decoded.
    #[test]
    fn projected_and_whole_decodes_agree(rows in rows_strategy()) {
        let (_vfs, h) = write_rows(&rows, None);
        for b in 0..h.block_count() {
            let block = h.read_block(b).unwrap();
            for slots in [vec![0], vec![2, 0], vec![1, 4], vec![]] {
                for i in 0..block.len() {
                    let projected = block.value_columns(i, &slots).unwrap();
                    let whole = block.value(i).unwrap().map(|v| match v {
                        RunValue::Row(r) => {
                            slots.iter().map(|s| r.values().get(*s).cloned()).collect()
                        }
                        RunValue::Owner(_) => unreachable!("a row block"),
                    });
                    prop_assert_eq!(&projected, &whole);
                    prop_assert_eq!(block.value_columns(i, &slots).unwrap(), whole);
                }
            }
        }
    }
}

/// A row-tree value with invalid UTF-8 under a valid block CRC (a writer bug): the block
/// decodes (its framing is sound), the value fails at access with `StorageCorrupted` naming
/// the run and the block through `get` and cursors, every time; the projected decode of the
/// other slots still works, and the cache counts each decode once.
#[test]
fn a_corrupt_value_fails_at_access_and_names_its_block() {
    let rows: Vec<Option<Row>> = (0..30).map(|n| Some(row(n, "zzzz", false))).collect();
    let mut bad = encode_row_value(&row(7, "zzzz", false));
    let at = bad.windows(4).position(|w| w == b"zzzz").unwrap();
    bad[at] = 0xFF; // invalid UTF-8, same length: the framing stays valid
    let (vfs, h) = write_rows(&rows, Some((7, bad)));
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let run = h.run().clone();
    let h = Arc::new(
        RunHandle::open(&vfs, &run, Tree::Rows, TABLE)
            .unwrap()
            .with_cache(cache.clone()),
    );
    let key = row_key(7);
    let corrupt = |e: Error| match e {
        Error::StorageCorrupted { file, offset, .. } => (file, offset),
        e => panic!("not StorageCorrupted: {e:?}"),
    };
    let (file, offset) = corrupt(h.get(&key, key_hash(&key), Timestamp::new(9)).unwrap_err());
    assert_eq!(file, file_name(FileId(5), FileKind::Run));
    assert!(offset >= 24, "a data block's offset, not the file's start");
    // Every access reports it (the error is kept); other entries read.
    assert!(h.get(&key, key_hash(&key), Timestamp::new(9)).is_err());
    let six = row_key(6);
    assert!(
        h.get(&six, key_hash(&six), Timestamp::new(9))
            .unwrap()
            .is_some()
    );
    // A cursor fails when it moves onto the entry.
    let mut c = RunCursor::seek(h.clone(), Seek::First).unwrap();
    let mut seen = 0;
    let err = loop {
        match c.advance() {
            Ok(()) if c.entry().is_some() => seen += 1,
            Ok(()) => panic!("the scan passed the corrupt value"),
            Err(e) => break e,
        }
    };
    assert_eq!(seen, 6, "entries 1–6 read before the corrupt one");
    assert_eq!(corrupt(err), (file, offset));
    // After the failed move the cursor shows no entry (review of items 5–8b: not a panic).
    assert!(c.entry().is_none());
    // On a fresh decode of the block (the cached one keeps the error of the whole decode),
    // the projected decode of the integer slot skips the text without a UTF-8 check.
    let b = (0..h.block_count())
        .find(|b| {
            let block = h.read_block(*b).unwrap();
            (0..block.len()).any(|i| block.key(i) == key)
        })
        .unwrap();
    let block = h.read_block(b).unwrap();
    let i = (0..block.len()).find(|i| block.key(*i) == key).unwrap();
    assert_eq!(
        block.value_columns(i, &[0]).unwrap(),
        Some(vec![Some(Value::Int64(7))])
    );
    assert!(block.value_columns(i, &[1]).is_err());
    assert!(block.value(i).is_err());
    // Once the whole decode failed, every access reports that error.
    assert!(block.value_columns(i, &[0]).is_err());
    assert!(cache.stats().entry_values_decoded >= 1);
}

/// The batched point read of a run touches each block holding a requested key exactly once
/// (cache hits + misses = distinct blocks), decodes one value per found key, and finds what a
/// `get` per key finds; absent keys (filtered or not) touch no extra block.
#[test]
fn a_batched_run_read_touches_each_needed_block_once() {
    let rows: Vec<Option<Row>> = (0..400)
        .map(|n| (n % 5 != 4).then(|| row(n, "abcdefgh", true)))
        .collect();
    let (vfs, h) = write_rows(&rows, None);
    assert!(h.block_count() > 20, "{} blocks", h.block_count());
    let block_of = |seq: u64| {
        let key = row_key(seq);
        (0..h.block_count())
            .find(|b| {
                let block = h.read_block(*b).unwrap();
                (0..block.len()).any(|i| block.key(i) == key)
            })
            .unwrap()
    };
    for (step, offset, slots) in [
        (1u64, 0u64, None),
        (3, 1, Some(vec![0usize, 2])),
        (17, 5, None),
        (40, 0, Some(vec![4])),
    ] {
        let cache = Arc::new(BlockCache::new(
            64 << 20,
            rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
        ));
        let run = h.run().clone();
        let handle = RunHandle::open(&vfs, &run, Tree::Rows, TABLE)
            .unwrap()
            .with_cache(cache.clone());
        // Keys of the run plus some past its end (absent).
        let seqs: Vec<u64> = (offset..450).step_by(step as usize).collect();
        let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let hashes: Vec<u64> = refs.iter().map(|k| key_hash(k)).collect();
        let pending: Vec<usize> = (0..refs.len()).collect();
        let mut out = vec![None; refs.len()];
        handle
            .get_sorted(
                &refs,
                &hashes,
                &pending,
                Timestamp::new(9),
                slots.as_deref(),
                &mut out,
            )
            .unwrap();
        let stats = cache.stats();
        let present: Vec<u64> = seqs.iter().copied().filter(|s| *s < 400).collect();
        let mut blocks: Vec<usize> = present.iter().map(|s| block_of(*s)).collect();
        blocks.dedup();
        assert_eq!(
            stats.hits + stats.misses,
            blocks.len() as u64,
            "step {step}: blocks touched"
        );
        assert_eq!(
            stats.entry_values_decoded,
            present.iter().filter(|s| *s % 5 != 4).count() as u64,
            "step {step}: one value decoded per found put"
        );
        for (s, got) in seqs.iter().zip(&out) {
            let key = row_key(*s);
            let want = h.get(&key, key_hash(&key), Timestamp::new(9)).unwrap();
            match &slots {
                None => assert_eq!(got, &want, "seq {s}"),
                Some(slots) => {
                    let pick = |v: &Option<(Timestamp, Option<RunValue>)>| {
                        v.as_ref().map(|(t, v)| {
                            let cols = v.as_ref().map(|v| match v {
                                RunValue::Row(r) => slots
                                    .iter()
                                    .map(|c| r.get_or(*c, &Value::Null).clone())
                                    .collect::<Vec<_>>(),
                                RunValue::Owner(_) => unreachable!("a row run"),
                            });
                            (*t, cols)
                        })
                    };
                    assert_eq!(pick(got), pick(&want), "seq {s}");
                }
            }
        }
    }
}

/// A scan cursor loads blocks decoded at once and charged in full (every put counted as
/// decoded); a point read's block is lazy, charged without values, and grows by each value's
/// heap at its first decode.
#[test]
fn scan_cursors_load_eager_blocks_and_point_reads_lazy_ones() {
    let rows: Vec<Option<Row>> = (0..60).map(|n| Some(row(n, "abcdef", true))).collect();
    let (vfs, h) = write_rows(&rows, None);
    let open = |cache: &Arc<BlockCache>| {
        let run = h.run().clone();
        Arc::new(
            RunHandle::open(&vfs, &run, Tree::Rows, TABLE)
                .unwrap()
                .with_cache(cache.clone()),
        )
    };
    // A scan: every block eager.
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let scanned = open(&cache);
    let mut c = RunCursor::seek(scanned.clone(), Seek::First).unwrap();
    while c.entry().is_some() {
        c.advance().unwrap();
    }
    assert_eq!(
        cache.stats().entry_values_decoded,
        60,
        "every put of every block"
    );
    let eager = scanned.block(0).unwrap();
    let full = eager.charge();
    eager.value(0).unwrap();
    assert_eq!(eager.charge(), full, "an eager block's charge is fixed");
    // A point read: the block is lazy, charged without values, then grows.
    let cache = Arc::new(BlockCache::new(
        1 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let pointed = open(&cache);
    let key = row_key(0);
    pointed
        .get(&key, key_hash(&key), Timestamp::new(9))
        .unwrap();
    let lazy = pointed.block(0).unwrap();
    assert_eq!(cache.stats().entry_values_decoded, 1);
    let one = lazy.charge();
    for i in 1..lazy.len() {
        lazy.value(i).unwrap();
    }
    assert!(lazy.charge() > one, "decodes grow the charge");
    let s = cache.stats();
    assert_eq!(s.bytes - s.meta_bytes, one, "reconciled at the next get");
    pointed.block(0).unwrap();
    let s = cache.stats();
    assert_eq!(s.bytes - s.meta_bytes, lazy.charge());
}

/// An isolated cursor (a compaction's input) hands out each put's stored bytes: they are the
/// encoding of the row the entry decodes to, a tombstone has none, and a cursor of the read
/// path has none either (its values come decoded).
#[test]
fn an_isolated_cursor_hands_out_the_stored_bytes_of_each_put() {
    let texts = ["", "a", "žluťoučký kůň", "zzzz"];
    let rows: Vec<Option<Row>> = (0..40)
        .map(|n| (n % 3 != 2).then(|| row(n, texts[n as usize % 4], n % 5 == 0)))
        .collect();
    let (_vfs, h) = write_rows(&rows, None);
    let mut c = RunCursor::seek_isolated(h.clone(), Seek::First).unwrap();
    for r in &rows {
        let e = c.entry().unwrap();
        assert_eq!(e.is_put(), r.is_some());
        assert_eq!(
            e.stored_bytes().map(<[u8]>::to_vec),
            r.as_ref().map(encode_row_value)
        );
        assert_eq!(e.value(), r.clone().map(RunValue::Row).as_ref());
        c.advance().unwrap();
    }
    assert!(c.entry().is_none());
    let plain = RunCursor::seek(h, Seek::First).unwrap();
    assert!(plain.entry().unwrap().stored_bytes().is_none());
}

/// Bytes a decode refuses are refused by an isolated cursor too, at the move onto them and
/// with the same error: a compaction copies no value that a read would not return.
#[test]
fn an_isolated_cursor_refuses_what_a_decode_refuses() {
    let rows: Vec<Option<Row>> = (0..30).map(|n| Some(row(n, "zzzz", false))).collect();
    let good = encode_row_value(&row(7, "zzzz", false));
    let at = good.windows(4).position(|w| w == b"zzzz").unwrap();
    let mut not_utf8 = good.clone();
    not_utf8[at] = 0xFF;
    let mut trailing = good.clone();
    trailing.push(0);
    let mut bad_bool = encode_row_value(&row(8, "zzzz", true));
    let flag = bad_bool.len() - 10; // the Bool's byte, before the float's tag and 8 bytes
    assert_eq!(bad_bool[flag - 1], 1, "the Bool's tag");
    bad_bool[flag] = 2;
    for bad in [not_utf8, trailing, bad_bool] {
        let (_vfs, h) = write_rows(&rows, Some((7, bad)));
        let failure = |isolated: bool| {
            let mut c = if isolated {
                RunCursor::seek_isolated(h.clone(), Seek::First).unwrap()
            } else {
                RunCursor::seek(h.clone(), Seek::First).unwrap()
            };
            let mut seen = 0;
            loop {
                match c.advance() {
                    Ok(()) => seen += 1,
                    Err(e) => {
                        assert!(c.entry().is_none(), "no entry after a refused move");
                        break (seen, format!("{e:?}"));
                    }
                }
            }
        };
        // The scan's cursor decodes a block's values when it loads the block, so it stops
        // before the block; the isolated one stops there for a broken framing and at the
        // value itself for the rest.
        let (seen, error) = failure(true);
        assert!(seen <= 6);
        assert!(error.contains("StorageCorrupted"), "{error}");
        let (before, of_scan) = failure(false);
        assert!(before <= seen);
        assert_eq!(error, of_scan);
    }
}

/// Zero-copy `RowBlockScratch` decodes every block of a run identically to `Block::decode_owned`
/// and rejects CRC and row-framing corruption with `StorageCorrupted`.
#[test]
fn row_block_scratch_matches_block_decode_and_rejects_corrupt_blocks() {
    let rows: Vec<Option<Row>> = (0..50)
        .map(|n| (n % 4 != 3).then(|| row(n, if n % 2 == 0 { "even" } else { "odd" }, n % 3 == 0)))
        .collect();
    let (_vfs, h) = write_rows(&rows, None);
    let mut span = Vec::new();
    let ranges = h.read_block_span(0, 1 << 20, &mut span).unwrap();
    assert!(!ranges.is_empty());
    let mut scratch = rizzdb_lsm::run::RowBlockScratch::default();
    for (b, r) in ranges.iter().enumerate() {
        let block = h.block(b).unwrap();
        h.decode_row_block_into(b, &span[r.clone()], &mut scratch)
            .unwrap();
        assert_eq!(scratch.len(), block.len());
        assert_eq!(scratch.encoded_len(), block.encoded_len());
        for i in 0..block.len() {
            assert_eq!(
                scratch.seqs()[i],
                rizzdb_lsm::key::row_sequence(block.key(i)).unwrap()
            );
            assert_eq!(scratch.ts(i), block.ts(i));
            assert_eq!(scratch.is_put(i), block.is_put(i));
            if let Some(raw) = scratch.put_bytes(&span[r.clone()], i) {
                let mut rd = rizzdb_log::codec::Reader::new(raw);
                let decoded = rizzdb_log::codec::get_row(&mut rd).unwrap();
                assert_eq!(block.value(i).unwrap(), Some(&RunValue::Row(decoded)));
            }
        }
        // Flipping a byte inside the block fails CRC.
        let mut flipped = span[r.clone()].to_vec();
        flipped[0] ^= 0xFF;
        assert!(h.decode_row_block_into(b, &flipped, &mut scratch).is_err());
    }
}

/// Compact `RawKeys` blocks serve point reads, batched reads, and cursors without allocating a
/// `cells` table; calling `Block::value` populates `cells` once and accounts for its growth.
#[test]
fn raw_keys_block_reads_without_allocating_cells_and_tracks_lazy_growth() {
    let vfs = SimVfs::new(11);
    let idx_tree = Tree::Index(rizzdb_core::IndexId::ZERO);
    let mut w = RunWriter::new(
        &vfs,
        FileId(90),
        idx_tree,
        TABLE,
        1,
        RunOptions {
            block_bytes: 256,
            ..RunOptions::default()
        },
    )
    .unwrap();
    let make_key = |i: u64| {
        let mut k = format!("k{i:06}").into_bytes();
        k.extend_from_slice(&(i + 10).to_be_bytes());
        k
    };
    for i in 0u64..120 {
        let key = make_key(i);
        let owner = (i + 10).to_le_bytes();
        let val = (!i.is_multiple_of(5)).then_some(&owner[..]);
        w.push(&key, Timestamp::new(5), val).unwrap();
    }
    let run = w.finish().unwrap();
    let cache = Arc::new(BlockCache::new(
        64 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = Arc::new(
        RunHandle::open(&vfs, &run, idx_tree, TABLE)
            .unwrap()
            .with_cache(cache.clone()),
    );
    assert!(h.block_count() >= 4);

    // Point reads and batched reads must not grow block charge.
    let b0 = h.block(0).unwrap();
    let base_charge = b0.charge();
    let k1 = make_key(1);
    assert_eq!(
        h.get(&k1, key_hash(idx_tree.filter_key(&k1)), Timestamp::new(10))
            .unwrap(),
        Some((Timestamp::new(5), Some(RunValue::Owner(11))))
    );
    let k0 = make_key(0);
    assert_eq!(
        h.get(&k0, key_hash(idx_tree.filter_key(&k0)), Timestamp::new(10))
            .unwrap(),
        Some((Timestamp::new(5), None))
    );
    let keys_owned: Vec<Vec<u8>> = (0u64..120).step_by(7).map(make_key).collect();
    let key_refs: Vec<&[u8]> = keys_owned.iter().map(Vec::as_slice).collect();
    let hashes: Vec<u64> = key_refs
        .iter()
        .map(|k| key_hash(idx_tree.filter_key(k)))
        .collect();
    let pending: Vec<usize> = (0..key_refs.len()).collect();
    let mut out = vec![None; key_refs.len()];
    h.get_sorted(
        &key_refs,
        &hashes,
        &pending,
        Timestamp::new(10),
        None,
        &mut out,
    )
    .unwrap();
    for (idx, &k_idx) in pending.iter().enumerate() {
        let i = (k_idx * 7) as u64;
        let expected = (!i.is_multiple_of(5)).then_some(RunValue::Owner(i + 10));
        assert_eq!(out[idx], Some((Timestamp::new(5), expected)));
    }
    // Forward and reverse cursors read values via `build_row` without allocating `cells`.
    let mut cur = RunCursor::seek(h.clone(), Seek::First).unwrap();
    let mut seen = 0u64;
    while let Some(e) = cur.entry() {
        let expected = (!seen.is_multiple_of(5)).then_some(RunValue::Owner(seen + 10));
        assert_eq!(e.value().cloned(), expected);
        cur.advance().unwrap();
        seen += 1;
    }
    assert_eq!(seen, 120);
    let mut rev = RunCursor::seek_last(h.clone(), std::ops::Bound::Unbounded).unwrap();
    let mut rev_seen = 0u64;
    while let Some(e) = rev.entry() {
        let i = 119 - rev_seen;
        let expected = (!i.is_multiple_of(5)).then_some(RunValue::Owner(i + 10));
        assert_eq!(e.value().cloned(), expected);
        rev.retreat().unwrap();
        rev_seen += 1;
    }
    assert_eq!(rev_seen, 120);
    assert_eq!(b0.charge(), base_charge, "no cells table allocated yet");

    // Calling `Block::value` populates `cells` once and reports the growth.
    assert_eq!(b0.value(1).unwrap(), Some(&RunValue::Owner(11)));
    let grown = b0.charge();
    assert!(grown > base_charge);
    assert_eq!(b0.value(0).unwrap(), None);
    assert_eq!(b0.charge(), grown, "second access adds nothing");
}

/// Format-1 `multi_point_read_columns` matches `multi_point_read_projected` across multiple
/// levels (L0 + L1 overrides, tombstones, older-schema short rows, duplicate slots, empty slots).
#[test]
fn multi_point_read_columns_entries_matches_projected_across_levels() {
    use rizzdb_core::DataType;
    use rizzdb_lsm::{Levels, multi_point_read_columns, multi_point_read_projected};

    let vfs = SimVfs::new(12);
    let cache = Arc::new(BlockCache::new(
        64 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let opts = RunOptions {
        block_bytes: 512,
        ..RunOptions::default()
    };

    // L1 base run: sequences 0..100, some with only 2 columns (older schema).
    let mut w1 = RunWriter::new(&vfs, FileId(91), Tree::Rows, TABLE, 5, opts.clone()).unwrap();
    for s in 0u64..100 {
        let r = if s.is_multiple_of(11) {
            Row::new(vec![
                Value::Int64(i64::try_from(s).unwrap()),
                Value::text(&format!("short-{s}")),
            ])
        } else {
            row(i64::try_from(s).unwrap(), &format!("base-{s}"), true)
        };
        let bytes = encode_row_value(&r);
        w1.push(&row_key(s), Timestamp::new(1), Some(&bytes))
            .unwrap();
    }
    let run1 = Arc::new(
        RunHandle::open(&vfs, &w1.finish().unwrap(), Tree::Rows, TABLE)
            .unwrap()
            .with_cache(cache.clone()),
    );

    // L0 overlay run: updates every 4th sequence and deletes every 7th sequence.
    let mut w0 = RunWriter::new(&vfs, FileId(92), Tree::Rows, TABLE, 5, opts).unwrap();
    for s in 0u64..100 {
        if s.is_multiple_of(7) {
            w0.push(&row_key(s), Timestamp::new(2), None).unwrap();
        } else if s.is_multiple_of(4) {
            let r = row(i64::try_from(s + 1000).unwrap(), &format!("l0-{s}"), true);
            let bytes = encode_row_value(&r);
            w0.push(&row_key(s), Timestamp::new(2), Some(&bytes))
                .unwrap();
        }
    }
    let run0 = Arc::new(
        RunHandle::open(&vfs, &w0.finish().unwrap(), Tree::Rows, TABLE)
            .unwrap()
            .with_cache(cache),
    );

    let levels = Levels::new(Tree::Rows, TABLE, vec![vec![run0], vec![run1]]).unwrap();

    let seqs: Vec<u64> = (0u64..105).collect();
    let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
    let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();

    for (slots, types) in [
        (
            vec![0usize, 1, 3],
            vec![DataType::Int64, DataType::Text, DataType::Bool],
        ),
        (
            vec![3usize, 0, 3],
            vec![DataType::Bool, DataType::Int64, DataType::Bool],
        ),
        (vec![], vec![]),
    ] {
        let fetch =
            multi_point_read_columns(&[], &levels, &seqs, Timestamp::new(5), &slots, &types)
                .unwrap();
        let mut expected = Vec::new();
        multi_point_read_projected(
            &[],
            &levels,
            &refs,
            Timestamp::new(5),
            Some(&slots),
            &mut expected,
        )
        .unwrap();

        let mut read_it = fetch.read.iter().peekable();
        let mut g_idx = 0usize;
        for (k, exp) in expected.iter().enumerate() {
            if fetch.gathered[k] {
                let Some((_, Some(RunValue::Row(exp_row)))) = exp else {
                    panic!("key {k} gathered but expected {exp:?}");
                };
                for (c, &slot) in slots.iter().enumerate() {
                    assert_eq!(fetch.columns[c].get(g_idx), exp_row.values()[slot]);
                }
                g_idx += 1;
            } else {
                let got = read_it.next_if(|(j, ..)| *j == k);
                match (got, exp) {
                    (None, None) => {}
                    (Some((_, t, v)), Some((et, ev))) => {
                        assert_eq!(t, et);
                        assert_eq!(v, ev);
                    }
                    other => panic!("mismatch at key {k}: {other:?}"),
                }
            }
        }
        assert!(read_it.next().is_none());
        for col in &fetch.columns {
            assert_eq!(col.len(), g_idx);
        }
    }
}
