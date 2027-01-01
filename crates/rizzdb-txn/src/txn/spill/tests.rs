use std::sync::Arc;

use rizzdb_core::{Error, Key, RowId, TableId, TxnId, Value};
use rizzdb_log::codec::Writer;
use rizzdb_log::{FilePool, SimVfs, Vfs};

use super::super::WriteOp;
use super::frame::*;
use super::runs::*;
use super::*;

#[test]
fn spill_file_roundtrips_multi_chunk_checks_crc_and_deletes_on_drop() {
    let vfs = Arc::new(SimVfs::new(4901));
    let mut sf = SpillFile::new(vfs.clone(), 0x1234_5678_9abc_def0, 7).with_buffer_limit(1024);
    assert!(rizzdb_log::checkpoint::is_query_spill_name(sf.file_name()));
    assert!(sf.is_empty());

    let expected: Vec<Vec<Value>> = (0..250_i64)
        .map(|i| {
            vec![
                Value::Int64(i),
                if i % 5 == 0 {
                    Value::Null
                } else {
                    Value::text(&format!("payload-{i:04}-{}", "x".repeat(32)))
                },
                Value::float(i as f64 * 0.25),
                Value::Bool(i % 2 == 0),
            ]
        })
        .collect();
    for row in &expected {
        sf.append_row(row).unwrap();
    }
    sf.finish_write().unwrap();
    assert_eq!(sf.row_count(), expected.len() as u64);
    assert!(sf.bytes_written() > 2048);

    let name = sf.file_name().to_owned();
    assert!(vfs.list().unwrap().contains(&name));

    // Streaming read matches row-for-row.
    let mut r = sf.reader().unwrap();
    let mut got = Vec::new();
    while let Some(row) = r.next_row().unwrap() {
        got.push(row);
    }
    assert_eq!(got, expected);

    let orig = vfs.open_read(&name).unwrap().read_all().unwrap();
    assert_eq!(&orig[0..SPILL_MAGIC_LEN], &QUERY_SPILL_MAGIC);

    let rewrite = |bytes: &[u8]| {
        sf.pool.forget_named(&name);
        vfs.remove(&name).unwrap();
        let mut f = vfs.create(&name).unwrap();
        f.append(bytes).unwrap();
    };

    // 1. Corrupt magic header rejected at reader open.
    drop(r);
    let mut bad_magic = orig.clone();
    bad_magic[2] ^= 0x01;
    rewrite(&bad_magic);
    let err = sf.reader().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("magic")),
        "expected magic error, got {err:?}"
    );

    // 2. Flip 1 bit in row_count header field -> caught by header-inclusive CRC.
    let mut bad_row_count = orig.clone();
    bad_row_count[SPILL_MAGIC_LEN + 8] ^= 0x01;
    rewrite(&bad_row_count);
    let mut r_rc = sf.reader().unwrap();
    let err = r_rc.next_row().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC")),
        "expected CRC error on row_count flip, got {err:?}"
    );
    drop(r_rc);

    // 3. Flip 1 bit in the first chunk payload -> caught by CRC.
    let mut bad_payload = orig;
    bad_payload[SPILL_MAGIC_LEN + QUERY_SPILL_CHUNK_HDR + 4] ^= 0x08;
    rewrite(&bad_payload);
    let mut r_bad = sf.reader().unwrap();
    let err = r_bad.next_row().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC")),
        "expected CRC error, got {err:?}"
    );
    drop(r_bad);

    // Dropping SpillFile removes the backing VFS file.
    drop(sf);
    assert!(!vfs.list().unwrap().contains(&name));
}

#[test]
fn spill_file_releases_oversized_write_buffer_after_flush() {
    let vfs = Arc::new(SimVfs::new(4912));
    let mut sf = SpillFile::new(vfs, 0x1234_5678_9abc_def1, 1).with_buffer_limit(4 * 1024);
    let wide = vec![Value::Int64(1), Value::text(&"w".repeat(128 * 1024))];
    sf.append_row(&wide).unwrap();
    // Oversized chunk auto-flushed and dropped its backing Vec instead of retaining 128 KiB+.
    let cap = std::mem::replace(&mut sf.buf, Writer::new())
        .into_bytes()
        .capacity();
    assert_eq!(cap, 0, "oversized spill write buffer capacity was retained");
    sf.finish_write().unwrap();
    let mut r = sf.reader().unwrap();
    assert_eq!(r.next_row().unwrap().as_deref(), Some(wide.as_slice()));
    assert_eq!(r.next_row().unwrap(), None);
}

#[test]
fn id_and_row_spill_buffers_detect_crc32c_bit_flip() {
    let vfs = Arc::new(SimVfs::new(0x47C4_C2C1));
    let pool = Arc::new(FilePool::new(vfs.clone(), 4));
    let mem = rizzdb_core::MemoryManager::new(16 << 20);

    // 1. IdSpillBuffer bit flip detected via CRC-32C.
    let mut ids = IdSpillBuffer::new(pool.clone(), TxnId::new(1), 1, 1024, mem.clone());
    let batch: Vec<RowId> = (0..1200_u64).map(RowId::new).collect();
    ids.push_slice(&batch).unwrap();
    let id_file = ids.file_name.clone();
    let mut raw = vfs.open_read(&id_file).unwrap().read_all().unwrap();
    assert_eq!(&raw[0..SPILL_MAGIC_LEN], &TXN_SPILL_MAGIC);
    raw[SPILL_MAGIC_LEN + SPILL_FRAME_HDR + 3] ^= 0x10;
    vfs.remove(&id_file).unwrap();
    {
        let mut f = vfs.create(&id_file).unwrap();
        f.append(&raw).unwrap();
    }
    let err = ids.for_each_chunk(64, |_| Ok(())).unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC-32C")),
        "expected CRC-32C error for IdSpillBuffer, got {err:?}"
    );

    // 2. RowSpillBuffer bit flip detected via CRC-32C.
    let mut rows = RowSpillBuffer::new(pool, TxnId::new(1), 2, 64 * 1024, mem);
    let pad = "x".repeat(1024);
    for i in 0..80_i64 {
        rows.push(vec![Value::Int64(i), Value::text(&pad)]).unwrap();
    }
    let row_file = rows.file_name.clone();
    let mut raw = vfs.open_read(&row_file).unwrap().read_all().unwrap();
    assert_eq!(&raw[0..SPILL_MAGIC_LEN], &TXN_SPILL_MAGIC);
    raw[SPILL_MAGIC_LEN + SPILL_FRAME_HDR + 5] ^= 0x04;
    vfs.remove(&row_file).unwrap();
    {
        let mut f = vfs.create(&row_file).unwrap();
        f.append(&raw).unwrap();
    }
    let err = rows.for_each_row(|_| Ok(())).unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC-32C")),
        "expected CRC-32C error for RowSpillBuffer, got {err:?}"
    );
}

#[test]
fn spill_writers_poison_after_failed_append() {
    let vfs = Arc::new(SimVfs::new(0x5B11_BAD1));
    let mut sf = SpillFile::new(vfs.clone(), 0x77, 1).with_buffer_limit(1024);
    let wide = vec![Value::Int64(1), Value::text(&"a".repeat(2048))];
    sf.append_row(&wide).unwrap(); // creates file & flushes chunk 1
    vfs.fail_writes(1.0);
    let err = sf.append_row(&wide).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "expected Io, got {err:?}");
    vfs.clear_faults();
    // Subsequent writes, finish_write, and reader must remain poisoned.
    let err = sf.append_row(&[Value::Int64(2)]).unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned error, got {err:?}"
    );
    let err = sf.finish_write().unwrap_err();
    assert!(matches!(err, Error::Io(ref io) if io.message.contains("poisoned")));
    let err = sf.reader().unwrap_err();
    assert!(matches!(err, Error::Io(ref io) if io.message.contains("poisoned")));

    // SpillFrameWriter also poisons directly after a failed write_frame.
    let mut fw =
        SpillFrameWriter::create(vfs.as_ref(), "txn-spill-poison.tmp", &TXN_SPILL_MAGIC).unwrap();
    vfs.fail_writes(1.0);
    assert!(fw.write_frame(b"payload").is_err());
    vfs.clear_faults();
    let err = fw.write_frame(b"more").unwrap_err();
    assert!(matches!(err, Error::Io(ref io) if io.message.contains("poisoned")));
    drop(fw);
    let _ = vfs.remove("txn-spill-poison.tmp");
}

#[test]
fn many_spill_files_share_bounded_file_pool_fd_cap() {
    let vfs = Arc::new(SimVfs::new(0x5B11_00FD));
    let pool = Arc::new(FilePool::new(vfs.clone(), 2));
    let mut files = Vec::new();
    for i in 0..8u32 {
        let mut sf = SpillFile::with_pool(Arc::clone(&pool), 99, i).with_buffer_limit(1024);
        for r in 0..40i64 {
            sf.append_row(&[
                Value::Int64(i64::from(i) * 100 + r),
                Value::text(&"a".repeat(64)),
            ])
            .unwrap();
        }
        sf.finish_write().unwrap();
        files.push(sf);
    }
    let mut readers: Vec<SpillReader> = files.iter().map(|f| f.reader().unwrap()).collect();
    // Round-robin reading across all 8 spill readers simultaneously must stay <= pool cap=2.
    for r in 0..40i64 {
        for (i, reader) in readers.iter_mut().enumerate() {
            let row = reader.next_row().unwrap().expect("row present");
            assert_eq!(row[0], Value::Int64((i as i64) * 100 + r));
            assert!(
                pool.stats().open <= 2,
                "open spill FDs exceeded pool cap=2: {:?}",
                pool.stats()
            );
        }
    }
    for reader in &mut readers {
        assert_eq!(reader.next_row().unwrap(), None);
    }
    assert!(
        pool.stats().evictions > 0,
        "expected LRU evictions: {:?}",
        pool.stats()
    );
    drop(readers);
    drop(files);
    assert_eq!(
        pool.stats().open,
        0,
        "Drop must forget all spill files from pool"
    );
}

#[test]
fn id_and_row_spill_buffers_clean_up_tmp_file_on_first_flush_error() {
    let vfs = Arc::new(SimVfs::new(0x5B11_E001));
    vfs.fail_writes(1.0);
    let pool = Arc::new(FilePool::new(vfs.clone(), 4));
    let mem = rizzdb_core::MemoryManager::unlimited();

    {
        let mut ids =
            IdSpillBuffer::new(Arc::clone(&pool), TxnId::new(7), 1, 8192, Arc::clone(&mem));
        let batch: Vec<RowId> = (0..2048u64).map(RowId::new).collect();
        assert!(
            ids.push_slice(&batch).is_err(),
            "first flush must fail under fail_writes(1.0)"
        );
    }
    assert!(
        vfs.list().unwrap().is_empty(),
        "IdSpillBuffer Drop must remove created .tmp file after first-flush error"
    );

    {
        let mut rows = RowSpillBuffer::new(pool, TxnId::new(7), 2, 64 * 1024, mem);
        let pad = "p".repeat(1024);
        let mut failed = false;
        for i in 0..128i64 {
            if rows.push(vec![Value::Int64(i), Value::text(&pad)]).is_err() {
                failed = true;
                break;
            }
        }
        assert!(
            failed,
            "RowSpillBuffer first flush must fail under fail_writes(1.0)"
        );
    }
    assert!(
        vfs.list().unwrap().is_empty(),
        "RowSpillBuffer Drop must remove created .tmp file after first-flush error"
    );
}

#[test]
fn id_and_row_spill_buffers_poison_after_failed_flush() {
    let vfs = Arc::new(SimVfs::new(0x5B11_BAD2));
    let pool = Arc::new(FilePool::new(vfs.clone(), 4));
    let mem = rizzdb_core::MemoryManager::unlimited();

    // 1. IdSpillBuffer poisons on a failed flush and rejects subsequent push & drain even
    // after faults clear.
    let mut ids = IdSpillBuffer::new(
        Arc::clone(&pool),
        TxnId::new(8),
        1,
        8 * 1024,
        Arc::clone(&mem),
    );
    let batch: Vec<RowId> = (0..1200u64).map(RowId::new).collect();
    ids.push_slice(&batch).unwrap(); // first flush creates file cleanly
    vfs.fail_writes(1.0);
    assert!(matches!(ids.push_slice(&batch), Err(Error::Io(_))));
    vfs.clear_faults();
    let err = ids.push_slice(&[RowId::new(9999)]).unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned error on IdSpillBuffer::push_slice, got {err:?}"
    );
    let err = ids.for_each_chunk(64, |_| Ok(())).unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned error on IdSpillBuffer::for_each_chunk, got {err:?}"
    );

    // 2. RowSpillBuffer poisons on a failed flush and rejects subsequent push & drain even
    // after faults clear.
    let mut rows = RowSpillBuffer::new(pool, TxnId::new(8), 2, 64 * 1024, mem);
    let pad = "q".repeat(1024);
    for i in 0..80i64 {
        rows.push(vec![Value::Int64(i), Value::text(&pad)]).unwrap();
    }
    vfs.fail_writes(1.0);
    let mut failed = false;
    for i in 80..200i64 {
        if rows.push(vec![Value::Int64(i), Value::text(&pad)]).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "second RowSpillBuffer flush must fail");
    vfs.clear_faults();
    let err = rows.push(vec![Value::Int64(999)]).unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned error on RowSpillBuffer::push, got {err:?}"
    );
    let err = rows.for_each_row(|_| Ok(())).unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned error on RowSpillBuffer::for_each_row, got {err:?}"
    );
}

#[test]
fn spill_run_and_key_run_validate_magic_on_nonzero_start_block_and_header_crc() {
    let vfs = Arc::new(SimVfs::new(0x5B11_C0DE));
    let pool = Arc::new(FilePool::new(vfs.clone(), 4));

    // Build a multi-block SpillRun where Table 2 starts at a block > 0.
    let big_row = rizzdb_core::Row::new(vec![Value::text(&"r".repeat(2048))]);
    let mut write_entries = Vec::new();
    for seq in 0..80u64 {
        write_entries.push((
            TableId::new(1),
            RowId::new(seq),
            WriteOp::Insert(big_row.clone()),
        ));
    }
    write_entries.push((
        TableId::new(2),
        RowId::new(1),
        WriteOp::Insert(rizzdb_core::Row::new(vec![Value::Int64(42)])),
    ));
    let run = SpillRun::write_from_iter(
        vfs.as_ref(),
        "txn-spill-run-test.tmp".to_owned(),
        write_entries.into_iter().map(Ok),
    )
    .unwrap();
    assert!(
        run.blocks.len() >= 3,
        "expected >=3 blocks in SpillRun, got {} blocks",
        run.blocks.len()
    );

    let orig = vfs.open_read(&run.file).unwrap().read_all().unwrap();
    assert_eq!(&orig[0..SPILL_MAGIC_LEN], &TXN_SPILL_MAGIC);

    // Clean cursor_for_table(2) seeks past block 0 and reads the Table 2 row.
    let mut c = run.cursor_for_table(&pool, TableId::new(2));
    assert!(
        c.next_block > 0,
        "expected cursor_for_table(2) to start at a non-zero block, got {}",
        c.next_block
    );
    let item = c.next_item().unwrap().expect("table 2 item");
    assert_eq!((item.0, item.1), (TableId::new(2), RowId::new(1)));
    assert!(c.next_item().unwrap().is_none());

    let rewrite = |name: &str, bytes: &[u8]| {
        pool.forget_named(name);
        vfs.remove(name).unwrap();
        let mut f = vfs.create(name).unwrap();
        f.append(bytes).unwrap();
    };

    // 1. Corrupt magic byte -> rejected by cursor_for_table (start_block > 0) and get.
    let mut bad_magic = orig.clone();
    bad_magic[0] ^= 0x01;
    rewrite(&run.file, &bad_magic);
    let err = run
        .cursor_for_table(&pool, TableId::new(2))
        .next_item()
        .unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("magic")),
        "expected magic error on cursor_for_table(2), got {err:?}"
    );
    let err = run.get(&pool, TableId::new(2), RowId::new(1)).unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("magic")),
        "expected magic error on SpillRun::get, got {err:?}"
    );

    // 2. Corrupt block header length -> rejected by read_crc_block_exact.
    let mut bad_len = orig.clone();
    bad_len[SPILL_MAGIC_LEN] ^= 0x01;
    rewrite(&run.file, &bad_len);
    let err = run.cursor(&pool).next_item().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(_)),
        "expected StorageCorrupted on length header flip, got {err:?}"
    );

    // 3. Corrupt block payload -> rejected by CRC-32C.
    let mut bad_payload = orig;
    bad_payload[SPILL_MAGIC_LEN + SPILL_FRAME_HDR] ^= 0x80;
    rewrite(&run.file, &bad_payload);
    let err = run.cursor(&pool).next_item().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC-32C")),
        "expected CRC-32C error on SpillRun payload flip, got {err:?}"
    );

    // 4. KeySpillRun validates magic and CRC-32C on both cursor and point get.
    let key_entries = vec![
        (TableId::new(1), Key::from_bytes(b"a"), 1u32, RowId::new(1)),
        (TableId::new(1), Key::from_bytes(b"b"), 2u32, RowId::new(2)),
    ];
    let krun = KeySpillRun::write_from_sorted(
        vfs.as_ref(),
        "txn-spill-key-test.tmp".to_owned(),
        key_entries.into_iter().map(Ok),
    )
    .unwrap();
    let korig = vfs.open_read(&krun.file).unwrap().read_all().unwrap();
    assert_eq!(&korig[0..SPILL_MAGIC_LEN], &TXN_SPILL_MAGIC);

    let mut kbad_magic = korig.clone();
    kbad_magic[7] ^= 0x01;
    rewrite(&krun.file, &kbad_magic);
    let err = krun.cursor(&pool).next_item().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("magic")),
        "expected magic error on KeySpillRun::cursor, got {err:?}"
    );
    let err = krun
        .get(&pool, TableId::new(1), &Key::from_bytes(b"a"))
        .unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("magic")),
        "expected magic error on KeySpillRun::get, got {err:?}"
    );

    let mut kbad_payload = korig;
    kbad_payload[SPILL_MAGIC_LEN + SPILL_FRAME_HDR] ^= 0x04;
    rewrite(&krun.file, &kbad_payload);
    let err = krun.cursor(&pool).next_item().unwrap_err();
    assert!(
        matches!(err, Error::StorageCorrupted(ref c) if c.reason.contains("CRC-32C")),
        "expected CRC-32C error on KeySpillRun payload flip, got {err:?}"
    );

    let _ = vfs.remove(&run.file);
    let _ = vfs.remove(&krun.file);
}

#[test]
fn spill_segment_multi_segment_and_metered_reader_budget() {
    use rizzdb_core::ctx::{Reservation, Resources};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TightRes {
        budget: usize,
        used: AtomicUsize,
    }
    impl Resources for TightRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
                    budget: self.budget,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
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
        fn enum_def(&self, _id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let vfs = Arc::new(SimVfs::new(4999));
    let pool = Arc::new(FilePool::new(vfs.clone(), 2));
    let mut sf = SpillFile::with_pool(pool, 0xABCD_0001, 1).with_buffer_limit(256);

    // Segment 0: 12 rows.
    for i in 0..12_i64 {
        sf.append_row(&[Value::Int64(i), Value::text(&format!("base-{i}"))])
            .unwrap();
    }
    let seg0 = sf.finish_segment().unwrap();
    assert_eq!(seg0.row_count(), 12);

    // Segment 1: empty segment.
    let seg1 = sf.finish_segment().unwrap();
    assert!(seg1.is_empty());
    assert!(seg1.reader().unwrap().next_row().unwrap().is_none());

    // Stream seg0 WHILE appending seg2 into the exact same SpillFile.
    let mut r0 = seg0.reader().unwrap();
    let mut seen0 = Vec::new();
    while let Some(row) = r0.next_row().unwrap() {
        let idx = row[0].as_i64().unwrap();
        seen0.push(idx);
        sf.append_row(&[Value::Int64(idx * 10)]).unwrap();
    }
    assert_eq!(seen0, (0..12_i64).collect::<Vec<_>>());
    let seg2 = sf.finish_segment().unwrap();
    assert_eq!(seg2.row_count(), 12);

    // Switch chunk cap and verify metered reader respects budget & releases cleanly on drain.
    sf.set_buffer_limit(512);
    for i in 0..8_i64 {
        sf.append_row(&[Value::text(&"z".repeat(120)), Value::Int64(i)])
            .unwrap();
    }
    let seg3 = sf.finish_segment().unwrap();
    sf.finish_write().unwrap();

    // Tight budget below one chunk fails with MemoryBudgetExceeded and leaks 0 bytes.
    let tiny = TightRes {
        budget: 64,
        used: AtomicUsize::new(0),
    };
    {
        let mut guard = Reservation::new(&tiny);
        let mut r3 = seg3.reader().unwrap();
        let err = r3.next_row_metered(&mut guard).unwrap_err();
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
    }
    assert_eq!(tiny.used.load(Ordering::Relaxed), 0);

    // Adequate budget reads all segments cleanly and releases chunk reservations on drain.
    let ample = TightRes {
        budget: 64 * 1024,
        used: AtomicUsize::new(0),
    };
    {
        let mut guard = Reservation::new(&ample);
        let mut r2 = seg2.reader().unwrap();
        let mut vals2 = Vec::new();
        while let Some(row) = r2.next_row_metered(&mut guard).unwrap() {
            vals2.push(row[0].as_i64().unwrap());
        }
        assert_eq!(vals2, (0..12_i64).map(|i| i * 10).collect::<Vec<_>>());
        assert_eq!(guard.bytes(), 0);
    }
    assert_eq!(ample.used.load(Ordering::Relaxed), 0);
}
