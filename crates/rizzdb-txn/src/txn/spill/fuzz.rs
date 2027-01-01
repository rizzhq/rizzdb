//! Fuzz entrypoints and seed corpus for transaction and operator spill formats.

use std::sync::Arc;

use rizzdb_core::{ColumnId, Key, RowId, TableId, Timestamp};
use rizzdb_log::codec::{Reader, Writer, get_row};
use rizzdb_log::{FilePool, Vfs};

use super::super::WriteOp;
use super::frame::{
    QUERY_SPILL_CHUNK_HDR, QUERY_SPILL_MAGIC, SPILL_FRAME_HDR, SPILL_MAGIC_LEN, TXN_SPILL_MAGIC,
    check_spill_magic, decode_key_entry, decode_write_entry, encode_key_entry, encode_write_entry,
    query_spill_chunk_crc, read_crc_frame_seq, spill_frame_crc,
};
use super::query_buffers::{SpillFile, SpillReader};

/// Fuzzing entrypoint for operator [`SpillFile`]/[`SpillReader`] chunks and transaction write-set
/// [`decode_write_entry`]/[`decode_key_entry`] spill records (`ADR-0080`, `ADR-0081`).
#[cfg(feature = "testing")]
pub(crate) fn fuzz_spill_bytes_inner(data: &[u8]) {
    const MAX_LEN: usize = 256 * 1024;
    let data = &data[..data.len().min(MAX_LEN)];

    // 1. Direct write-set and own-keys spill entry decoders (loop until EOF or error).
    {
        let mut r = Reader::new(data);
        let mut steps = 0usize;
        while r.remaining() > 0 && steps < 1024 {
            let before = r.remaining();
            if decode_write_entry(&mut r).is_err() || r.remaining() == before {
                break;
            }
            steps += 1;
        }
    }
    {
        let mut r = Reader::new(data);
        let mut steps = 0usize;
        while r.remaining() > 0 && steps < 1024 {
            let before = r.remaining();
            if decode_key_entry(&mut r).is_err() || r.remaining() == before {
                break;
            }
            steps += 1;
        }
    }

    // 2. Operator SpillReader over raw bytes and over a CRC-recomputed single-chunk copy.
    let run_reader = |bytes: &[u8]| {
        let vfs = Arc::new(rizzdb_log::SimVfs::new(0x5B11_0001));
        let name = "query-spill-0000000000000001-00000001.tmp";
        let Ok(mut f) = vfs.create(name) else {
            return;
        };
        if f.append(bytes).is_err() || f.sync().is_err() {
            return;
        }
        drop(f);
        let pool = Arc::new(FilePool::new(vfs, 4));
        if let Ok(rf) = pool.get_named(name)
            && check_spill_magic(rf.as_ref(), name, &QUERY_SPILL_MAGIC).is_err()
        {
            return;
        }
        let mut reader = SpillReader {
            pool: Some(pool),
            file_name: name.to_owned(),
            offset: SPILL_MAGIC_LEN as u64,
            total: bytes.len() as u64,
            chunk_rows: std::collections::VecDeque::new(),
            chunk_held: 0,
        };
        for _ in 0..4096 {
            match reader.next_row() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    };

    run_reader(data);
    if data.len() >= SPILL_MAGIC_LEN + QUERY_SPILL_CHUNK_HDR {
        let mut patched = data.to_vec();
        patched[0..SPILL_MAGIC_LEN].copy_from_slice(&QUERY_SPILL_MAGIC);
        let payload_off = SPILL_MAGIC_LEN + QUERY_SPILL_CHUNK_HDR;
        let payload_len = (patched.len() - payload_off) as u32;
        let row_count = u32::from_le_bytes(
            patched[SPILL_MAGIC_LEN + 8..SPILL_MAGIC_LEN + 12]
                .try_into()
                .expect("4"),
        );
        let crc = query_spill_chunk_crc(payload_len, row_count, &patched[payload_off..]);
        patched[SPILL_MAGIC_LEN..SPILL_MAGIC_LEN + 4].copy_from_slice(&payload_len.to_le_bytes());
        patched[SPILL_MAGIC_LEN + 4..SPILL_MAGIC_LEN + 8].copy_from_slice(&crc.to_le_bytes());
        run_reader(&patched);
    }

    // 3. Framed CRC-32C spill blocks (`SpillRun` / `KeySpillRun` / `IdSpillBuffer` / `RowSpillBuffer`).
    let run_crc_frame = |bytes: &[u8]| {
        let vfs = Arc::new(rizzdb_log::SimVfs::new(0x5B11_0002));
        let name = "txn-spill-fuzz.tmp";
        let Ok(mut f) = vfs.create(name) else {
            return;
        };
        if f.append(bytes).is_err() || f.sync().is_err() {
            return;
        }
        drop(f);
        let Ok(rf) = vfs.open_read(name) else {
            return;
        };
        if check_spill_magic(rf.as_ref(), name, &TXN_SPILL_MAGIC).is_err() {
            return;
        }
        let total = bytes.len() as u64;
        let mut offset = SPILL_MAGIC_LEN as u64;
        for _ in 0..256 {
            if offset >= total {
                break;
            }
            match read_crc_frame_seq(rf.as_ref(), name, offset, total) {
                Ok((frame, next)) => {
                    let mut r = Reader::new(&frame);
                    let _ = get_row(&mut r);
                    offset = next;
                }
                Err(_) => break,
            }
        }
    };
    run_crc_frame(data);
    if data.len() >= SPILL_MAGIC_LEN + SPILL_FRAME_HDR {
        let mut patched = data.to_vec();
        patched[0..SPILL_MAGIC_LEN].copy_from_slice(&TXN_SPILL_MAGIC);
        let payload_off = SPILL_MAGIC_LEN + SPILL_FRAME_HDR;
        let payload_len = (patched.len() - payload_off) as u32;
        let crc = spill_frame_crc(payload_len, &patched[payload_off..]);
        patched[SPILL_MAGIC_LEN..SPILL_MAGIC_LEN + 4].copy_from_slice(&payload_len.to_le_bytes());
        patched[SPILL_MAGIC_LEN + 4..SPILL_MAGIC_LEN + 8].copy_from_slice(&crc.to_le_bytes());
        run_crc_frame(&patched);
    }
}

/// Builds valid baseline seeds for operator [`SpillFile`] chunks, write-set [`SpillRun`] entries,
/// and own-keys [`KeySpillRun`] entries.
#[cfg(feature = "testing")]
pub(crate) fn seed_corpus_spill_inner() -> Vec<(&'static str, Vec<u8>)> {
    use rizzdb_core::{Json, Row, Value};

    // 1. Valid multi-type operator SpillFile (2 chunks).
    let vfs = Arc::new(rizzdb_log::SimVfs::new(0x5B11_5EED));
    let mut sf =
        SpillFile::with_pool(Arc::new(FilePool::new(vfs.clone(), 16)), 1, 1).with_buffer_limit(256);
    let rows = [
        vec![
            Value::Int64(42),
            Value::text("alpha"),
            Value::float(3.5),
            Value::Bool(true),
            Value::Null,
        ],
        vec![
            Value::Int64(-7),
            Value::Json(Json::parse(r#"{"k":"v","n":12}"#).expect("valid json")),
            Value::Bytes(Arc::from(&[0xDE, 0xAD, 0xBE, 0xEF][..])),
            rizzdb_core::DataType::decimal(10, 2)
                .expect("valid decimal type")
                .parse_value("123.45")
                .expect("valid decimal"),
            rizzdb_core::DataType::from_sql_name("DATE")
                .expect("DATE type")
                .parse_value("2022-01-09")
                .expect("valid date"),
        ],
        vec![
            Value::Int64(99),
            Value::text(&"wide-spill-row-".repeat(20)),
            rizzdb_core::DataType::from_sql_name("TIMESTAMP")
                .expect("TIMESTAMP type")
                .parse_value("2023-11-14 22:13:20")
                .expect("valid timestamp"),
            Value::Bool(false),
            Value::Null,
        ],
    ];
    for row in &rows {
        sf.append_row(row).expect("append spill seed row");
    }
    sf.finish_write().expect("finish spill seed");
    let query_spill_bytes = vfs
        .open_read(sf.file_name())
        .expect("open spill seed")
        .read_all()
        .expect("read spill seed");
    drop(sf);

    // 2. Valid transaction write-set spill entries covering every WriteOp variant.
    let mut w_ops = Writer::new();
    let sample_row = Row::new(vec![Value::Int64(1), Value::text("hello")]);
    encode_write_entry(
        &mut w_ops,
        TableId::new(1),
        RowId::new(1),
        &WriteOp::Insert(sample_row.clone()),
    );
    encode_write_entry(
        &mut w_ops,
        TableId::new(1),
        RowId::new(2),
        &WriteOp::Update(sample_row.clone(), 64),
    );
    encode_write_entry(
        &mut w_ops,
        TableId::new(1),
        RowId::new(3),
        &WriteOp::Delete(Some(Key::from_bytes(b"pk-3")), 32),
    );
    encode_write_entry(
        &mut w_ops,
        TableId::new(1),
        RowId::new(4),
        &WriteOp::Patch(sample_row, vec![ColumnId::new(1)], 48, Timestamp::new(7)),
    );
    encode_write_entry(
        &mut w_ops,
        TableId::new(1),
        RowId::new(5),
        &WriteOp::Cancelled,
    );

    // 3. Valid transaction own-keys spill entries.
    let mut w_keys = Writer::new();
    encode_key_entry(
        &mut w_keys,
        TableId::new(1),
        &Key::from_bytes(b"k001"),
        1,
        RowId::new(1),
    );
    encode_key_entry(
        &mut w_keys,
        TableId::new(1),
        &Key::from_bytes(b"k002"),
        2,
        RowId::new(2),
    );

    // 4. Regression seed for bounded row_count check (huge row_count with empty payload).
    let mut bomb = vec![0u8; SPILL_MAGIC_LEN + QUERY_SPILL_CHUNK_HDR];
    let empty_crc = query_spill_chunk_crc(0, u32::MAX, &[]);
    bomb[0..SPILL_MAGIC_LEN].copy_from_slice(&QUERY_SPILL_MAGIC);
    bomb[SPILL_MAGIC_LEN..SPILL_MAGIC_LEN + 4].copy_from_slice(&0u32.to_le_bytes());
    bomb[SPILL_MAGIC_LEN + 4..SPILL_MAGIC_LEN + 8].copy_from_slice(&empty_crc.to_le_bytes());
    bomb[SPILL_MAGIC_LEN + 8..SPILL_MAGIC_LEN + 12].copy_from_slice(&u32::MAX.to_le_bytes());

    vec![
        ("query_spill_multi_chunk", query_spill_bytes),
        ("txn_write_set_entries", w_ops.into_bytes()),
        ("txn_own_key_entries", w_keys.into_bytes()),
        ("query_spill_row_count_bomb", bomb),
    ]
}
