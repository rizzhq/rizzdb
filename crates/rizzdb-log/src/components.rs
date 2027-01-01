//! Component files: the system file codec and the streaming full-state table file writer and
//! reader.
//!
//! Both are small id-named files (`crate::files`): a 16-byte header, the body and the 32-byte
//! footer holding the body length, the record or row count and the body CRC. A writer fails
//! before any manifest references its file, so a failed write leaves an orphan and the previous
//! component in force (docs/internals/storage-and-wal.md).

use rizzdb_core::{Error, Result, Row, RowChunk, RowId, TableDef, TableId, Timestamp, TxnId};

use crate::codec::{
    Reader, Writer, decode_record, encode_record, get_row, get_row_id, put_row, put_row_id, row_len,
};
use crate::files::{
    FileId, FileKind, FileRef, SmallFileWriter, VerifiedSmallFile, corrupted, file_name,
    open_small_file,
};
use crate::history::CatalogHistory;
use crate::manifest::FullStateEntry;
use crate::record::Record;
use crate::vfs::Vfs;
use crate::wal::MAX_RECORD;

/// A decoded system component file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFile {
    /// The component's `replay_from` (the manifest's `checkpoint_ts`).
    pub replay_from: Timestamp,
    /// The next transaction id at `replay_from`.
    pub next_txn_id: TxnId,
    /// Every catalog record with `commit_ts ≤ replay_from`.
    pub history: CatalogHistory,
}

/// Encodes a system file body: `replay_from`, `next_txn_id`, then each catalog record of
/// `history` with `commit_ts ≤ replay_from` as `len: u32 | payload` (the WAL format 2 payload).
/// Returns the body and the record count (the footer's `count`).
pub fn encode_system_body(
    replay_from: Timestamp,
    next_txn_id: TxnId,
    history: &CatalogHistory,
) -> (Vec<u8>, u64) {
    let mut w = Writer::new();
    w.u64(replay_from.get());
    w.u64(next_txn_id.get());
    let records = history.records_through(replay_from);
    for r in records {
        let payload = encode_record(&Record::Catalog(r.clone()));
        w.len(payload.len());
        w.raw(&payload);
    }
    (w.into_bytes(), records.len() as u64)
}

/// Decodes a system file body holding `count` records. Checks: every payload a format 2
/// catalog record, ascending `commit_ts`, dense versions, each record valid against the history
/// before it ([`CatalogHistory::push`]), each `commit_ts ≤ replay_from`, the body consumed
/// exactly.
///
/// # Errors
///
/// The violated rule.
pub fn decode_system_body(
    body: &[u8],
    count: u64,
) -> std::result::Result<SystemFile, crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    let mut r = Reader::new(body);
    let replay_from = Timestamp::new(r.u64()?);
    let next_txn_id = TxnId::new(r.u64()?);
    // Each record takes at least its 4-byte length: reject an impossible count before looping.
    if count > (r.remaining() / 4) as u64 {
        return Err(E::SystemRecordCountOverflow {
            count,
            remaining: r.remaining(),
        });
    }
    let mut history = CatalogHistory::default();
    for i in 0..count {
        let len = r.u32()? as usize;
        let payload = r.bytes(len)?;
        let record = match decode_record(payload).map_err(|e| E::SystemRecord {
            index: i,
            detail: e.to_string(),
        })? {
            Record::Catalog(c) => c,
            Record::Commit(c) => {
                return Err(E::SystemCommitRecord {
                    index: i,
                    commit_ts: c.commit_ts,
                });
            }
        };
        if record.commit_ts > replay_from {
            return Err(E::SystemRecordAfterReplayFrom {
                index: i,
                commit_ts: record.commit_ts,
                replay_from,
            });
        }
        history.push(&record).map_err(|e| E::SystemRecord {
            index: i,
            detail: e.to_string(),
        })?;
    }
    r.finish()?;
    Ok(SystemFile {
        replay_from,
        next_txn_id,
        history,
    })
}

/// Writes system file `<id>.sys` (header, body, footer, `sync`) for the catalog history at
/// `replay_from`; the caller syncs the directory before a manifest references it.
///
/// # Errors
///
/// The file's I/O errors.
pub fn write_system_file(
    vfs: &dyn Vfs,
    id: FileId,
    replay_from: Timestamp,
    next_txn_id: TxnId,
    history: &CatalogHistory,
) -> Result<FileRef> {
    let (body, count) = encode_system_body(replay_from, next_txn_id, history);
    let mut w = SmallFileWriter::create(vfs, FileKind::System, id)?;
    w.append(&body)?;
    w.finish(count)
}

/// Opens, verifies and decodes the system file `file` of a manifest at `checkpoint_ts`: the
/// envelope checks of [`open_small_file`] (`names` is the sorted directory listing), the body
/// CRC, [`decode_system_body`]'s rules and `replay_from == checkpoint_ts`.
///
/// # Errors
///
/// `CheckpointCorrupted` naming the file and the failed check, or an I/O error.
pub fn read_system_file(
    vfs: &dyn Vfs,
    names: &[String],
    file: &FileRef,
    checkpoint_ts: Timestamp,
) -> Result<SystemFile> {
    let f = open_small_file(vfs, names, FileKind::System, file)?;
    let body = f.read_body()?;
    let sys = decode_system_body(&body, f.footer.count).map_err(|e| corrupted(&f.name, e))?;
    if sys.replay_from.get() == u64::MAX {
        return Err(corrupted(&f.name, "replay_from at u64::MAX cannot advance"));
    }
    if sys.replay_from != checkpoint_ts {
        return Err(corrupted(
            &f.name,
            format!(
                "replay_from {}, manifest checkpoint_ts {checkpoint_ts}",
                sys.replay_from
            ),
        ));
    }
    Ok(sys)
}

/// The fixed fields at the start of a full-state table file's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableFileHeader {
    /// The table.
    pub table: TableId,
    /// Commit timestamp of the table's `CreateTable`.
    pub created_at: Timestamp,
    /// The checkpoint timestamp the file was written at; a carried-forward entry keeps the
    /// file, so the rule against the entry is `written_at ≤ replay_from`.
    pub written_at: Timestamp,
    /// The table's next row sequence at `written_at` (rule: `≤` the entry's).
    pub next_sequence: u64,
}

/// Encoded length of [`TableFileHeader`].
pub const TABLE_HEADER_LEN: usize = 4 + 8 + 8 + 8;
/// Smallest encoded row: `RowId` (8), `commit_ts` (8), an empty row (4).
const MIN_ROW_LEN: usize = 8 + 8 + 4;
/// The writer appends its buffer once it holds at least this many encoded bytes.
pub const WRITE_BUFFER: usize = 1 << 20;
/// The reader reads the body in slices of this many bytes.
pub const READ_SLICE: usize = 1 << 20;

impl TableFileHeader {
    fn encode(&self, w: &mut Writer) {
        w.u32(self.table.get());
        w.u64(self.created_at.get());
        w.u64(self.written_at.get());
        w.u64(self.next_sequence);
    }

    fn decode(r: &mut Reader<'_>) -> std::result::Result<Self, crate::CodecError> {
        Ok(Self {
            table: TableId::new(r.u32()?),
            created_at: Timestamp::new(r.u64()?),
            written_at: Timestamp::new(r.u64()?),
            next_sequence: r.u64()?,
        })
    }

    /// The per-row rules (the chunk contract's row part plus the sequence bound):
    /// `after` the previous row, `sequence < next_sequence`,
    /// `created_at < commit_ts ≤ written_at`.
    fn check_row(
        &self,
        last: Option<RowId>,
        row_id: RowId,
        ts: Timestamp,
    ) -> std::result::Result<(), crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        if last.is_some_and(|l| l >= row_id) {
            return Err(E::UnsortedComponentRow { row_id, prev: last });
        }
        if row_id.sequence >= self.next_sequence {
            return Err(E::RowSequenceOutOfBounds {
                row_id,
                next_sequence: self.next_sequence,
            });
        }
        if ts <= self.created_at || ts > self.written_at {
            return Err(E::RowTimestampOutOfLifetime {
                row_id,
                ts,
                created_at: self.created_at,
                written_at: self.written_at,
            });
        }
        Ok(())
    }
}

/// Streams a full-state table file `<id>.tbl`:
/// [`TableFileWriter::new`] → [`TableFileWriter::push_chunk`] for every chunk of the table
/// at `written_at` → [`TableFileWriter::finish`]. Rows are encoded into a buffer that is
/// appended once it holds [`WRITE_BUFFER`] bytes, so the writer holds at most one chunk (the
/// caller's) and `WRITE_BUFFER` plus one row of encoded bytes ([`TableFileWriter::max_buffered`]).
///
/// The chunk contract is checked while writing: rows strictly ascending and after
/// the chunk's start, `sequence < next_sequence`, `commit_ts` within
/// `(created_at, written_at]`, resume points advancing past every row returned. A violation
/// fails with `CheckpointCorrupted` naming the file and poisons the writer, so no
/// [`FileRef`] for it is ever produced: the file stays an orphan and the previous component in
/// force.
pub struct TableFileWriter {
    file: SmallFileWriter,
    header: TableFileHeader,
    buf: Writer,
    buffered: usize,
    max_buffered: usize,
    rows: u64,
    /// Where the next chunk starts (exclusive): the last resume point.
    after: Option<RowId>,
    /// The last row written.
    last: Option<RowId>,
    /// The chunk without a resume point (the table's end) was pushed.
    done: bool,
    failed: bool,
}

impl TableFileWriter {
    /// Creates `<id>.tbl` and buffers the body's fixed fields.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` if `created_at > written_at`; the create's I/O errors.
    pub fn new(vfs: &dyn Vfs, id: FileId, header: TableFileHeader) -> Result<Self> {
        // Checked before the create, so a bad header leaves no file behind.
        if header.created_at > header.written_at {
            return Err(corrupted(
                &file_name(id, FileKind::Table),
                format!(
                    "table {} created at {} after written_at {}",
                    header.table, header.created_at, header.written_at
                ),
            ));
        }
        let file = SmallFileWriter::create(vfs, FileKind::Table, id)?;
        let mut buf = Writer::new();
        header.encode(&mut buf);
        Ok(Self {
            file,
            header,
            buf,
            buffered: TABLE_HEADER_LEN,
            max_buffered: TABLE_HEADER_LEN,
            rows: 0,
            after: None,
            last: None,
            done: false,
            failed: false,
        })
    }

    /// The file's name.
    pub fn name(&self) -> &str {
        self.file.name()
    }

    /// The body's fixed fields.
    pub fn header(&self) -> &TableFileHeader {
        &self.header
    }

    /// Where the next chunk starts (exclusive; `None`: the table's start). Pass it to the
    /// chunk source.
    pub fn resume_after(&self) -> Option<RowId> {
        self.after
    }

    /// Whether the table's last chunk (one without a resume point) was pushed.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Rows written so far.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The largest number of encoded bytes the writer buffered (exit criterion 9: at most
    /// [`WRITE_BUFFER`] plus one encoded row).
    pub fn max_buffered(&self) -> usize {
        self.max_buffered
    }

    fn contract(&mut self, reason: String) -> Error {
        self.failed = true;
        corrupted(self.file.name(), format!("chunk contract: {reason}"))
    }

    /// Writes the chunk read at [`TableFileWriter::resume_after`]; returns where the next
    /// chunk starts, or `None` after the table's last chunk.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` for a chunk contract violation, a chunk after the last one or a
    /// writer that failed before; the append's I/O errors. Every error poisons the writer.
    pub fn push_chunk(&mut self, chunk: &RowChunk) -> Result<Option<RowId>> {
        if self.failed {
            return Err(corrupted(
                self.file.name(),
                "writer poisoned by an earlier error",
            ));
        }
        if self.done {
            return Err(self.contract("a chunk after the table's last chunk".to_owned()));
        }
        let start = self.after;
        for (row_id, ts, row) in &chunk.rows {
            if start.is_some_and(|a| a >= *row_id) {
                return Err(self.contract(format!(
                    "table {}: {row_id:?} is not after the chunk start {start:?}",
                    self.header.table
                )));
            }
            if let Err(e) = self.header.check_row(self.last, *row_id, *ts) {
                return Err(self.contract(format!("table {}: {e}", self.header.table)));
            }
            put_row_id(&mut self.buf, *row_id);
            self.buf.u64(ts.get());
            put_row(&mut self.buf, row);
            self.buffered += 8 + 8 + row_len(row);
            self.max_buffered = self.max_buffered.max(self.buffered);
            self.rows += 1;
            self.last = Some(*row_id);
            if self.buffered >= WRITE_BUFFER {
                self.flush()?;
            }
        }
        match chunk.resume_after {
            None => {
                self.done = true;
                Ok(None)
            }
            // The next chunk starts after every row of this one and strictly after the
            // previous resume point, so the scan terminates.
            Some(next) if self.last.is_none_or(|l| l <= next) && start.is_none_or(|a| a < next) => {
                self.after = Some(next);
                Ok(Some(next))
            }
            Some(next) => Err(self.contract(format!(
                "table {}: resume point {next:?} after {start:?} does not advance past the rows",
                self.header.table
            ))),
        }
    }

    /// Pushes chunks from `next_chunk(resume_after)` until the table's last chunk.
    ///
    /// # Errors
    ///
    /// The source's errors (the writer is poisoned) and [`TableFileWriter::push_chunk`]'s.
    pub fn push_all(
        &mut self,
        mut next_chunk: impl FnMut(Option<RowId>) -> Result<RowChunk>,
    ) -> Result<()> {
        while !self.done {
            let chunk = next_chunk(self.after).inspect_err(|_| self.failed = true)?;
            self.push_chunk(&chunk)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let bytes = std::mem::take(&mut self.buf).into_bytes();
        debug_assert_eq!(bytes.len(), self.buffered);
        self.buffered = 0;
        self.file.append(&bytes).inspect_err(|_| self.failed = true)
    }

    /// Appends the rest of the buffer and the footer, syncs the file and returns its
    /// reference.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` if the table's last chunk was not pushed or the writer failed
    /// before; the I/O errors of [`SmallFileWriter::finish`].
    pub fn finish(mut self) -> Result<FileRef> {
        if self.failed {
            return Err(corrupted(
                self.file.name(),
                "writer poisoned by an earlier error",
            ));
        }
        if !self.done {
            return Err(self.contract("finished before the table's last chunk".to_owned()));
        }
        self.flush()?;
        self.file.finish(self.rows)
    }
}

/// Streams the rows of a full-state table file. `open`
/// verifies the envelope (reference, footer, header) and the body's fixed fields against the
/// manifest entry and the catalog; [`TableFileReader::next_row`] reads the body in
/// [`READ_SLICE`] slices and checks every row; the body CRC, the row count and the body length
/// are checked when the last row was read, before `next_row` returns `None`. A caller must
/// read to `None` before it uses the rows (a failure aborts the open). Memory: one slice and
/// at most one partly read row.
///
/// Primary key uniqueness is not checked here (it needs every key); the loading authority
/// checks it.
pub struct TableFileReader {
    file: VerifiedSmallFile,
    header: TableFileHeader,
    def: TableDef,
    buf: Vec<u8>,
    pos: usize,
    /// Body bytes read from the file.
    read: u64,
    crc: u32,
    rows: u64,
    last: Option<RowId>,
    done: bool,
}

impl TableFileReader {
    /// Opens the file of `entry` for table `def` created at `created_at`. Checks the
    /// envelope ([`open_small_file`]; `names` is the sorted directory listing) and the body's
    /// fixed fields: table id equal to the entry's and the definition's, `created_at` equal,
    /// `created_at ≤ written_at ≤ entry.replay_from`, `next_sequence ≤ entry.next_sequence`,
    /// a row count that fits the body.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file (or the entry, if it has no file) and the failed
    /// check; I/O errors.
    pub fn open(
        vfs: &dyn Vfs,
        names: &[String],
        entry: &FullStateEntry,
        def: &TableDef,
        created_at: Timestamp,
    ) -> Result<Self> {
        let Some(file_ref) = entry.file else {
            return Err(corrupted(
                &format!("table {} entry", entry.table),
                "full-state entry without a file",
            ));
        };
        let file = open_small_file(vfs, names, FileKind::Table, &file_ref)?;
        let name = file.name.clone();
        let body_len = file.footer.body_len;
        if body_len < TABLE_HEADER_LEN as u64 {
            return Err(corrupted(&name, "body shorter than the table header"));
        }
        let first = usize::try_from(body_len.min(READ_SLICE as u64)).expect("bounded by a slice");
        let buf = file.read_body_at(0, first)?;
        let header = TableFileHeader::decode(&mut Reader::new(&buf))
            .map_err(|e| corrupted(&name, format!("table header: {e}")))?;
        let check = |ok: bool, reason: String| {
            if ok {
                Ok(())
            } else {
                Err(corrupted(&name, reason))
            }
        };
        check(
            header.table == entry.table && header.table == def.id,
            format!(
                "table {} in the file, entry table {}, definition table {}",
                header.table, entry.table, def.id
            ),
        )?;
        check(
            header.created_at == created_at,
            format!(
                "created_at {}, catalog says {created_at}",
                header.created_at
            ),
        )?;
        check(
            header.created_at <= header.written_at && header.written_at <= entry.replay_from,
            format!(
                "written_at {} outside [created_at {created_at}, replay_from {}]",
                header.written_at, entry.replay_from
            ),
        )?;
        check(
            header.next_sequence <= entry.next_sequence,
            format!(
                "next_sequence {} above the entry's {}",
                header.next_sequence, entry.next_sequence
            ),
        )?;
        let rows_room = (body_len - TABLE_HEADER_LEN as u64) / MIN_ROW_LEN as u64;
        check(
            file.footer.count <= rows_room,
            format!(
                "{} rows do not fit in {body_len} body bytes",
                file.footer.count
            ),
        )?;
        let crc = crate::crc32c_append(file.header_crc(), &buf);
        Ok(Self {
            header,
            def: def.clone(),
            read: buf.len() as u64,
            buf,
            pos: TABLE_HEADER_LEN,
            crc,
            rows: 0,
            last: None,
            done: false,
            file,
        })
    }

    /// The body's fixed fields.
    pub fn header(&self) -> &TableFileHeader {
        &self.header
    }

    /// The file's name.
    pub fn name(&self) -> &str {
        &self.file.name
    }

    /// The row count the footer records.
    pub fn count(&self) -> u64 {
        self.file.footer.count
    }

    fn fail(&mut self, reason: String) -> Error {
        self.done = true;
        corrupted(&self.file.name, reason)
    }

    /// Reads the next slice, dropping the consumed bytes; `false` at the body's end.
    fn refill(&mut self) -> Result<bool> {
        let left = self.file.footer.body_len - self.read;
        if left == 0 {
            return Ok(false);
        }
        let n = usize::try_from(left.min(READ_SLICE as u64)).expect("bounded by a slice");
        let slice = self.file.read_body_at(self.read, n)?;
        self.crc = crate::crc32c_append(self.crc, &slice);
        self.read += n as u64;
        self.buf.drain(..self.pos);
        self.pos = 0;
        self.buf.extend_from_slice(&slice);
        Ok(true)
    }

    /// The next row, or `None` after the last one once the row count, the body length and the
    /// body CRC were checked.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the failed check (a row that does not decode,
    /// breaks the order or lifetime rules or fails the definition's `check_row`, a count or CRC
    /// mismatch); I/O errors. After an error the reader yields nothing more.
    pub fn next_row(&mut self) -> Result<Option<(RowId, Timestamp, Row)>> {
        if self.done {
            return Ok(None);
        }
        if self.rows == self.file.footer.count {
            return self.finish().map(|()| None);
        }
        loop {
            let mut r = Reader::new(&self.buf[self.pos..]);
            let decoded = (|| {
                let id = get_row_id(&mut r)?;
                let ts = Timestamp::new(r.u64()?);
                let row = get_row(&mut r)?;
                Ok::<_, crate::CodecError>((id, ts, row))
            })();
            let consumed = self.buf.len() - self.pos - r.remaining();
            match decoded {
                Ok((row_id, ts, row)) => {
                    self.pos += consumed;
                    let row_no = self.rows;
                    if let Err(e) = self.header.check_row(self.last, row_id, ts) {
                        return Err(self.fail(format!("row {row_no}: {e}")));
                    }
                    // A row stored before an ADD is short and one stored before a
                    // DROP holds a value in the dropped slot; checked as the definition reads it.
                    if row.values().len() > self.def.columns.len() {
                        return Err(self.fail(format!(
                            "row {row_no}: {row_id:?}: {} values, the table has {} slots",
                            row.values().len(),
                            self.def.columns.len()
                        )));
                    }
                    if let Err(e) = self.def.check_row(&self.def.conform(&row)) {
                        return Err(self.fail(format!("row {row_no}: {row_id:?}: {e}")));
                    }
                    self.rows += 1;
                    self.last = Some(row_id);
                    return Ok(Some((row_id, ts, row)));
                }
                Err(e) => {
                    // A row cut by the slice boundary: read on. A row never exceeds a WAL
                    // record, which bounds the partial row held.
                    let pending = self.buf.len() - self.pos;
                    let refilled = match self.refill() {
                        Ok(more) => more,
                        Err(err) => {
                            self.done = true;
                            return Err(err);
                        }
                    };
                    if !refilled || pending > MAX_RECORD {
                        let row_no = self.rows;
                        return Err(self.fail(format!("row {row_no}: {e}")));
                    }
                }
            }
        }
    }

    /// Checks after the last row: the body consumed exactly, the body CRC.
    fn finish(&mut self) -> Result<()> {
        if self.pos != self.buf.len() || self.read != self.file.footer.body_len {
            return Err(self.fail(format!(
                "bytes after the {} rows the footer counts",
                self.file.footer.count
            )));
        }
        if self.crc != self.file.footer.body_crc {
            return Err(self.fail("body CRC".to_owned()));
        }
        self.done = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{CatalogChange, CatalogRecord};
    use crate::sim::SimVfs;
    use proptest::prelude::*;
    use rizzdb_core::{CatalogVersion, ColumnDef, ColumnId, DataType, IndexDef, IndexId, Value};
    use rizzdb_seed::{for_each_seed, splitmix64};

    fn table_def(id: u32) -> TableDef {
        TableDef {
            id: TableId::new(id),
            name: rizzdb_core::ObjectName::in_public(format!("t{id}")),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "v".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(id)),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn row(key: i64, text: &str) -> Row {
        Row::new(vec![Value::Int64(key), Value::text(text)])
    }

    fn history(n: u64) -> CatalogHistory {
        let mut h = CatalogHistory::default();
        let mut next_index = 0u32;
        for i in 0..n {
            let change = if i % 3 == 2 {
                let id = next_index;
                next_index += 1;
                CatalogChange::CreateIndex(IndexDef {
                    id: IndexId::new(id),
                    name: format!("i{i}"),
                    table: TableId::new(0),
                    kind: rizzdb_core::IndexKind::Bitmap {
                        columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(0))],
                    },
                })
            } else {
                let tables =
                    u32::try_from(h.meta_at(Timestamp::new(u64::MAX)).tables.len()).unwrap();
                let pk_id = IndexId::new(next_index);
                next_index += 1;
                let mut table = table_def(tables);
                table.primary_key_index = Some(pk_id);
                let pk_index = IndexDef {
                    id: pk_id,
                    name: format!("{}_pkey", table.name),
                    table: table.id,
                    kind: rizzdb_core::IndexKind::ordered_plain(
                        vec![ColumnId::new(0)],
                        vec![false],
                        true,
                    ),
                };
                CatalogChange::CreateTableWithIndexes {
                    table,
                    indexes: vec![pk_index],
                }
            };
            h.push(&CatalogRecord {
                commit_ts: Timestamp::new(2 * i + 1),
                catalog_version: CatalogVersion::new(i + 1),
                change,
            })
            .unwrap();
        }
        h
    }

    fn reason(e: Error) -> String {
        match e {
            Error::CheckpointCorrupted(c) => c.reason,
            other => panic!("expected CheckpointCorrupted, got {other:?}"),
        }
    }

    const CREATED: u64 = 10;
    const WRITTEN: u64 = 1_000;

    fn header(next_sequence: u64) -> TableFileHeader {
        TableFileHeader {
            table: TableId::new(0),
            created_at: Timestamp::new(CREATED),
            written_at: Timestamp::new(WRITTEN),
            next_sequence,
        }
    }

    fn entry(file: FileRef, replay_from: u64, next_sequence: u64) -> FullStateEntry {
        FullStateEntry {
            table: TableId::new(0),
            replay_from: Timestamp::new(replay_from),
            next_sequence,
            file: Some(file),
        }
    }

    type Rows = Vec<(RowId, Timestamp, Row)>;

    fn rid(seq: u64) -> RowId {
        RowId::new(seq)
    }

    /// Writes `rows` in chunks of `chunk` rows.
    fn write_rows(
        vfs: &dyn Vfs,
        id: u64,
        rows: &Rows,
        chunk: usize,
        next_seq: u64,
    ) -> (FileRef, usize) {
        let mut w = TableFileWriter::new(vfs, FileId(id), header(next_seq)).unwrap();
        let mut at: usize = 0;
        w.push_all(|after| {
            assert_eq!(after, at.checked_sub(1).map(|i| rows[i].0));
            let end = (at + chunk).min(rows.len());
            let c = RowChunk {
                rows: rows[at..end].to_vec(),
                resume_after: (end < rows.len()).then(|| rows[end - 1].0),
            };
            at = end;
            Ok(c)
        })
        .unwrap();
        let max = w.max_buffered();
        (w.finish().unwrap(), max)
    }

    fn read_rows(vfs: &dyn Vfs, e: &FullStateEntry) -> Result<Rows> {
        let mut r =
            TableFileReader::open(vfs, &vfs.list()?, e, &table_def(0), Timestamp::new(CREATED))?;
        let mut out = Vec::new();
        while let Some(row) = r.next_row()? {
            out.push(row);
        }
        assert_eq!(r.next_row()?, None);
        Ok(out)
    }

    /// Exit criterion 9: 100 000 rows in chunks of 1–1 024 rows; the writer buffers at most
    /// `WRITE_BUFFER` plus one row, the reader yields the rows.
    #[test]
    fn streaming_100k_rows_bounded_buffer() {
        for_each_seed(1, |seed| {
            let mut s = seed;
            let mut next = || {
                s = splitmix64(s);
                s
            };
            let rows: Rows = (0..20_000u64)
                .map(|i| {
                    let text = "x".repeat(usize::try_from(140 + next() % 40).unwrap());
                    (
                        rid(2 * i + next() % 2),
                        Timestamp::new(CREATED + 1 + next() % (WRITTEN - CREATED)),
                        row(i64::try_from(i).unwrap(), &text),
                    )
                })
                .collect();
            let max_row = rows.iter().map(|(_, _, r)| 20 + row_len(r)).max().unwrap();
            let vfs = SimVfs::new(seed);
            let mut w = TableFileWriter::new(&vfs, FileId(3), header(200_001)).unwrap();
            let mut at = 0;
            while !w.is_done() {
                let n = usize::try_from(next() % 1_024 + 1).unwrap();
                let end = (at + n).min(rows.len());
                let chunk = RowChunk {
                    rows: rows[at..end].to_vec(),
                    resume_after: (end < rows.len()).then(|| rows[end - 1].0),
                };
                at = end;
                w.push_chunk(&chunk).unwrap();
            }
            let max = w.max_buffered();
            assert!(max <= WRITE_BUFFER + max_row, "buffered {max}");
            // The file is larger than the buffer, so the bound is not trivial.
            let file = w.finish().unwrap();
            assert!(
                file.len > 2 * WRITE_BUFFER as u64,
                "file of {} bytes",
                file.len
            );
            assert_eq!(
                read_rows(&vfs, &entry(file, WRITTEN, 200_001)).unwrap(),
                rows
            );
        });
    }

    #[test]
    fn empty_table_and_resume_points_between_rows() {
        let vfs = SimVfs::new(1);
        let (file, _) = write_rows(&vfs, 4, &Vec::new(), 8, 0);
        assert_eq!(
            read_rows(&vfs, &entry(file, WRITTEN, 0)).unwrap(),
            Vec::new()
        );
        // Empty chunks whose resume points skip ahead (deleted rows) are allowed.
        let mut w = TableFileWriter::new(&vfs, FileId(5), header(10)).unwrap();
        let r1 = (rid(1), Timestamp::new(CREATED + 1), row(1, "a"));
        let r7 = (rid(7), Timestamp::new(WRITTEN), row(7, "b"));
        let chunks = [
            RowChunk {
                rows: vec![r1.clone()],
                resume_after: Some(rid(3)),
            },
            RowChunk {
                rows: vec![],
                resume_after: Some(rid(5)),
            },
            RowChunk {
                rows: vec![r7.clone()],
                resume_after: None,
            },
        ];
        for c in &chunks {
            w.push_chunk(c).unwrap();
        }
        let file = w.finish().unwrap();
        // A carried-forward entry: replay_from above written_at, next_sequence above.
        assert_eq!(
            read_rows(&vfs, &entry(file, WRITTEN + 50, 20)).unwrap(),
            vec![r1, r7]
        );
    }

    /// Every contract violation fails with `CheckpointCorrupted` naming the file, and the
    /// writer produces no `FileRef` afterwards.
    #[test]
    fn contract_violations_fail_and_poison_the_writer() {
        let ok = |seq: u64| (rid(seq), Timestamp::new(CREATED + 1), row(1, "a"));
        let at = |seq: u64, ts: u64| (rid(seq), Timestamp::new(ts), row(1, "a"));
        let chunk = |rows: Vec<(RowId, Timestamp, Row)>, resume: Option<u64>| RowChunk {
            rows,
            resume_after: resume.map(rid),
        };
        let cases: Vec<(Vec<RowChunk>, &str)> = vec![
            (vec![chunk(vec![ok(2), ok(1)], None)], "does not follow"),
            (vec![chunk(vec![ok(2), ok(2)], None)], "does not follow"),
            (
                vec![chunk(vec![ok(2)], Some(5)), chunk(vec![ok(4)], None)],
                "not after the chunk start",
            ),
            (vec![chunk(vec![ok(100)], None)], "not below next_sequence"),
            (
                vec![chunk(vec![at(1, CREATED)], None)],
                "outside the table's lifetime",
            ),
            (
                vec![chunk(vec![at(1, WRITTEN + 1)], None)],
                "outside the table's lifetime",
            ),
            (vec![chunk(vec![ok(3)], Some(2))], "does not advance"),
            (
                vec![chunk(vec![], Some(4)), chunk(vec![], Some(4))],
                "does not advance",
            ),
            (
                vec![chunk(vec![], None), chunk(vec![], None)],
                "after the table's last chunk",
            ),
        ];
        for (i, (chunks, rule)) in cases.into_iter().enumerate() {
            let vfs = SimVfs::new(2);
            let id = FileId(10 + i as u64);
            let mut w = TableFileWriter::new(&vfs, id, header(50)).unwrap();
            let err = chunks
                .iter()
                .find_map(|c| w.push_chunk(c).err())
                .unwrap_or_else(|| panic!("case {i} accepted"));
            match err {
                Error::CheckpointCorrupted(c) => {
                    assert_eq!(c.file, file_name(id, FileKind::Table));
                    assert!(
                        c.reason.contains(rule),
                        "case {i}: {} does not name {rule}",
                        c.reason
                    );
                }
                other => panic!("case {i}: {other:?}"),
            }
            assert!(reason(w.push_chunk(&chunk(vec![], None)).unwrap_err()).contains("poisoned"));
            assert!(reason(w.finish().unwrap_err()).contains("poisoned"));
        }
        // Finishing early, a source error, and a header with created_at > written_at.
        let vfs = SimVfs::new(3);
        let mut w = TableFileWriter::new(&vfs, FileId(40), header(50)).unwrap();
        w.push_chunk(&chunk(vec![ok(1)], Some(1))).unwrap();
        assert!(reason(w.finish().unwrap_err()).contains("before the table's last chunk"));
        let mut w = TableFileWriter::new(&vfs, FileId(41), header(50)).unwrap();
        let err = w.push_all(|_| Err(Error::Poisoned)).unwrap_err();
        assert!(matches!(err, Error::Poisoned));
        assert!(reason(w.finish().unwrap_err()).contains("poisoned"));
        let bad = TableFileHeader {
            created_at: Timestamp::new(WRITTEN + 1),
            ..header(0)
        };
        assert!(
            reason(TableFileWriter::new(&vfs, FileId(42), bad).err().unwrap())
                .contains("after written_at")
        );
        assert!(
            !vfs.list()
                .unwrap()
                .contains(&file_name(FileId(42), FileKind::Table))
        );
    }

    #[test]
    fn failed_append_poisons_the_writer() {
        let vfs = SimVfs::new(4);
        let rows: Rows = (0..60_000u64)
            .map(|i| (rid(i), Timestamp::new(CREATED + 1), row(1, "abcdefgh")))
            .collect();
        let mut w = TableFileWriter::new(&vfs, FileId(6), header(60_000)).unwrap();
        vfs.fail_writes(1.0);
        let c = RowChunk {
            rows,
            resume_after: None,
        };
        assert!(w.push_chunk(&c).is_err());
        vfs.clear_faults();
        assert!(reason(w.finish().unwrap_err()).contains("poisoned"));
    }

    /// The entry and catalog checks of `open`, each named.
    #[test]
    fn open_checks_the_entry_and_catalog() {
        let vfs = SimVfs::new(5);
        let rows: Rows = vec![(rid(0), Timestamp::new(CREATED + 1), row(1, "a"))];
        let (file, _) = write_rows(&vfs, 7, &rows, 4, 5);
        let names = vfs.list().unwrap();
        let open = |e: &FullStateEntry, def: &TableDef, created: u64| {
            TableFileReader::open(&vfs, &names, e, def, Timestamp::new(created))
                .err()
                .map(reason)
        };
        let def = table_def(0);
        assert_eq!(open(&entry(file, WRITTEN, 5), &def, CREATED), None);
        let other_table = FullStateEntry {
            table: TableId::new(1),
            ..entry(file, WRITTEN, 5)
        };
        assert!(
            open(&other_table, &def, CREATED)
                .unwrap()
                .contains("entry table 1")
        );
        assert!(
            open(&entry(file, WRITTEN, 5), &table_def(2), CREATED)
                .unwrap()
                .contains("definition table 2")
        );
        assert!(
            open(&entry(file, WRITTEN, 5), &def, CREATED + 1)
                .unwrap()
                .contains("created_at")
        );
        assert!(
            open(&entry(file, WRITTEN - 1, 5), &def, CREATED)
                .unwrap()
                .contains("written_at")
        );
        assert!(
            open(&entry(file, WRITTEN, 4), &def, CREATED)
                .unwrap()
                .contains("next_sequence 5 above")
        );
        let no_file = FullStateEntry {
            file: None,
            ..entry(file, WRITTEN, 5)
        };
        assert!(
            open(&no_file, &def, CREATED)
                .unwrap()
                .contains("without a file")
        );
        // A row the definition rejects (a NULL key) is named by the reader.
        let bad: Rows = vec![(
            rid(0),
            Timestamp::new(CREATED + 1),
            Row::new(vec![Value::Null, Value::Null]),
        )];
        let (file, _) = write_rows(&vfs, 8, &bad, 4, 5);
        let err = reason(read_rows(&vfs, &entry(file, WRITTEN, 5)).unwrap_err());
        assert!(err.starts_with("row 0:"), "{err}");
    }

    fn arb_rows() -> impl Strategy<Value = Rows> {
        prop::collection::vec((1u64..4, CREATED + 1..=WRITTEN, ".{0,5}"), 0..6).prop_map(|v| {
            let mut seq = 0;
            v.into_iter()
                .enumerate()
                .map(|(i, (gap, ts, text))| {
                    seq += gap;
                    (
                        rid(seq),
                        Timestamp::new(ts),
                        row(i64::try_from(i).unwrap(), &text),
                    )
                })
                .collect()
        })
    }

    /// Replaces file `name`'s bytes.
    fn rewrite(vfs: &SimVfs, name: &str, bytes: &[u8]) {
        vfs.overwrite(name, bytes.to_vec());
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// Table files round-trip; every truncation and every single-bit flip of the file
        /// fails the read with `CheckpointCorrupted`.
        #[test]
        fn slow_table_file_round_trip_truncation_and_bit_flips(rows in arb_rows(), chunk in 1usize..4) {
            let vfs = SimVfs::new(6);
            let (file, _) = write_rows(&vfs, 9, &rows, chunk, 20);
            let e = entry(file, WRITTEN, 20);
            prop_assert_eq!(&read_rows(&vfs, &e).unwrap(), &rows);
            let name = file_name(FileId(9), FileKind::Table);
            let bytes = vfs.open(&name).unwrap().read_all().unwrap();
            for cut in 0..bytes.len() {
                rewrite(&vfs, &name, &bytes[..cut]);
                let detected = matches!(read_rows(&vfs, &e), Err(Error::CheckpointCorrupted(_)));
                prop_assert!(detected, "cut {} undetected", cut);
            }
            for bit in 0..bytes.len() * 8 {
                let mut flipped = bytes.clone();
                flipped[bit / 8] ^= 1 << (bit % 8);
                rewrite(&vfs, &name, &flipped);
                let detected = matches!(read_rows(&vfs, &e), Err(Error::CheckpointCorrupted(_)));
                prop_assert!(detected, "bit {} undetected", bit);
            }
        }

        /// System files round-trip (the history up to `replay_from`); every truncation and
        /// every single-bit flip fails with `CheckpointCorrupted`.
        #[test]
        fn slow_system_file_round_trip_truncation_and_bit_flips(n in 0u64..5, extra in 0u64..4, txn in any::<u64>()) {
            let vfs = SimVfs::new(7);
            let h = history(n + extra);
            let replay_from = Timestamp::new(2 * n);
            let file = write_system_file(&vfs, FileId(2), replay_from, TxnId::new(txn), &h).unwrap();
            let names = vfs.list().unwrap();
            let sys = read_system_file(&vfs, &names, &file, replay_from).unwrap();
            prop_assert_eq!(sys.replay_from, replay_from);
            prop_assert_eq!(sys.next_txn_id, TxnId::new(txn));
            prop_assert_eq!(sys.history.records(), h.records_through(replay_from));
            prop_assert_eq!(sys.history.records().len() as u64, n);
            let name = file_name(FileId(2), FileKind::System);
            let bytes = vfs.open(&name).unwrap().read_all().unwrap();
            for cut in 0..bytes.len() {
                rewrite(&vfs, &name, &bytes[..cut]);
                let detected = matches!(
                    read_system_file(&vfs, &names, &file, replay_from),
                    Err(Error::CheckpointCorrupted(_))
                );
                prop_assert!(detected, "cut {} undetected", cut);
            }
            for bit in 0..bytes.len() * 8 {
                let mut flipped = bytes.clone();
                flipped[bit / 8] ^= 1 << (bit % 8);
                rewrite(&vfs, &name, &flipped);
                let detected = matches!(
                    read_system_file(&vfs, &names, &file, replay_from),
                    Err(Error::CheckpointCorrupted(_))
                );
                prop_assert!(detected, "bit {} undetected", bit);
            }
        }
    }

    #[test]
    fn system_file_checks_are_named() {
        let vfs = SimVfs::new(8);
        let h = history(3);
        let ts = Timestamp::new(10);
        let file = write_system_file(&vfs, FileId(1), ts, TxnId::new(4), &h).unwrap();
        let names = vfs.list().unwrap();
        assert!(
            reason(read_system_file(&vfs, &names, &file, Timestamp::new(9)).unwrap_err())
                .contains("replay_from 10, manifest checkpoint_ts 9")
        );
        // Wrong id or reference: the envelope checks of item 1, named.
        let other = FileRef {
            id: FileId(2),
            ..file
        };
        assert_eq!(
            reason(read_system_file(&vfs, &names, &other, ts).unwrap_err()),
            "file missing"
        );

        // Crafted bodies with valid envelopes, each breaking one decode rule.
        let rec = |r: &CatalogRecord| encode_record(&Record::Catalog(r.clone()));
        let body = |replay: u64, payloads: &[Vec<u8>]| {
            let mut w = Writer::new();
            w.u64(replay);
            w.u64(0);
            for p in payloads {
                w.len(p.len());
                w.raw(p);
            }
            w.into_bytes()
        };
        let records = h.records();
        let commit = encode_record(&Record::Commit(crate::record::CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(0),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        }));
        let cases: Vec<(Vec<u8>, u64, &str)> = vec![
            (
                body(10, &[rec(&records[1])]),
                1,
                "record 0: catalog version 2, expected 1",
            ),
            (
                body(10, &[rec(&records[0]), rec(&records[0])]),
                2,
                "does not follow",
            ),
            (
                body(2, &[rec(&records[0]), rec(&records[1])]),
                2,
                "record 1: commit_ts 3 after replay_from 2",
            ),
            (body(10, &[commit]), 1, "record 0: a commit record"),
            (body(10, &[rec(&records[0])]), 1_000_000, "do not fit"),
            (body(10, &[rec(&records[0])]), 2, "unexpected end of input"),
            (
                body(10, &[rec(&records[0]), rec(&records[1])]),
                1,
                "trailing",
            ),
            (
                body(10, &[vec![crate::codec::FORMAT_VERSION + 1, 9]]),
                1,
                "record 0: unknown format version 11",
            ),
        ];
        for (i, (b, count, rule)) in cases.into_iter().enumerate() {
            let id = FileId(20 + i as u64);
            let mut w = SmallFileWriter::create(&vfs, FileKind::System, id).unwrap();
            w.append(&b).unwrap();
            let r = w.finish(count).unwrap();
            let err = reason(
                read_system_file(&vfs, &vfs.list().unwrap(), &r, Timestamp::new(10)).unwrap_err(),
            );
            assert!(err.contains(rule), "case {i}: {err} does not name {rule}");
        }
    }
}
