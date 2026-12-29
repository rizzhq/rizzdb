//! Private disk-backed spilled write set for large transactions (`ADR-0081`).
//!
//! When a transaction's in-memory write set exceeds `EngineConfig::write_set_spill_bytes`, its
//! sorted `(TableId, RowId) -> WriteOp` map and `own_keys` map are flushed to private sorted
//! block files (`txn-spill-<txn_id:016x>-<seq:08x>.tmp`) on the engine's [`Vfs`]. Reads inside
//! the transaction merge in-memory writes and private runs newest-first. More than
//! [`MAX_SPILL_RUNS`] runs are merged into one. Dropping [`SpilledWriteSet`] deletes all private
//! files, and crash recovery deletes any leftovers via `is_txn_spill_name`.

use rizzdb_core::FxMap;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, Key, Result, RowId, TableId, Timestamp, TxnId};
use rizzdb_log::codec::{Reader, Writer, get_row, get_row_id, put_row, put_row_id};
use rizzdb_log::{FilePool, Vfs};

use super::WriteOp;

/// Target uncompressed block size for private spill runs (64 KiB).
const SPILL_BLOCK_BYTES: usize = 64 * 1024;

/// Maximum private runs kept before merging into a single sorted run (`ADR-0081`).
const MAX_SPILL_RUNS: usize = 8;

fn spill_filename(txn_id: TxnId, seq: u32) -> String {
    format!("txn-spill-{:016x}-{seq:08x}.tmp", txn_id.get())
}

fn spill_corrupt(file: &str, offset: u64, reason: impl std::fmt::Display) -> Error {
    Error::StorageCorrupted {
        file: file.to_owned(),
        offset,
        reason: reason.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpillDecodeError {
    Codec(rizzdb_log::codec::CodecError),
    InvalidDeleteKeyTag(u8),
    InvalidWriteOpTag(u8),
}

impl From<rizzdb_log::codec::CodecError> for SpillDecodeError {
    fn from(err: rizzdb_log::codec::CodecError) -> Self {
        Self::Codec(err)
    }
}

impl std::fmt::Display for SpillDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Codec(err) => std::fmt::Display::fmt(err, f),
            Self::InvalidDeleteKeyTag(t) => write!(f, "invalid delete key tag {t}"),
            Self::InvalidWriteOpTag(t) => write!(f, "invalid write-op tag {t}"),
        }
    }
}

fn encode_write_entry(w: &mut Writer, table: TableId, id: RowId, op: &WriteOp) {
    w.u32(table.get());
    put_row_id(w, id);
    match op {
        WriteOp::Insert(row) => {
            w.u8(0);
            put_row(w, row);
        }
        WriteOp::Update(row, prev_len) => {
            w.u8(1);
            w.u32(*prev_len);
            put_row(w, row);
        }
        WriteOp::Delete(key, prev_len) => {
            w.u8(2);
            w.u32(*prev_len);
            match key {
                Some(k) => {
                    w.u8(1);
                    w.len(k.as_bytes().len());
                    w.raw(k.as_bytes());
                }
                None => w.u8(0),
            }
        }
        WriteOp::Patch(row, changed, prev_len, base_ts) => {
            w.u8(3);
            w.u32(*prev_len);
            w.u64(base_ts.get());
            w.len(changed.len());
            for c in changed {
                w.u16(c.get());
            }
            put_row(w, row);
        }
        WriteOp::Cancelled => {
            w.u8(4);
        }
    }
}

fn decode_write_entry(
    r: &mut Reader<'_>,
) -> std::result::Result<(TableId, RowId, WriteOp), SpillDecodeError> {
    let table = TableId::new(r.u32()?);
    let id = get_row_id(r)?;
    let op = match r.u8()? {
        0 => WriteOp::Insert(get_row(r)?),
        1 => {
            let prev_len = r.u32()?;
            WriteOp::Update(get_row(r)?, prev_len)
        }
        2 => {
            let prev_len = r.u32()?;
            let key = match r.u8()? {
                0 => None,
                1 => {
                    let len = r.u32()? as usize;
                    Some(Key::from_bytes(r.bytes(len)?))
                }
                t => return Err(SpillDecodeError::InvalidDeleteKeyTag(t)),
            };
            WriteOp::Delete(key, prev_len)
        }
        3 => {
            let prev_len = r.u32()?;
            let base_ts = Timestamp::new(r.u64()?);
            let n = r.count(2)?;
            let mut changed = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                changed.push(ColumnId::new(r.u16()?));
            }
            let row = get_row(r)?;
            WriteOp::Patch(row, changed, prev_len, base_ts)
        }
        4 => WriteOp::Cancelled,
        t => return Err(SpillDecodeError::InvalidWriteOpTag(t)),
    };
    Ok((table, id, op))
}

fn encode_key_entry(w: &mut Writer, table: TableId, key: &Key, count: u32, row_id: RowId) {
    w.u32(table.get());
    w.len(key.as_bytes().len());
    w.raw(key.as_bytes());
    w.u32(count);
    put_row_id(w, row_id);
}

fn decode_key_entry(
    r: &mut Reader<'_>,
) -> std::result::Result<(TableId, Key, u32, RowId), SpillDecodeError> {
    let table = TableId::new(r.u32()?);
    let len = r.u32()? as usize;
    let key = Key::from_bytes(r.bytes(len)?);
    let count = r.u32()?;
    let row_id = get_row_id(r)?;
    Ok((table, key, count, row_id))
}

/// One sorted private spill file of `(TableId, RowId) -> WriteOp` blocks.
#[derive(Debug)]
struct SpillRun {
    file: String,
    /// Sparse index: `(first_key_in_block, byte_offset, byte_len)`.
    blocks: Vec<((TableId, RowId), u64, u32)>,
    /// Largest `(TableId, RowId)` in this run (`None` iff empty).
    last_key: Option<(TableId, RowId)>,
    /// Distinct tables present in this run (for exact recomputation on savepoint truncate).
    tables: std::collections::BTreeSet<TableId>,
    /// Total file size in bytes.
    bytes: u64,
}

/// 8-byte `ADR-0053` magic header for transaction spill files (`SpillRun`, `KeySpillRun`,
/// `IdSpillBuffer`, `RowSpillBuffer`).
const TXN_SPILL_MAGIC: [u8; 8] = *b"RZSPLT\0\x01";
/// 8-byte `ADR-0053` magic header for query operator spill files (`SpillFile`).
const QUERY_SPILL_MAGIC: [u8; 8] = *b"RZSPLQ\0\x01";
/// Byte length of every spill file's `RZ*` header magic.
const SPILL_MAGIC_LEN: usize = 8;
/// Header length per CRC-32C framed spill block: `[payload_len: u32 LE][crc32c: u32 LE]`.
const SPILL_FRAME_HDR: usize = 8;

const _: () = assert!(TXN_SPILL_MAGIC[0] == b'R' && TXN_SPILL_MAGIC[1] == b'Z');
const _: () = assert!(QUERY_SPILL_MAGIC[0] == b'R' && QUERY_SPILL_MAGIC[1] == b'Z');
const _: () = assert!(TXN_SPILL_MAGIC.len() == SPILL_MAGIC_LEN);
const _: () = assert!(QUERY_SPILL_MAGIC.len() == SPILL_MAGIC_LEN);

#[inline]
fn spill_frame_crc(len: u32, payload: &[u8]) -> u32 {
    rizzdb_log::crc32c_append(rizzdb_log::crc32c(&len.to_le_bytes()), payload)
}

#[inline]
fn query_spill_chunk_crc(len: u32, row_count: u32, payload: &[u8]) -> u32 {
    let mut hdr = [0u8; 8];
    hdr[0..4].copy_from_slice(&len.to_le_bytes());
    hdr[4..8].copy_from_slice(&row_count.to_le_bytes());
    rizzdb_log::crc32c_append(rizzdb_log::crc32c(&hdr), payload)
}

fn check_spill_magic(
    rf: &dyn rizzdb_log::VfsReadFile,
    file: &str,
    expected: &[u8; 8],
) -> Result<()> {
    let hdr = rf.read_at(0, SPILL_MAGIC_LEN)?;
    if hdr.as_slice() != expected {
        return Err(spill_corrupt(file, 0, "invalid spill file magic header"));
    }
    Ok(())
}

/// Poison-on-error sequential writer for temporary `RZ*` spill files (`ADR-0053`).
struct SpillFrameWriter {
    file: Box<dyn rizzdb_log::VfsFile>,
    name: String,
    written: u64,
    poisoned: bool,
}

impl SpillFrameWriter {
    fn create(vfs: &dyn Vfs, name: &str, magic: &[u8; 8]) -> Result<Self> {
        let mut file = vfs.create(name)?;
        if let Err(e) = file.append(magic) {
            drop(file);
            let _ = vfs.remove(name);
            return Err(e);
        }
        Ok(Self {
            file,
            name: name.to_owned(),
            written: SPILL_MAGIC_LEN as u64,
            poisoned: false,
        })
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io {
                op: "write",
                file: self.name.clone(),
                message: "spill writer poisoned after an earlier write error".into(),
            });
        }
        Ok(())
    }

    fn append_parts(&mut self, hdr: &[u8], body: &[u8]) -> Result<u64> {
        self.check_poisoned()?;
        if let Err(e) = self.file.append(hdr).and_then(|()| self.file.append(body)) {
            self.poisoned = true;
            return Err(e);
        }
        let n = (hdr.len() + body.len()) as u64;
        self.written += n;
        Ok(n)
    }

    fn write_frame(&mut self, bytes: &[u8]) -> Result<u64> {
        self.check_poisoned()?;
        let len = u32::try_from(bytes.len()).expect("spill block fits u32");
        let crc = spill_frame_crc(len, bytes);
        let mut hdr = [0u8; SPILL_FRAME_HDR];
        hdr[0..4].copy_from_slice(&len.to_le_bytes());
        hdr[4..8].copy_from_slice(&crc.to_le_bytes());
        self.append_parts(&hdr, bytes)
    }

    fn write_query_chunk(&mut self, bytes: &[u8], row_count: u32) -> Result<u64> {
        self.check_poisoned()?;
        let payload_len = u32::try_from(bytes.len()).map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "spill chunk exceeds 4 GiB".into(),
        })?;
        let crc = query_spill_chunk_crc(payload_len, row_count, bytes);
        let mut hdr = [0u8; QUERY_SPILL_CHUNK_HDR];
        hdr[0..4].copy_from_slice(&payload_len.to_le_bytes());
        hdr[4..8].copy_from_slice(&crc.to_le_bytes());
        hdr[8..12].copy_from_slice(&row_count.to_le_bytes());
        self.append_parts(&hdr, bytes)
    }
}

fn read_crc_block_exact(
    rf: &dyn rizzdb_log::VfsReadFile,
    file: &str,
    offset: u64,
    expected_len: u32,
) -> Result<Vec<u8>> {
    let total = SPILL_FRAME_HDR + expected_len as usize;
    let raw = rf.read_at(offset, total)?;
    if raw.len() != total {
        return Err(spill_corrupt(file, offset, "truncated CRC spill block"));
    }
    let hdr_len = u32::from_le_bytes(raw[0..4].try_into().expect("4 bytes"));
    let want_crc = u32::from_le_bytes(raw[4..8].try_into().expect("4 bytes"));
    if hdr_len != expected_len {
        return Err(spill_corrupt(
            file,
            offset,
            format!("spill block length mismatch: header {hdr_len} != index {expected_len}"),
        ));
    }
    let payload = &raw[SPILL_FRAME_HDR..];
    let got_crc = spill_frame_crc(hdr_len, payload);
    if got_crc != want_crc {
        return Err(spill_corrupt(
            file,
            offset,
            format!("spill block CRC-32C mismatch: got {got_crc:#010x}, expected {want_crc:#010x}"),
        ));
    }
    Ok(payload.to_vec())
}

fn read_crc_frame_seq(
    rf: &dyn rizzdb_log::VfsReadFile,
    file: &str,
    offset: u64,
    file_len: u64,
) -> Result<(Vec<u8>, u64)> {
    if offset + SPILL_FRAME_HDR as u64 > file_len {
        return Err(spill_corrupt(file, offset, "truncated spill frame header"));
    }
    let hdr = rf.read_at(offset, SPILL_FRAME_HDR)?;
    if hdr.len() != SPILL_FRAME_HDR {
        return Err(spill_corrupt(file, offset, "short spill frame header read"));
    }
    let len_u32 = u32::from_le_bytes(hdr[0..4].try_into().expect("4 bytes"));
    let len = len_u32 as usize;
    let want_crc = u32::from_le_bytes(hdr[4..8].try_into().expect("4 bytes"));
    let body_offset = offset + SPILL_FRAME_HDR as u64;
    let next_offset = body_offset.saturating_add(len as u64);
    if next_offset > file_len {
        return Err(spill_corrupt(file, offset, "truncated spill frame payload"));
    }
    let payload = rf.read_at(body_offset, len)?;
    if payload.len() != len {
        return Err(spill_corrupt(
            file,
            body_offset,
            "short spill frame payload read",
        ));
    }
    let got_crc = spill_frame_crc(len_u32, &payload);
    if got_crc != want_crc {
        return Err(spill_corrupt(
            file,
            offset,
            format!("spill frame CRC-32C mismatch: got {got_crc:#010x}, expected {want_crc:#010x}"),
        ));
    }
    Ok((payload, next_offset))
}

impl SpillRun {
    fn write_from_iter<O: std::borrow::Borrow<WriteOp>>(
        vfs: &dyn Vfs,
        file: String,
        iter: impl Iterator<Item = Result<(TableId, RowId, O)>>,
    ) -> Result<Self> {
        let mut w = SpillFrameWriter::create(vfs, &file, &TXN_SPILL_MAGIC)?;
        let res = (|| -> Result<Self> {
            let mut blocks = Vec::new();
            let mut block = Writer::with_capacity(SPILL_BLOCK_BYTES);
            let mut block_first: Option<(TableId, RowId)> = None;
            let mut last_key: Option<(TableId, RowId)> = None;
            let mut tables = std::collections::BTreeSet::new();

            let flush_block = |w: &mut SpillFrameWriter,
                               block: &mut Writer,
                               block_first: &mut Option<(TableId, RowId)>,
                               blocks: &mut Vec<((TableId, RowId), u64, u32)>|
             -> Result<()> {
                let Some(first) = block_first.take() else {
                    return Ok(());
                };
                let bytes = std::mem::take(block).into_bytes();
                let len = u32::try_from(bytes.len()).expect("spill block fits u32");
                let offset = w.written;
                w.write_frame(&bytes)?;
                blocks.push((first, offset, len));
                Ok(())
            };

            for item in iter {
                let (t, id, op) = item?;
                if block_first.is_none() {
                    block_first = Some((t, id));
                }
                last_key = Some((t, id));
                tables.insert(t);
                encode_write_entry(&mut block, t, id, op.borrow());
                if block.byte_len() >= SPILL_BLOCK_BYTES {
                    flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
                }
            }
            flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
            w.check_poisoned()?;
            Ok(Self {
                file: file.clone(),
                blocks,
                last_key,
                tables,
                bytes: w.written,
            })
        })();
        drop(w);
        if res.is_err() {
            let _ = vfs.remove(&file);
        }
        res
    }

    fn get(&self, pool: &FilePool, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        let Some(last) = self.last_key else {
            return Ok(None);
        };
        let target = (t, id);
        if target < self.blocks[0].0 || target > last {
            return Ok(None);
        }
        let idx = match self.blocks.binary_search_by_key(&target, |b| b.0) {
            Ok(i) => i,
            Err(0) => return Ok(None),
            Err(i) => i - 1,
        };
        let (_, offset, len) = self.blocks[idx];
        let rf = pool.get_named(&self.file)?;
        check_spill_magic(rf.as_ref(), &self.file, &TXN_SPILL_MAGIC)?;
        let bytes = read_crc_block_exact(rf.as_ref(), &self.file, offset, len)?;
        let mut r = Reader::new(&bytes);
        while r.remaining() > 0 {
            let (et, eid, op) =
                decode_write_entry(&mut r).map_err(|e| spill_corrupt(&self.file, offset, e))?;
            if (et, eid) == target {
                return Ok(Some(op));
            }
            if (et, eid) > target {
                break;
            }
        }
        Ok(None)
    }

    fn cursor<'a>(&'a self, pool: &'a FilePool) -> SpillRunCursor<'a> {
        SpillRunCursor {
            run: self,
            pool,
            next_block: 0,
            magic_checked: false,
            stop_table: None,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn cursor_for_table<'a>(&'a self, pool: &'a FilePool, table: TableId) -> SpillRunCursor<'a> {
        if self.blocks.is_empty() || !self.tables.contains(&table) {
            return SpillRunCursor {
                run: self,
                pool,
                next_block: self.blocks.len(),
                magic_checked: false,
                stop_table: Some(table),
                buf: Vec::new(),
                pos: 0,
            };
        }
        let target = (table, RowId::new(0));
        let start_block = match self.blocks.binary_search_by_key(&target, |b| b.0) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        SpillRunCursor {
            run: self,
            pool,
            next_block: start_block,
            magic_checked: false,
            stop_table: Some(table),
            buf: Vec::new(),
            pos: 0,
        }
    }
}

struct SpillRunCursor<'a> {
    run: &'a SpillRun,
    pool: &'a FilePool,
    next_block: usize,
    magic_checked: bool,
    stop_table: Option<TableId>,
    buf: Vec<u8>,
    pos: usize,
}

impl SpillRunCursor<'_> {
    fn next_item(&mut self) -> Result<Option<(TableId, RowId, WriteOp)>> {
        loop {
            if self.pos < self.buf.len() {
                let slice = &self.buf[self.pos..];
                let mut r = Reader::new(slice);
                let item = decode_write_entry(&mut r)
                    .map_err(|e| spill_corrupt(&self.run.file, self.pos as u64, e))?;
                let consumed = slice.len() - r.remaining();
                self.pos += consumed;
                if let Some(want) = self.stop_table {
                    if item.0 < want {
                        continue;
                    }
                    if item.0 > want {
                        self.pos = self.buf.len();
                        self.next_block = self.run.blocks.len();
                        return Ok(None);
                    }
                }
                return Ok(Some(item));
            }
            if self.next_block >= self.run.blocks.len() {
                return Ok(None);
            }
            let (first_key, offset, len) = self.run.blocks[self.next_block];
            if let Some(want) = self.stop_table
                && first_key.0 > want
            {
                self.next_block = self.run.blocks.len();
                return Ok(None);
            }
            let rf = self.pool.get_named(&self.run.file)?;
            if !self.magic_checked {
                check_spill_magic(rf.as_ref(), &self.run.file, &TXN_SPILL_MAGIC)?;
                self.magic_checked = true;
            }
            self.next_block += 1;
            self.buf = read_crc_block_exact(rf.as_ref(), &self.run.file, offset, len)?;
            self.pos = 0;
        }
    }
}

/// One sorted private spill file of `(TableId, Key) -> (u32, RowId)` blocks.
#[derive(Debug)]
struct KeySpillRun {
    file: String,
    blocks: Vec<((TableId, Key), u64, u32)>,
    /// Largest `(TableId, Key)` in this run (`None` iff empty).
    last_key: Option<(TableId, Key)>,
    /// Total file size in bytes.
    bytes: u64,
}

impl KeySpillRun {
    fn write_from_sorted<K: std::borrow::Borrow<Key>>(
        vfs: &dyn Vfs,
        file: String,
        iter: impl Iterator<Item = Result<(TableId, K, u32, RowId)>>,
    ) -> Result<Self> {
        let mut w = SpillFrameWriter::create(vfs, &file, &TXN_SPILL_MAGIC)?;
        let res = (|| -> Result<Self> {
            let mut blocks = Vec::new();
            let mut block = Writer::with_capacity(SPILL_BLOCK_BYTES);
            let mut block_first: Option<(TableId, Key)> = None;
            let mut last_key: Option<(TableId, Key)> = None;

            let flush_block = |w: &mut SpillFrameWriter,
                               block: &mut Writer,
                               block_first: &mut Option<(TableId, Key)>,
                               blocks: &mut Vec<((TableId, Key), u64, u32)>|
             -> Result<()> {
                let Some(first) = block_first.take() else {
                    return Ok(());
                };
                let bytes = std::mem::take(block).into_bytes();
                let len = u32::try_from(bytes.len()).expect("key spill block fits u32");
                let offset = w.written;
                w.write_frame(&bytes)?;
                blocks.push((first, offset, len));
                Ok(())
            };

            for item in iter {
                let (t, key, count, row_id) = item?;
                let key_ref = key.borrow();
                if block_first.is_none() {
                    block_first = Some((t, key_ref.clone()));
                }
                encode_key_entry(&mut block, t, key_ref, count, row_id);
                last_key = Some((t, key_ref.clone()));
                if block.byte_len() >= SPILL_BLOCK_BYTES {
                    flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
                }
            }
            flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
            w.check_poisoned()?;
            Ok(Self {
                file: file.clone(),
                blocks,
                last_key,
                bytes: w.written,
            })
        })();
        drop(w);
        if res.is_err() {
            let _ = vfs.remove(&file);
        }
        res
    }

    fn get(&self, pool: &FilePool, t: TableId, key: &Key) -> Result<Option<(u32, RowId)>> {
        let Some((last_t, last_k)) = &self.last_key else {
            return Ok(None);
        };
        let (first_t, first_k) = &self.blocks[0].0;
        if t.cmp(first_t).then_with(|| key.cmp(first_k)).is_lt()
            || t.cmp(last_t).then_with(|| key.cmp(last_k)).is_gt()
        {
            return Ok(None);
        }
        let idx = match self
            .blocks
            .binary_search_by(|(k, _, _)| k.0.cmp(&t).then_with(|| k.1.cmp(key)))
        {
            Ok(i) => i,
            Err(0) => return Ok(None),
            Err(i) => i - 1,
        };
        let (_, offset, len) = self.blocks[idx];
        let rf = pool.get_named(&self.file)?;
        check_spill_magic(rf.as_ref(), &self.file, &TXN_SPILL_MAGIC)?;
        let bytes = read_crc_block_exact(rf.as_ref(), &self.file, offset, len)?;
        let mut r = Reader::new(&bytes);
        while r.remaining() > 0 {
            let (et, ek, count, row_id) =
                decode_key_entry(&mut r).map_err(|e| spill_corrupt(&self.file, offset, e))?;
            match et.cmp(&t).then_with(|| ek.cmp(key)) {
                std::cmp::Ordering::Equal => return Ok(Some((count, row_id))),
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Less => {}
            }
        }
        Ok(None)
    }

    fn cursor<'a>(&'a self, pool: &'a FilePool) -> KeySpillCursor<'a> {
        KeySpillCursor {
            run: self,
            pool,
            next_block: 0,
            magic_checked: false,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

struct KeySpillCursor<'a> {
    run: &'a KeySpillRun,
    pool: &'a FilePool,
    next_block: usize,
    magic_checked: bool,
    buf: Vec<u8>,
    pos: usize,
}

impl KeySpillCursor<'_> {
    fn next_item(&mut self) -> Result<Option<(TableId, Key, u32, RowId)>> {
        loop {
            if self.pos < self.buf.len() {
                let slice = &self.buf[self.pos..];
                let mut r = Reader::new(slice);
                let item = decode_key_entry(&mut r)
                    .map_err(|e| spill_corrupt(&self.run.file, self.pos as u64, e))?;
                let consumed = slice.len() - r.remaining();
                self.pos += consumed;
                return Ok(Some(item));
            }
            if self.next_block >= self.run.blocks.len() {
                return Ok(None);
            }
            let (_, offset, len) = self.run.blocks[self.next_block];
            let rf = self.pool.get_named(&self.run.file)?;
            if !self.magic_checked {
                check_spill_magic(rf.as_ref(), &self.run.file, &TXN_SPILL_MAGIC)?;
                self.magic_checked = true;
            }
            self.next_block += 1;
            self.buf = read_crc_block_exact(rf.as_ref(), &self.run.file, offset, len)?;
            self.pos = 0;
        }
    }
}

/// Heap item for k-way merge of write runs: smaller `(table, row_id)` first, then higher
/// `priority` (newer run wins on tie).
struct WriteMergeItem {
    table: TableId,
    row_id: RowId,
    /// Higher = newer (`usize::MAX` for in-memory `writes`, `0..runs.len()` for spill runs).
    priority: usize,
    op: WriteOp,
}

impl PartialEq for WriteMergeItem {
    fn eq(&self, other: &Self) -> bool {
        (self.table, self.row_id, self.priority) == (other.table, other.row_id, other.priority)
    }
}
impl Eq for WriteMergeItem {}

impl Ord for WriteMergeItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reverse order for BinaryHeap (min-heap on `(table, row_id)`, max-heap on `priority`).
        other
            .table
            .cmp(&self.table)
            .then_with(|| other.row_id.cmp(&self.row_id))
            .then_with(|| self.priority.cmp(&other.priority))
    }
}

impl PartialOrd for WriteMergeItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Streaming k-way merge over in-memory writes and spilled private runs, yielding each distinct
/// `(TableId, RowId)` once with its newest [`WriteOp`] in strict ascending `(TableId, RowId)`
/// order.
pub(crate) struct MergedWriteIter<'a> {
    mem: std::collections::btree_map::Range<'a, (TableId, RowId), WriteOp>,
    stop_table: Option<TableId>,
    cursors: Vec<SpillRunCursor<'a>>,
    heap: BinaryHeap<WriteMergeItem>,
}

impl<'a> MergedWriteIter<'a> {
    fn new(
        pool: &'a FilePool,
        runs: &'a [SpillRun],
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<Self> {
        let mut cursors = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len() + 1);
        for (idx, run) in runs.iter().enumerate() {
            let mut c = run.cursor(pool);
            if let Some((table, row_id, op)) = c.next_item()? {
                heap.push(WriteMergeItem {
                    table,
                    row_id,
                    priority: idx,
                    op,
                });
            }
            cursors.push(c);
        }
        let mut mem_iter = mem.range(..);
        if let Some((&(table, row_id), op)) = mem_iter.next() {
            heap.push(WriteMergeItem {
                table,
                row_id,
                priority: usize::MAX,
                op: op.clone(),
            });
        }
        Ok(Self {
            mem: mem_iter,
            stop_table: None,
            cursors,
            heap,
        })
    }

    fn for_table(
        pool: &'a FilePool,
        runs: &'a [SpillRun],
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
        table: TableId,
    ) -> Result<Self> {
        let mut cursors = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len() + 1);
        for (idx, run) in runs.iter().enumerate() {
            let mut c = run.cursor_for_table(pool, table);
            if let Some((wt, row_id, op)) = c.next_item()? {
                heap.push(WriteMergeItem {
                    table: wt,
                    row_id,
                    priority: idx,
                    op,
                });
            }
            cursors.push(c);
        }
        let mut mem_iter = mem.range((table, RowId::new(0))..);
        if let Some((&(wt, row_id), op)) = mem_iter.next()
            && wt == table
        {
            heap.push(WriteMergeItem {
                table: wt,
                row_id,
                priority: usize::MAX,
                op: op.clone(),
            });
        }
        Ok(Self {
            mem: mem_iter,
            stop_table: Some(table),
            cursors,
            heap,
        })
    }

    fn advance_source(&mut self, priority: usize) -> Result<()> {
        if priority == usize::MAX {
            if let Some((&(table, row_id), op)) = self.mem.next()
                && self.stop_table.is_none_or(|want| table == want)
            {
                self.heap.push(WriteMergeItem {
                    table,
                    row_id,
                    priority: usize::MAX,
                    op: op.clone(),
                });
            }
        } else if let Some((table, row_id, op)) = self.cursors[priority].next_item()? {
            self.heap.push(WriteMergeItem {
                table,
                row_id,
                priority,
                op,
            });
        }
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<(TableId, RowId, WriteOp)>> {
        let Some(top) = self.heap.pop() else {
            return Ok(None);
        };
        let key = (top.table, top.row_id);
        self.advance_source(top.priority)?;
        // Discard any older versions of the same `(table, row_id)`.
        while let Some(peek) = self.heap.peek() {
            if (peek.table, peek.row_id) != key {
                break;
            }
            let dup = self.heap.pop().expect("peeked");
            self.advance_source(dup.priority)?;
        }
        Ok(Some((top.table, top.row_id, top.op)))
    }
}

/// Private disk-backed spilled write set of one transaction (`ADR-0081`, `ADR-0106`).
pub(crate) struct SpilledWriteSet {
    pool: Arc<FilePool>,
    txn_id: TxnId,
    next_seq: u32,
    runs: Vec<SpillRun>,
    key_runs: Vec<KeySpillRun>,
    tables: std::collections::BTreeSet<TableId>,
}

impl std::fmt::Debug for SpilledWriteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpilledWriteSet")
            .field("txn_id", &self.txn_id)
            .field("runs", &self.runs.len())
            .field("key_runs", &self.key_runs.len())
            .field("tables", &self.tables)
            .finish()
    }
}

impl Drop for SpilledWriteSet {
    fn drop(&mut self) {
        let vfs = self.pool.vfs();
        for r in &self.runs {
            self.pool.forget_named(&r.file);
            let _ = vfs.remove(&r.file);
        }
        for r in &self.key_runs {
            self.pool.forget_named(&r.file);
            let _ = vfs.remove(&r.file);
        }
    }
}

impl SpilledWriteSet {
    pub(crate) fn new(pool: Arc<FilePool>, txn_id: TxnId) -> Self {
        Self {
            pool,
            txn_id,
            next_seq: 0,
            runs: Vec::new(),
            key_runs: Vec::new(),
            tables: std::collections::BTreeSet::new(),
        }
    }

    pub(crate) fn has_table(&self, t: TableId) -> bool {
        self.tables.contains(&t)
    }

    pub(crate) fn tables(&self) -> &std::collections::BTreeSet<TableId> {
        &self.tables
    }

    fn alloc_name(&mut self) -> String {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        spill_filename(self.txn_id, seq)
    }

    pub(crate) fn write_run_count(&self) -> usize {
        self.runs.len()
    }

    pub(crate) fn key_run_count(&self) -> usize {
        self.key_runs.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.key_runs.is_empty()
    }

    /// Drops and removes all runs at or above `write_runs` / `key_runs` (used on
    /// `ROLLBACK TO SAVEPOINT` and rollback of partial multi-level pinning).
    pub(crate) fn truncate_to(&mut self, write_runs: usize, key_runs: usize) {
        if write_runs < self.runs.len() {
            for r in self.runs.drain(write_runs..) {
                self.pool.forget_named(&r.file);
                let _ = self.pool.vfs().remove(&r.file);
            }
            self.tables.clear();
            for r in &self.runs {
                self.tables.extend(r.tables.iter().copied());
            }
        }
        if key_runs < self.key_runs.len() {
            for r in self.key_runs.drain(key_runs..) {
                self.pool.forget_named(&r.file);
                let _ = self.pool.vfs().remove(&r.file);
            }
        }
    }

    /// Best-effort compaction of runs above `(min_write_merge, min_key_merge)` when run count
    /// exceeds [`MAX_SPILL_RUNS`] (called after spilling or releasing a savepoint).
    pub(crate) fn compact_above(&mut self, min_write_merge: usize, min_key_merge: usize) {
        while self.runs.len().saturating_sub(min_write_merge) > MAX_SPILL_RUNS {
            if self.merge_write_runs_above(min_write_merge).is_err() {
                break;
            }
        }
        while self.key_runs.len().saturating_sub(min_key_merge) > MAX_SPILL_RUNS {
            if self.merge_key_runs_above(min_key_merge).is_err() {
                break;
            }
        }
    }

    /// Spills `writes` and `own_keys` to private sorted runs on disk and clears both maps.
    ///
    /// Both runs are written by reference before either map is cleared: if writing either spill
    /// file fails (e.g. `ENOSPC`, `EMFILE`, disk write error), any partial file is removed and
    /// `writes` / `own_keys` remain completely intact. Merges runs whenever the run count exceeds
    /// [`MAX_SPILL_RUNS`] (best-effort after the new runs are safely installed).
    pub(crate) fn spill(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    ) -> Result<()> {
        self.spill_above(writes, own_keys, 0, 0)
    }

    /// Like [`Self::spill`], but only merges adjacent runs at index `>= min_write_merge` /
    /// `>= min_key_merge` so open savepoint boundaries remain intact for O(1) rollback truncation.
    pub(crate) fn spill_above(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
        min_write_merge: usize,
        min_key_merge: usize,
    ) -> Result<()> {
        self.spill_no_compact(writes, own_keys)?;
        // Compaction of old runs is an optimization after the new runs are safely persisted;
        // ignore transient I/O errors during merge rather than failing after writes were cleared.
        self.compact_above(min_write_merge, min_key_merge);
        Ok(())
    }

    /// Spills `writes` and `own_keys` to private sorted runs on disk without compacting any
    /// existing runs, so a caller spilling multiple savepoint levels can safely `truncate_to` on
    /// error without having modified runs below the original watermark.
    pub(crate) fn spill_no_compact(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    ) -> Result<()> {
        let write_run = if !writes.is_empty() {
            let file = self.alloc_name();
            Some(SpillRun::write_from_iter(
                self.pool.vfs().as_ref(),
                file,
                writes.iter().map(|(&(t, id), op)| Ok((t, id, op))),
            )?)
        } else {
            None
        };

        let key_run = if !own_keys.is_empty() {
            let mut entries: Vec<(TableId, &Key, u32, RowId)> = Vec::new();
            for (&t, map) in own_keys.iter() {
                for (k, &(cnt, id)) in map {
                    entries.push((t, k, cnt, id));
                }
            }
            if !entries.is_empty() {
                entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
                let file = self.alloc_name();
                match KeySpillRun::write_from_sorted(
                    self.pool.vfs().as_ref(),
                    file,
                    entries.into_iter().map(Ok),
                ) {
                    Ok(run) => Some(run),
                    Err(e) => {
                        if let Some(wr) = write_run {
                            self.pool.forget_named(&wr.file);
                            let _ = self.pool.vfs().remove(&wr.file);
                        }
                        return Err(e);
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(run) = write_run {
            self.tables.extend(run.tables.iter().copied());
            writes.clear();
            self.runs.push(run);
        }
        if let Some(run) = key_run {
            own_keys.clear();
            self.key_runs.push(run);
        } else if !own_keys.is_empty() {
            own_keys.clear();
        }
        Ok(())
    }

    fn merge_write_runs_above(&mut self, min_idx: usize) -> Result<()> {
        if self.runs.len().saturating_sub(min_idx) < 2 {
            return Ok(());
        }
        // Pick the adjacent pair with smallest combined size so recency order is preserved and
        // total compaction I/O stays O(N log N) instead of O(N^2).
        let idx = (min_idx..self.runs.len() - 1)
            .min_by_key(|&i| self.runs[i].bytes.saturating_add(self.runs[i + 1].bytes))
            .expect("at least two runs above min_idx");
        let empty = BTreeMap::new();
        let file = self.alloc_name();
        let merged = {
            let mut iter = MergedWriteIter::new(&self.pool, &self.runs[idx..=idx + 1], &empty)?;
            let mut items = std::iter::from_fn(move || iter.next_entry().transpose());
            SpillRun::write_from_iter(self.pool.vfs().as_ref(), file, &mut items)?
        };
        let old1 = self.runs.remove(idx + 1);
        let old0 = std::mem::replace(&mut self.runs[idx], merged);
        self.pool.forget_named(&old0.file);
        self.pool.forget_named(&old1.file);
        let _ = self.pool.vfs().remove(&old0.file);
        let _ = self.pool.vfs().remove(&old1.file);
        Ok(())
    }

    fn merge_key_runs_above(&mut self, min_idx: usize) -> Result<()> {
        if self.key_runs.len().saturating_sub(min_idx) < 2 {
            return Ok(());
        }
        let pair_idx = (min_idx..self.key_runs.len() - 1)
            .min_by_key(|&i| {
                self.key_runs[i]
                    .bytes
                    .saturating_add(self.key_runs[i + 1].bytes)
            })
            .expect("at least two key runs above min_idx");
        let file = self.alloc_name();
        let merged = {
            let pair = &self.key_runs[pair_idx..=pair_idx + 1];
            let mut cursors: Vec<KeySpillCursor<'_>> = Vec::with_capacity(pair.len());
            type KeyHeapItem = Reverse<(TableId, Key, Reverse<usize>, u32, RowId)>;
            let mut heap: BinaryHeap<KeyHeapItem> = BinaryHeap::with_capacity(pair.len());
            for (idx, r) in pair.iter().enumerate() {
                let mut c = r.cursor(&self.pool);
                if let Some((t, k, cnt, id)) = c.next_item()? {
                    heap.push(Reverse((t, k, Reverse(idx), cnt, id)));
                }
                cursors.push(c);
            }
            let mut items = std::iter::from_fn(|| -> Option<Result<(TableId, Key, u32, RowId)>> {
                let Reverse((t, k, Reverse(idx), cnt, id)) = heap.pop()?;
                match cursors[idx].next_item() {
                    Ok(Some((nt, nk, ncnt, nid))) => {
                        heap.push(Reverse((nt, nk, Reverse(idx), ncnt, nid)));
                    }
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
                // Keep newest entry on duplicate `(t, k)`.
                while let Some(Reverse((pt, pk, _, _, _))) = heap.peek() {
                    if (*pt, pk) != (t, &k) {
                        break;
                    }
                    let Reverse((_, _, Reverse(didx), _, _)) = heap.pop().expect("peeked");
                    match cursors[didx].next_item() {
                        Ok(Some((nt, nk, ncnt, nid))) => {
                            heap.push(Reverse((nt, nk, Reverse(didx), ncnt, nid)));
                        }
                        Ok(None) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Some(Ok((t, k, cnt, id)))
            });
            KeySpillRun::write_from_sorted(self.pool.vfs().as_ref(), file, &mut items)?
        };
        let old1 = self.key_runs.remove(pair_idx + 1);
        let old0 = std::mem::replace(&mut self.key_runs[pair_idx], merged);
        self.pool.forget_named(&old0.file);
        self.pool.forget_named(&old1.file);
        let _ = self.pool.vfs().remove(&old0.file);
        let _ = self.pool.vfs().remove(&old1.file);
        Ok(())
    }

    /// Looks up `(t, id)` across private spill runs, newest first.
    pub(crate) fn get_write(&self, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        for run in self.runs.iter().rev() {
            if let Some(op) = run.get(&self.pool, t, id)? {
                return Ok(Some(op));
            }
        }
        Ok(None)
    }

    /// Looks up `(t, key)` across spilled key runs, newest first.
    pub(crate) fn get_own_key(&self, t: TableId, key: &Key) -> Result<Option<(u32, RowId)>> {
        for run in self.key_runs.iter().rev() {
            if let Some(found) = run.get(&self.pool, t, key)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Materializes all live spilled writes and `own_keys` back into `writes` and `own_keys`
    /// (filtering out `WriteOp::Cancelled` and count-0 key tombstones) and returns the recomputed
    /// `writes_bytes` estimate. If the materialized size exceeds `max_bytes`, returns
    /// `Error::TransactionTooLarge` without mutating `writes` or `own_keys`.
    pub(crate) fn materialize_into(
        &self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
        max_bytes: usize,
    ) -> Result<usize> {
        let mut merged_writes = BTreeMap::new();
        let mut writes_bytes: usize = 31;
        {
            let mut iter = self.merged_iter(writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !matches!(op, WriteOp::Cancelled) {
                    writes_bytes =
                        writes_bytes.saturating_add(super::write::estimate_write_op_bytes(&op));
                    if writes_bytes > max_bytes {
                        return Err(Error::TransactionTooLarge { size: writes_bytes });
                    }
                    merged_writes.insert((t, id), op);
                }
            }
        }
        let mut merged_keys: FxMap<TableId, FxMap<Key, (u32, RowId)>> = FxMap::new();
        for run in &self.key_runs {
            let mut cursor = run.cursor(&self.pool);
            while let Some((t, key, cnt, rid)) = cursor.next_item()? {
                if cnt == 0 {
                    if let Some(map) = merged_keys.get_mut(&t) {
                        map.remove(&key);
                        if map.is_empty() {
                            merged_keys.remove(&t);
                        }
                    }
                } else {
                    merged_keys.entry(t).or_default().insert(key, (cnt, rid));
                }
            }
        }
        for (t, map) in own_keys.iter() {
            for (key, &(cnt, rid)) in map {
                if cnt == 0 {
                    if let Some(m) = merged_keys.get_mut(t) {
                        m.remove(key);
                        if m.is_empty() {
                            merged_keys.remove(t);
                        }
                    }
                } else {
                    merged_keys
                        .entry(*t)
                        .or_default()
                        .insert(key.clone(), (cnt, rid));
                }
            }
        }
        *writes = merged_writes;
        *own_keys = merged_keys;
        Ok(writes_bytes)
    }

    /// Returns a streaming merged iterator over `mem` and all spilled runs in strict ascending
    /// `(TableId, RowId)` order, keeping the newest version of each row.
    pub(crate) fn merged_iter<'a>(
        &'a self,
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<MergedWriteIter<'a>> {
        MergedWriteIter::new(&self.pool, &self.runs, mem)
    }

    /// Returns a streaming merged iterator scoped to table `table` in strict ascending `RowId`
    /// order, seeking directly to `table`'s blocks in each spill run (`ADR-0102`).
    pub(crate) fn table_merged_iter<'a>(
        &'a self,
        table: TableId,
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<MergedWriteIter<'a>> {
        MergedWriteIter::for_table(&self.pool, &self.runs, mem, table)
    }
}

/// Bounded-memory buffer of [`RowId`]s that stays in memory up to `fair_budget` (capped by
/// `threshold_bytes`) and spills to a private `txn-spill-*.tmp` file on the engine's [`Vfs`]
/// above it (`ADR-0081`, `ADR-0113`).
pub struct IdSpillBuffer {
    pool: Arc<FilePool>,
    file_name: String,
    threshold_bytes: usize,
    mem: Vec<RowId>,
    spilled_file: Option<SpillFrameWriter>,
    file_created: bool,
    poisoned: bool,
    spilled_count: u64,
    spilled_len: u64,
    mem_guard: rizzdb_core::MemoryGuard,
    consumer: Option<rizzdb_core::ConsumerGuard>,
}

impl std::fmt::Debug for IdSpillBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdSpillBuffer")
            .field("mem", &self.mem.len())
            .field("spilled_count", &self.spilled_count)
            .finish()
    }
}

impl Drop for IdSpillBuffer {
    fn drop(&mut self) {
        self.spilled_file.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl IdSpillBuffer {
    pub(crate) fn new(
        pool: Arc<FilePool>,
        txn_id: TxnId,
        seq: u32,
        threshold_bytes: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        let consumer = memory.register_consumer(rizzdb_core::MemoryClass::TxnSpill);
        Self {
            pool,
            file_name: spill_filename(txn_id, seq),
            threshold_bytes: threshold_bytes.max(1024 * std::mem::size_of::<RowId>()),
            mem: Vec::new(),
            spilled_file: None,
            file_created: false,
            poisoned: false,
            spilled_count: 0,
            spilled_len: 0,
            mem_guard: rizzdb_core::MemoryGuard::empty(memory, rizzdb_core::MemoryClass::TxnSpill),
            consumer: Some(consumer),
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io {
                op: "write",
                file: self.file_name.clone(),
                message: "spill buffer poisoned after an earlier write error".into(),
            });
        }
        Ok(())
    }

    fn effective_threshold_ids(&self) -> usize {
        let fair = self
            .consumer
            .as_ref()
            .map_or(u64::MAX, |c| c.fair_budget(64 << 10));
        let bytes = self
            .threshold_bytes
            .min(usize::try_from(fair).unwrap_or(usize::MAX));
        (bytes / std::mem::size_of::<RowId>()).max(1)
    }

    /// Whether no [`RowId`]s have been buffered or spilled.
    pub fn is_empty(&self) -> bool {
        self.mem.is_empty() && self.spilled_count == 0
    }

    /// Appends `ids` to the buffer, spilling to disk when the fair threshold or `TxnSpill` share
    /// is reached. Splits large incoming slices to fit tight `TxnSpill` shares without spurious
    /// OOM.
    pub fn push_slice(&mut self, ids: &[RowId]) -> Result<()> {
        self.check_poisoned()?;
        if ids.is_empty() {
            return Ok(());
        }
        let mut rest = ids;
        while !rest.is_empty() {
            let threshold_ids = self.effective_threshold_ids();
            let mut take = rest.len().min(threshold_ids);
            let projected_bytes =
                self.mem
                    .len()
                    .saturating_add(take)
                    .saturating_mul(std::mem::size_of::<RowId>()) as u64;
            if (self.mem.len().saturating_add(take) >= threshold_ids
                || !self.mem_guard.try_resize(projected_bytes))
                && !self.mem.is_empty()
            {
                self.flush_to_disk()?;
            }
            loop {
                let needed_bytes =
                    self.mem
                        .len()
                        .saturating_add(take)
                        .saturating_mul(std::mem::size_of::<RowId>()) as u64;
                if self.mem_guard.try_resize(needed_bytes) {
                    break;
                }
                if take > 1 {
                    take /= 2;
                    continue;
                }
                let delta = needed_bytes.saturating_sub(self.mem_guard.bytes());
                return Err(self.mem_guard.budget_exceeded_error(delta));
            }
            self.mem.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.mem.len() >= threshold_ids || !rest.is_empty() {
                self.flush_to_disk()?;
            }
        }
        Ok(())
    }

    fn flush_to_disk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.mem.is_empty() {
            return Ok(());
        }
        if self.spilled_file.is_none() {
            let writer = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &TXN_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.spilled_len = writer.written;
            self.spilled_file = Some(writer);
        }
        let mut buf = Vec::with_capacity(self.mem.len() * 8);
        for &id in &self.mem {
            buf.extend_from_slice(&id.sequence.to_le_bytes());
        }
        let drained = self.mem.len() as u64;
        let written = match self
            .spilled_file
            .as_mut()
            .expect("created")
            .write_frame(&buf)
        {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        self.spilled_count += drained;
        self.spilled_len += written;
        self.mem = Vec::new();
        self.mem_guard.clear();
        Ok(())
    }

    /// Streams all buffered/spilled [`RowId`]s in chunks of at most `chunk_size`.
    pub fn for_each_chunk(
        mut self,
        chunk_size: usize,
        mut f: impl FnMut(&[RowId]) -> Result<()>,
    ) -> Result<()> {
        self.check_poisoned()?;
        let chunk_size = chunk_size.max(1);
        // Unregister our `TxnSpill` consumer before streaming into `f` (which typically writes to
        // the owning `Txn`) so we do not halve `Txn`'s `fair_budget` while consuming.
        self.consumer = None;
        if self.spilled_count == 0 {
            let mem = std::mem::take(&mut self.mem);
            self.mem_guard.clear();
            for chunk in mem.chunks(chunk_size) {
                f(chunk)?;
            }
            return Ok(());
        }
        self.flush_to_disk()?;
        // Release the in-memory ID buffer before streaming updates so it does not overlap with
        // the transaction write set.
        self.mem = Vec::new();
        self.mem_guard.clear();
        self.spilled_file.take();
        let total = self.spilled_len;
        {
            let rf = self.pool.get_named(&self.file_name)?;
            check_spill_magic(rf.as_ref(), &self.file_name, &TXN_SPILL_MAGIC)?;
        }
        let mut offset = SPILL_MAGIC_LEN as u64;
        let mut buf = Vec::with_capacity(chunk_size.min(65_536));
        while offset < total {
            let frame = {
                let rf = self.pool.get_named(&self.file_name)?;
                let (frame, next) =
                    read_crc_frame_seq(rf.as_ref(), &self.file_name, offset, total)?;
                offset = next;
                frame
            };
            if !frame.len().is_multiple_of(8) {
                return Err(spill_corrupt(
                    &self.file_name,
                    offset,
                    "ID spill frame length not a multiple of 8",
                ));
            }
            for b in frame.as_chunks::<8>().0 {
                buf.push(RowId::new(u64::from_le_bytes(*b)));
                if buf.len() >= chunk_size {
                    f(&buf)?;
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() {
            f(&buf)?;
        }
        Ok(())
    }
}

/// Bounded-memory buffer of `Vec<Value>` rows that stays in memory up to `fair_budget` (capped by
/// `threshold_bytes`) and spills CRC-32C framed length-prefixed rows to a private `txn-spill-*.tmp`
/// file on the engine's [`Vfs`] above it (`ADR-0081`, `ADR-0113`).
pub struct RowSpillBuffer {
    pool: Arc<FilePool>,
    file_name: String,
    threshold_bytes: usize,
    mem: Vec<Vec<rizzdb_core::Value>>,
    mem_bytes: usize,
    spilled_file: Option<SpillFrameWriter>,
    file_created: bool,
    poisoned: bool,
    spilled_len: u64,
    first_len: Option<usize>,
    mem_guard: rizzdb_core::MemoryGuard,
    consumer: Option<rizzdb_core::ConsumerGuard>,
}

impl std::fmt::Debug for RowSpillBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowSpillBuffer")
            .field("mem", &self.mem.len())
            .field("spilled_len", &self.spilled_len)
            .finish()
    }
}

impl Drop for RowSpillBuffer {
    fn drop(&mut self) {
        self.spilled_file.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl RowSpillBuffer {
    pub(crate) fn new(
        pool: Arc<FilePool>,
        txn_id: TxnId,
        seq: u32,
        threshold_bytes: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        let consumer = memory.register_consumer(rizzdb_core::MemoryClass::TxnSpill);
        Self {
            pool,
            file_name: spill_filename(txn_id, seq),
            threshold_bytes: threshold_bytes.max(64 * 1024),
            mem: Vec::new(),
            mem_bytes: 0,
            spilled_file: None,
            file_created: false,
            poisoned: false,
            spilled_len: 0,
            first_len: None,
            mem_guard: rizzdb_core::MemoryGuard::empty(memory, rizzdb_core::MemoryClass::TxnSpill),
            consumer: Some(consumer),
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io {
                op: "write",
                file: self.file_name.clone(),
                message: "spill buffer poisoned after an earlier write error".into(),
            });
        }
        Ok(())
    }

    fn effective_threshold_bytes(&self) -> usize {
        let fair = self
            .consumer
            .as_ref()
            .map_or(u64::MAX, |c| c.fair_budget(64 << 10));
        self.threshold_bytes
            .min(usize::try_from(fair).unwrap_or(usize::MAX))
            .max(1)
    }

    /// Column count of the first row pushed (`None` if empty).
    pub fn first_arity(&self) -> Option<usize> {
        self.first_len
    }

    /// Appends one row to the buffer, spilling to disk when the fair threshold or `TxnSpill` share
    /// is reached.
    pub fn push(&mut self, row: Vec<rizzdb_core::Value>) -> Result<()> {
        self.check_poisoned()?;
        const CHARGE_QUANTUM: usize = 16 * 1024;
        if self.first_len.is_none() {
            self.first_len = Some(row.len());
        }
        let est: usize = row
            .iter()
            .map(rizzdb_core::query_memory::value_bytes)
            .sum::<usize>()
            .saturating_add(24);
        let effective_threshold = self.effective_threshold_bytes();
        let projected = self.mem_bytes.saturating_add(est);
        if projected >= effective_threshold && !self.mem.is_empty() {
            self.flush_to_disk()?;
        }
        let needed = self.mem_bytes.saturating_add(est);
        if needed > self.mem_guard.bytes() as usize {
            let quantum = CHARGE_QUANTUM.min(effective_threshold);
            let rounded = needed.saturating_add(quantum.saturating_sub(1)) / quantum * quantum;
            let desired = rounded.min(effective_threshold.max(needed)) as u64;
            if !self.mem_guard.try_resize(desired) && !self.mem_guard.try_resize(needed as u64) {
                if !self.mem.is_empty() {
                    self.flush_to_disk()?;
                }
                if !self.mem_guard.try_resize(est as u64) {
                    let delta = (est as u64).saturating_sub(self.mem_guard.bytes());
                    return Err(self.mem_guard.budget_exceeded_error(delta));
                }
            }
        }
        self.mem.push(row);
        self.mem_bytes = self.mem_bytes.saturating_add(est);
        if self.mem_bytes >= effective_threshold {
            self.flush_to_disk()?;
        }
        Ok(())
    }

    fn flush_to_disk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.mem.is_empty() {
            return Ok(());
        }
        if self.spilled_file.is_none() {
            let writer = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &TXN_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.spilled_len = writer.written;
            self.spilled_file = Some(writer);
        }
        let mut w = Writer::with_capacity(self.mem_bytes.min(SPILL_BLOCK_BYTES * 2));
        for vals in &self.mem {
            let row = rizzdb_core::Row::new(vals.clone());
            put_row(&mut w, &row);
        }
        let bytes = w.into_bytes();
        let written = match self
            .spilled_file
            .as_mut()
            .expect("created")
            .write_frame(&bytes)
        {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        self.spilled_len += written;
        self.mem = Vec::new();
        self.mem_bytes = 0;
        self.mem_guard.clear();
        Ok(())
    }

    /// Streams all buffered/spilled rows one by one to `f`.
    pub fn for_each_row(
        mut self,
        mut f: impl FnMut(Vec<rizzdb_core::Value>) -> Result<()>,
    ) -> Result<()> {
        self.check_poisoned()?;
        // Release our `TxnSpill` consumer registration before streaming rows into `f` so we do
        // not contend with the owning `Txn` for `fair_budget`.
        self.consumer = None;
        if self.spilled_len == 0 {
            let mem = std::mem::take(&mut self.mem);
            self.mem_bytes = 0;
            for row in mem {
                let est: usize = row
                    .iter()
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum::<usize>()
                    .saturating_add(24);
                self.mem_guard.shrink(est as u64);
                f(row)?;
            }
            self.mem_guard.clear();
            return Ok(());
        }
        self.flush_to_disk()?;
        self.mem = Vec::new();
        self.mem_guard.clear();
        self.spilled_file.take();
        let total = self.spilled_len;
        {
            let rf = self.pool.get_named(&self.file_name)?;
            check_spill_magic(rf.as_ref(), &self.file_name, &TXN_SPILL_MAGIC)?;
        }
        let mut offset = SPILL_MAGIC_LEN as u64;
        while offset < total {
            let frame_off = offset;
            let frame = {
                let rf = self.pool.get_named(&self.file_name)?;
                let (frame, next) =
                    read_crc_frame_seq(rf.as_ref(), &self.file_name, offset, total)?;
                offset = next;
                frame
            };
            let mut r = Reader::new(&frame);
            while r.remaining() > 0 {
                let row = get_row(&mut r)
                    .map_err(|reason| spill_corrupt(&self.file_name, frame_off, reason))?;
                f(row.values().to_vec())?;
            }
        }
        Ok(())
    }
}

/// Default write-buffer flush size for [`SpillFile`] (16 KiB).
const QUERY_SPILL_BUF_BYTES: usize = 16 * 1024;
/// Header length per flushed chunk in [`SpillFile`]: `payload_len: u32`, `crc32c: u32`,
/// `row_count: u32` (CRC covers `payload_len || row_count || payload`).
const QUERY_SPILL_CHUNK_HDR: usize = 12;

fn query_spill_filename(id: u64, seq: u32) -> String {
    format!("query-spill-{id:016x}-{seq:08x}.tmp")
}

/// Private VFS-backed temporary file of CRC-32C-checked row chunks for query operator spill
/// (`ADR-0080`, `ADR-0011`, `ADR-0053`).
///
/// The backing file is created lazily on the first flushed chunk (so unused partitions create no
/// VFS files) and deleted unconditionally when the [`SpillFile`] is dropped (including on early
/// `LIMIT`, cancellation, or error). Any file left behind by a hard process crash is swept on
/// recovery via `is_query_spill_name`. Any failed write poisons the writer so partially written
/// spill files cannot be finalized or read.
pub struct SpillFile {
    pool: Arc<FilePool>,
    file_name: String,
    writer: Option<Box<SpillFrameWriter>>,
    buf: Writer,
    buf_rows: u32,
    write_buf_limit: usize,
    total_rows: u64,
    total_bytes: u64,
    file_created: bool,
    poisoned: bool,
}

impl std::fmt::Debug for SpillFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillFile")
            .field("file_name", &self.file_name)
            .field("total_rows", &self.total_rows)
            .field("total_bytes", &self.total_bytes)
            .finish()
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.writer.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl SpillFile {
    /// Creates a lazy private query spill file backed by a shared [`FilePool`] (`ADR-0106`).
    pub(crate) fn with_pool(pool: Arc<FilePool>, id: u64, seq: u32) -> Self {
        Self {
            pool,
            file_name: query_spill_filename(id, seq),
            writer: None,
            buf: Writer::new(),
            buf_rows: 0,
            write_buf_limit: QUERY_SPILL_BUF_BYTES,
            total_rows: 0,
            total_bytes: 0,
            file_created: false,
            poisoned: false,
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io {
                op: "write",
                file: self.file_name.clone(),
                message: "spill file poisoned after an earlier write error".into(),
            });
        }
        Ok(())
    }

    /// Creates a lazy private query spill file over `vfs` with a small local [`FilePool`] (tests).
    #[cfg(test)]
    pub(crate) fn new(vfs: Arc<dyn Vfs>, id: u64, seq: u32) -> Self {
        Self::with_pool(Arc::new(FilePool::new(vfs, 16)), id, seq)
    }

    /// Sets the write-buffer flush threshold (clamped to at least 1 KiB).
    #[must_use]
    pub fn with_buffer_limit(mut self, bytes: usize) -> Self {
        self.write_buf_limit = bytes.max(1024);
        self
    }

    /// The VFS file name (useful for diagnostics and tests).
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// Total rows appended so far.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.total_rows
    }

    /// Whether zero rows have been appended.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_rows == 0
    }

    /// Total encoded bytes flushed to disk so far.
    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.total_bytes
    }

    /// Appends one row of [`rizzdb_core::Value`]s to the spill file, flushing a CRC-checked chunk
    /// whenever the write buffer reaches its threshold.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing to disk.
    pub fn append_row(&mut self, values: &[rizzdb_core::Value]) -> Result<()> {
        self.check_poisoned()?;
        if self.buf_rows == u32::MAX {
            self.flush_chunk()?;
        }
        self.buf.len(values.len());
        for v in values {
            rizzdb_log::codec::put_value(&mut self.buf, v);
        }
        self.buf_rows += 1;
        self.total_rows += 1;
        if self.buf.as_bytes().len() >= self.write_buf_limit {
            self.flush_chunk()?;
        }
        Ok(())
    }

    fn flush_chunk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.buf_rows == 0 {
            return Ok(());
        }
        let bytes = self.buf.as_bytes();
        if self.writer.is_none() {
            let w = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &QUERY_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.total_bytes = w.written;
            self.writer = Some(Box::new(w));
            rizzdb_core::profile::count(rizzdb_core::profile::Counter::SpillFiles, 1);
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::SpillBytes,
                SPILL_MAGIC_LEN as u64,
            );
        }
        let w = self.writer.as_mut().expect("created above");
        let written = match w.write_query_chunk(bytes, self.buf_rows) {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        let oversized = bytes.len() > self.write_buf_limit.saturating_mul(2);
        self.total_bytes += written;
        rizzdb_core::profile::count(rizzdb_core::profile::Counter::SpillBytes, written);
        if oversized {
            self.buf = Writer::new();
        } else {
            self.buf.clear();
        }
        self.buf_rows = 0;
        Ok(())
    }

    /// Flushes any buffered rows and closes the write handle so readers can stream the file.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing.
    pub fn finish_write(&mut self) -> Result<()> {
        self.check_poisoned()?;
        self.flush_chunk()?;
        self.buf = Writer::new();
        self.writer.take();
        Ok(())
    }

    /// Opens a streaming reader over this spill file (after [`Self::finish_write`]). The caller
    /// must keep `self` alive until the returned [`SpillReader`] is dropped.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when opening the spill file, or `StorageCorrupted` on a corrupt magic header.
    pub fn reader(&self) -> Result<SpillReader> {
        self.check_poisoned()?;
        debug_assert_eq!(
            self.buf_rows, 0,
            "finish_write must be called before reader()"
        );
        if self.total_bytes == 0 {
            return Ok(SpillReader {
                pool: None,
                file_name: self.file_name.clone(),
                offset: 0,
                total: 0,
                chunk_rows: std::collections::VecDeque::new(),
            });
        }
        // Validate availability and magic header through the shared `FilePool` without pinning an
        // owned FD across chunk reads (`ADR-0106`, `ADR-0053`).
        let rf = self.pool.get_named(&self.file_name)?;
        check_spill_magic(rf.as_ref(), &self.file_name, &QUERY_SPILL_MAGIC)?;
        Ok(SpillReader {
            pool: Some(Arc::clone(&self.pool)),
            file_name: self.file_name.clone(),
            offset: SPILL_MAGIC_LEN as u64,
            total: self.total_bytes,
            chunk_rows: std::collections::VecDeque::new(),
        })
    }

    /// Finishes writing and consumes this [`SpillFile`] into an [`OwnedSpillReader`] that deletes
    /// the backing VFS file automatically when dropped.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing or opening for read.
    pub fn into_reader(mut self) -> Result<OwnedSpillReader> {
        self.finish_write()?;
        let reader = self.reader()?;
        Ok(OwnedSpillReader {
            reader,
            _file: self,
        })
    }
}

/// Streaming reader over a finalized [`SpillFile`], decoding one CRC-32C-checked chunk at a time
/// through the shared [`FilePool`] (`ADR-0106`).
pub struct SpillReader {
    pool: Option<Arc<FilePool>>,
    file_name: String,
    offset: u64,
    total: u64,
    chunk_rows: std::collections::VecDeque<Vec<rizzdb_core::Value>>,
}

impl std::fmt::Debug for SpillReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillReader")
            .field("file_name", &self.file_name)
            .field("offset", &self.offset)
            .field("total", &self.total)
            .finish()
    }
}

impl SpillReader {
    /// Reads the next row from the spill file, or `Ok(None)` at EOF.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` on CRC mismatch or truncated chunk, or `Io` on read error.
    pub fn next_row(&mut self) -> Result<Option<Vec<rizzdb_core::Value>>> {
        if let Some(row) = self.chunk_rows.pop_front() {
            return Ok(Some(row));
        }
        if self.offset >= self.total {
            return Ok(None);
        }
        let Some(pool) = &self.pool else {
            return Ok(None);
        };
        let hdr_off = self.offset;
        if self.total - hdr_off < QUERY_SPILL_CHUNK_HDR as u64 {
            return Err(spill_corrupt(
                &self.file_name,
                hdr_off,
                "truncated spill chunk header",
            ));
        }
        let (payload, payload_off, payload_len, row_count) = {
            let file = pool.get_named(&self.file_name)?;
            let hdr = file.read_at(hdr_off, QUERY_SPILL_CHUNK_HDR)?;
            if hdr.len() != QUERY_SPILL_CHUNK_HDR {
                return Err(spill_corrupt(
                    &self.file_name,
                    hdr_off,
                    "short read on spill chunk header",
                ));
            }
            let payload_len_u32 = u32::from_le_bytes(hdr[0..4].try_into().expect("4 bytes"));
            let payload_len = payload_len_u32 as usize;
            let expected_crc = u32::from_le_bytes(hdr[4..8].try_into().expect("4 bytes"));
            let row_count_u32 = u32::from_le_bytes(hdr[8..12].try_into().expect("4 bytes"));
            let row_count = row_count_u32 as usize;
            let payload_off = hdr_off + QUERY_SPILL_CHUNK_HDR as u64;
            if (payload_len as u64) > self.total - payload_off {
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "spill chunk payload exceeds file length",
                ));
            }
            let payload = file.read_at(payload_off, payload_len)?;
            if payload.len() != payload_len {
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "short read on spill chunk payload",
                ));
            }
            if query_spill_chunk_crc(payload_len_u32, row_count_u32, &payload) != expected_crc {
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "spill chunk CRC mismatch",
                ));
            }
            (payload, payload_off, payload_len, row_count)
        };
        self.offset = payload_off + payload_len as u64;
        let mut r = Reader::new(&payload);
        // Each encoded row begins with a 4-byte column count, so `row_count` cannot exceed
        // `payload.len() / 4`; check before reserving to prevent OOM on corrupted headers.
        if row_count > payload.len() / 4 {
            return Err(spill_corrupt(
                &self.file_name,
                payload_off,
                "spill chunk row_count exceeds payload capacity",
            ));
        }
        self.chunk_rows.reserve(row_count.min(payload.len() / 4));
        for _ in 0..row_count {
            let ncols = r
                .count(1)
                .map_err(|reason| spill_corrupt(&self.file_name, payload_off, reason))?;
            let mut row = Vec::with_capacity(ncols.min(4096));
            for _ in 0..ncols {
                row.push(
                    rizzdb_log::codec::get_value(&mut r)
                        .map_err(|reason| spill_corrupt(&self.file_name, payload_off, reason))?,
                );
            }
            self.chunk_rows.push_back(row);
        }
        if r.remaining() != 0 {
            return Err(spill_corrupt(
                &self.file_name,
                payload_off,
                "trailing bytes in spill chunk",
            ));
        }
        Ok(self.chunk_rows.pop_front())
    }
}

/// Streaming reader that owns its [`SpillFile`] and deletes it automatically when dropped.
#[derive(Debug)]
pub struct OwnedSpillReader {
    reader: SpillReader,
    _file: SpillFile,
}

impl OwnedSpillReader {
    /// Reads the next row from the spill file, or `Ok(None)` at EOF.
    ///
    /// # Errors
    ///
    /// As [`SpillReader::next_row`].
    pub fn next_row(&mut self) -> Result<Option<Vec<rizzdb_core::Value>>> {
        self.reader.next_row()
    }
}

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

#[cfg(test)]
mod query_spill_tests {
    use super::*;
    use rizzdb_core::Value;
    use rizzdb_log::SimVfs;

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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("magic")),
            "expected magic error, got {err:?}"
        );

        // 2. Flip 1 bit in row_count header field -> caught by header-inclusive CRC.
        let mut bad_row_count = orig.clone();
        bad_row_count[SPILL_MAGIC_LEN + 8] ^= 0x01;
        rewrite(&bad_row_count);
        let mut r_rc = sf.reader().unwrap();
        let err = r_rc.next_row().unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC")),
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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC")),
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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC-32C")),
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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC-32C")),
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
        assert!(matches!(err, Error::Io { .. }), "expected Io, got {err:?}");
        vfs.clear_faults();
        // Subsequent writes, finish_write, and reader must remain poisoned.
        let err = sf.append_row(&[Value::Int64(2)]).unwrap_err();
        assert!(
            matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")),
            "expected poisoned error, got {err:?}"
        );
        let err = sf.finish_write().unwrap_err();
        assert!(matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")));
        let err = sf.reader().unwrap_err();
        assert!(matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")));

        // SpillFrameWriter also poisons directly after a failed write_frame.
        let mut fw =
            SpillFrameWriter::create(vfs.as_ref(), "txn-spill-poison.tmp", &TXN_SPILL_MAGIC)
                .unwrap();
        vfs.fail_writes(1.0);
        assert!(fw.write_frame(b"payload").is_err());
        vfs.clear_faults();
        let err = fw.write_frame(b"more").unwrap_err();
        assert!(matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")));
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
        assert!(matches!(ids.push_slice(&batch), Err(Error::Io { .. })));
        vfs.clear_faults();
        let err = ids.push_slice(&[RowId::new(9999)]).unwrap_err();
        assert!(
            matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")),
            "expected poisoned error on IdSpillBuffer::push_slice, got {err:?}"
        );
        let err = ids.for_each_chunk(64, |_| Ok(())).unwrap_err();
        assert!(
            matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")),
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
            matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")),
            "expected poisoned error on RowSpillBuffer::push, got {err:?}"
        );
        let err = rows.for_each_row(|_| Ok(())).unwrap_err();
        assert!(
            matches!(err, Error::Io { ref message, .. } if message.contains("poisoned")),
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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("magic")),
            "expected magic error on cursor_for_table(2), got {err:?}"
        );
        let err = run.get(&pool, TableId::new(2), RowId::new(1)).unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("magic")),
            "expected magic error on SpillRun::get, got {err:?}"
        );

        // 2. Corrupt block header length -> rejected by read_crc_block_exact.
        let mut bad_len = orig.clone();
        bad_len[SPILL_MAGIC_LEN] ^= 0x01;
        rewrite(&run.file, &bad_len);
        let err = run.cursor(&pool).next_item().unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { .. }),
            "expected StorageCorrupted on length header flip, got {err:?}"
        );

        // 3. Corrupt block payload -> rejected by CRC-32C.
        let mut bad_payload = orig;
        bad_payload[SPILL_MAGIC_LEN + SPILL_FRAME_HDR] ^= 0x80;
        rewrite(&run.file, &bad_payload);
        let err = run.cursor(&pool).next_item().unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC-32C")),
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
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("magic")),
            "expected magic error on KeySpillRun::cursor, got {err:?}"
        );
        let err = krun
            .get(&pool, TableId::new(1), &Key::from_bytes(b"a"))
            .unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("magic")),
            "expected magic error on KeySpillRun::get, got {err:?}"
        );

        let mut kbad_payload = korig;
        kbad_payload[SPILL_MAGIC_LEN + SPILL_FRAME_HDR] ^= 0x04;
        rewrite(&krun.file, &kbad_payload);
        let err = krun.cursor(&pool).next_item().unwrap_err();
        assert!(
            matches!(err, Error::StorageCorrupted { ref reason, .. } if reason.contains("CRC-32C")),
            "expected CRC-32C error on KeySpillRun payload flip, got {err:?}"
        );

        let _ = vfs.remove(&run.file);
        let _ = vfs.remove(&krun.file);
    }
}
