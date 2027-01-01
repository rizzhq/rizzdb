//! Spill filename, CRC-32C framing, and write/key entry codecs (`ADR-0081`).

use rizzdb_core::{ColumnId, Error, Key, Result, RowId, TableId, Timestamp, TxnId};
use rizzdb_log::Vfs;
use rizzdb_log::codec::{Reader, Writer, get_row, get_row_id, put_row, put_row_id};

use super::super::WriteOp;

/// Header length per flushed chunk in `SpillFile`: `payload_len: u32`, `crc32c: u32`,
/// `row_count: u32` (CRC covers `payload_len || row_count || payload`).
pub(super) const QUERY_SPILL_CHUNK_HDR: usize = 12;

/// 8-byte `docs/internals/storage-and-wal.md` magic header for transaction spill files (`SpillRun`, `KeySpillRun`,
/// `IdSpillBuffer`, `RowSpillBuffer`).
pub(super) const TXN_SPILL_MAGIC: [u8; 8] = *b"RZSPLT\0\x01";
/// 8-byte `docs/internals/storage-and-wal.md` magic header for query operator spill files (`SpillFile`).
pub(super) const QUERY_SPILL_MAGIC: [u8; 8] = *b"RZSPLQ\0\x01";
/// Byte length of every spill file's `RZ*` header magic.
pub(super) const SPILL_MAGIC_LEN: usize = 8;
/// Header length per CRC-32C framed spill block: `[payload_len: u32 LE][crc32c: u32 LE]`.
pub(super) const SPILL_FRAME_HDR: usize = 8;

const _: () = assert!(TXN_SPILL_MAGIC[0] == b'R' && TXN_SPILL_MAGIC[1] == b'Z');
const _: () = assert!(QUERY_SPILL_MAGIC[0] == b'R' && QUERY_SPILL_MAGIC[1] == b'Z');
const _: () = assert!(TXN_SPILL_MAGIC.len() == SPILL_MAGIC_LEN);
const _: () = assert!(QUERY_SPILL_MAGIC.len() == SPILL_MAGIC_LEN);

#[inline]
pub(super) fn spill_frame_crc(len: u32, payload: &[u8]) -> u32 {
    rizzdb_log::crc32c_append(rizzdb_log::crc32c(&len.to_le_bytes()), payload)
}

#[inline]
pub(super) fn query_spill_chunk_crc(len: u32, row_count: u32, payload: &[u8]) -> u32 {
    let mut hdr = [0u8; 8];
    hdr[0..4].copy_from_slice(&len.to_le_bytes());
    hdr[4..8].copy_from_slice(&row_count.to_le_bytes());
    rizzdb_log::crc32c_append(rizzdb_log::crc32c(&hdr), payload)
}

pub(super) fn check_spill_magic(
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

pub(super) fn spill_filename(txn_id: TxnId, seq: u32) -> String {
    format!("txn-spill-{:016x}-{seq:08x}.tmp", txn_id.get())
}

pub(super) fn spill_corrupt(file: &str, offset: u64, reason: impl std::fmt::Display) -> Error {
    Error::storage_corrupted(file.to_owned(), offset, reason.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpillDecodeError {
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

pub(super) fn encode_write_entry(w: &mut Writer, table: TableId, id: RowId, op: &WriteOp) {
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

pub(super) fn decode_write_entry(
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

pub(super) fn encode_key_entry(
    w: &mut Writer,
    table: TableId,
    key: &Key,
    count: u32,
    row_id: RowId,
) {
    w.u32(table.get());
    w.len(key.as_bytes().len());
    w.raw(key.as_bytes());
    w.u32(count);
    put_row_id(w, row_id);
}

pub(super) fn decode_key_entry(
    r: &mut Reader<'_>,
) -> std::result::Result<(TableId, Key, u32, RowId), SpillDecodeError> {
    let table = TableId::new(r.u32()?);
    let len = r.u32()? as usize;
    let key = Key::from_bytes(r.bytes(len)?);
    let count = r.u32()?;
    let row_id = get_row_id(r)?;
    Ok((table, key, count, row_id))
}

/// Poison-on-error sequential writer for temporary `RZ*` spill files (`docs/internals/storage-and-wal.md`).
pub(super) struct SpillFrameWriter {
    file: Box<dyn rizzdb_log::VfsFile>,
    name: String,
    pub(super) written: u64,
    poisoned: bool,
}

impl SpillFrameWriter {
    pub(super) fn create(vfs: &dyn Vfs, name: &str, magic: &[u8; 8]) -> Result<Self> {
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

    pub(super) fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::io(
                "write",
                self.name.clone(),
                "spill writer poisoned after an earlier write error",
            ));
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

    pub(super) fn write_frame(&mut self, bytes: &[u8]) -> Result<u64> {
        self.check_poisoned()?;
        let len = u32::try_from(bytes.len()).expect("spill block fits u32");
        let crc = spill_frame_crc(len, bytes);
        let mut hdr = [0u8; SPILL_FRAME_HDR];
        hdr[0..4].copy_from_slice(&len.to_le_bytes());
        hdr[4..8].copy_from_slice(&crc.to_le_bytes());
        self.append_parts(&hdr, bytes)
    }

    pub(super) fn write_query_chunk(&mut self, bytes: &[u8], row_count: u32) -> Result<u64> {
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

pub(super) fn read_crc_block_exact(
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

pub(super) fn read_crc_frame_seq(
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
