//! Run files (`<id>.run`): the immutable sorted files of an LSM tree (Phase 13b spec, "Run
//! file"; LevelDB `doc/table_format.md` without restart points and compression).
//!
//! All integers are little-endian. Layout:
//!
//! | Region | Layout |
//! | --- | --- |
//! | Header (24 bytes) | 13a envelope (`NXRUN\0\0\x01`, `file_id: u64`) \| `tree: u8` \| 3 bytes 0 \| `table: u32` |
//! | Data blocks | consecutive; each `entries ‖ entry_count: u32 ‖ crc: u32` with `crc = crc32c(entries ‖ entry_count)` |
//! | Index block | `count: u32` \| `count × u32` entry offsets \| per block `last_key: u32 len + bytes \| last_ts: u64 \| offset: u64 \| len: u32` |
//! | Filter block | [`BloomFilter`] |
//! | Properties block | [`RunProps`] |
//! | Footer (64 bytes) | offsets and lengths of the three meta blocks, `meta_crc`, `block_count`, `file_id`, `NXRF`, `footer_crc` |
//!
//! An entry is `key_len: u32 | key | ts: u64 | kind: u8 (0 tombstone, 1 put) | value_len: u32
//! | value` (no `value_len` and value for a tombstone); entries are sorted by key ascending,
//! then `ts` descending, with at most one entry per `(key, ts)`. The row tree's keys are
//! [`crate::key::row_key`]s and its values `put_row` encodings; the key tree's values are an
//! owner `RowId.sequence` as `u64`.
//!
//! The index, filter and properties stay in a [`RunHandle`] (pinned run metadata; the index as
//! its bytes on disk, searched in place through its offset array). Every check failure is
//! [`Error::StorageCorrupted`] naming the file, the offset and the check; I/O failures stay
//! [`Error::Io`].

use std::cmp::Ordering;
use std::sync::Arc;

use nexdb_core::{Error, Result, Row, TableId, Timestamp, Value};
use nexdb_log::codec::{Reader, Writer, get_row, put_row};
use nexdb_log::files::{
    FileId, FileKind, FileRef, HEADER_LEN, check_header, encode_header, file_name,
};
use nexdb_log::manifest::RunRef;
use nexdb_log::{Vfs, VfsFile, VfsReadFile};

use crate::bloom::{BloomFilter, key_hash};
use crate::cache::BlockCache;
use crate::key::entry_cmp;

/// Length of the run header: the envelope plus `tree`, padding and `table`.
pub const RUN_HEADER_LEN: usize = HEADER_LEN + 8;
/// Length of the run footer.
pub const FOOTER_LEN: usize = 64;
/// Magic of the run footer.
pub const FOOTER_MAGIC: [u8; 4] = *b"NXRF";
/// Length of a block trailer (`entry_count`, `crc`).
pub const TRAILER_LEN: usize = 8;
/// Most entries in one block (a step bound of flushes and compactions).
pub const MAX_BLOCK_ENTRIES: usize = 1_024;
/// The default target size of a data block.
pub const DEFAULT_BLOCK_BYTES: usize = 4_096;
/// The default Bloom filter density.
pub const DEFAULT_BLOOM_BITS_PER_KEY: u32 = 10;

/// Which tree of a table a run belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tree {
    /// `RowId.sequence → row image` (tag 1).
    Rows,
    /// `primary key → RowId.sequence` (tag 2).
    Keys,
}

impl Tree {
    /// The persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            Tree::Rows => 1,
            Tree::Keys => 2,
        }
    }

    /// The tree of a persisted tag.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Tree::Rows),
            2 => Some(Tree::Keys),
            _ => None,
        }
    }
}

/// What wrote a run (a statistic in its properties).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// A memtable flush (tag 1).
    Flush,
    /// A compaction (tag 2).
    Compaction,
    /// A replay spill (tag 3).
    Spill,
}

impl Origin {
    /// The persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            Origin::Flush => 1,
            Origin::Compaction => 2,
            Origin::Spill => 3,
        }
    }

    /// The origin of a persisted tag.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Origin::Flush),
            2 => Some(Origin::Compaction),
            3 => Some(Origin::Spill),
            _ => None,
        }
    }
}

/// A decoded put value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunValue {
    /// A row image (row tree), decoded once per block read.
    Row(Row),
    /// The owner `RowId.sequence` of a key (key tree).
    Owner(u64),
}

/// The encoded value of a row-tree put (`put_row`).
pub fn encode_row_value(row: &Row) -> Vec<u8> {
    let mut w = Writer::new();
    put_row(&mut w, row);
    w.into_bytes()
}

/// The encoded value of a key-tree put.
pub fn encode_owner_value(sequence: u64) -> [u8; 8] {
    sequence.to_le_bytes()
}

/// Decodes a put value of `tree`; the error names the rule.
fn decode_value(tree: Tree, key: &[u8], value: &[u8]) -> std::result::Result<RunValue, String> {
    match tree {
        Tree::Rows => {
            if key.len() != 8 {
                return Err(format!("row key of {} bytes", key.len()));
            }
            let mut r = Reader::new(value);
            let row = get_row(&mut r)?;
            r.finish()?;
            Ok(RunValue::Row(row))
        }
        Tree::Keys => {
            let raw: [u8; 8] = value
                .try_into()
                .map_err(|_| format!("owner value of {} bytes", value.len()))?;
            Ok(RunValue::Owner(u64::from_le_bytes(raw)))
        }
    }
}

/// The properties block: statistics of the run, checked against the manifest's [`RunRef`] at
/// open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunProps {
    /// Entries.
    pub entries: u64,
    /// Distinct keys (the filter's keys).
    pub distinct_keys: u64,
    /// Tombstones.
    pub tombstones: u64,
    /// Entries with a newer entry of the same key in this run (`entries − distinct_keys`).
    pub shadowed: u64,
    /// Largest `ts` of an entry that shadows one (0 if none).
    pub max_shadow_ts: Timestamp,
    /// Smallest entry timestamp.
    pub min_ts: Timestamp,
    /// Largest entry timestamp.
    pub max_ts: Timestamp,
    /// Smallest key.
    pub min_key: Box<[u8]>,
    /// Largest key.
    pub max_key: Box<[u8]>,
    /// Sum of the encoded values.
    pub data_bytes: u64,
    /// Column slots of the `TableDef` the rows were encoded with (ADR 0020).
    pub schema_columns: u32,
    /// What wrote the run.
    pub origin: Origin,
}

impl RunProps {
    /// Appends the persisted layout to `out` (the writer's; public for tests that craft runs).
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let mut w = Writer::new();
        w.u64(self.entries);
        w.u64(self.distinct_keys);
        w.u64(self.tombstones);
        w.u64(self.shadowed);
        w.u64(self.max_shadow_ts.get());
        w.u64(self.min_ts.get());
        w.u64(self.max_ts.get());
        put_bytes(&mut w, &self.min_key);
        put_bytes(&mut w, &self.max_key);
        w.u64(self.data_bytes);
        w.u32(self.schema_columns);
        w.u8(self.origin.tag());
        out.extend_from_slice(&w.into_bytes());
    }

    /// Decodes a properties block and checks its internal rules; total on any input.
    pub fn decode(bytes: &[u8]) -> std::result::Result<Self, String> {
        let mut r = Reader::new(bytes);
        let props = RunProps {
            entries: r.u64()?,
            distinct_keys: r.u64()?,
            tombstones: r.u64()?,
            shadowed: r.u64()?,
            max_shadow_ts: Timestamp::new(r.u64()?),
            min_ts: Timestamp::new(r.u64()?),
            max_ts: Timestamp::new(r.u64()?),
            min_key: get_bytes(&mut r)?.into(),
            max_key: get_bytes(&mut r)?.into(),
            data_bytes: r.u64()?,
            schema_columns: r.u32()?,
            origin: {
                let tag = r.u8()?;
                Origin::from_tag(tag).ok_or_else(|| format!("origin {tag}"))?
            },
        };
        r.finish()?;
        let rule = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_owned()) };
        rule(props.distinct_keys >= 1, "a run without keys")?;
        rule(
            props.entries >= props.distinct_keys,
            "fewer entries than keys",
        )?;
        rule(
            props.tombstones <= props.entries,
            "more tombstones than entries",
        )?;
        rule(
            props.shadowed == props.entries - props.distinct_keys,
            "shadowed is not entries − distinct keys",
        )?;
        rule(props.min_ts <= props.max_ts, "min_ts above max_ts")?;
        rule(
            props.max_shadow_ts <= props.max_ts,
            "max_shadow_ts above max_ts",
        )?;
        rule(props.min_key <= props.max_key, "min_key above max_key")?;
        Ok(props)
    }

    fn heap_bytes(&self) -> usize {
        self.min_key.len() + self.max_key.len()
    }
}

fn put_bytes(w: &mut Writer, bytes: &[u8]) {
    w.len(bytes.len());
    w.raw(bytes);
}

fn get_bytes<'a>(r: &mut Reader<'a>) -> std::result::Result<&'a [u8], String> {
    let n = r.count(1)?;
    r.bytes(n)
}

/// The footer (64 bytes at `len − 64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Footer {
    index_offset: u64,
    index_len: u32,
    filter_offset: u64,
    filter_len: u32,
    props_offset: u64,
    props_len: u32,
    meta_crc: u32,
    block_count: u32,
    file_id: u64,
}

impl Footer {
    fn encode(&self) -> [u8; FOOTER_LEN] {
        let mut out = [0; FOOTER_LEN];
        out[0..8].copy_from_slice(&self.index_offset.to_le_bytes());
        out[8..12].copy_from_slice(&self.index_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.filter_offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.filter_len.to_le_bytes());
        out[28..36].copy_from_slice(&self.props_offset.to_le_bytes());
        out[36..40].copy_from_slice(&self.props_len.to_le_bytes());
        out[40..44].copy_from_slice(&self.meta_crc.to_le_bytes());
        out[44..48].copy_from_slice(&self.block_count.to_le_bytes());
        out[48..56].copy_from_slice(&self.file_id.to_le_bytes());
        out[56..60].copy_from_slice(&FOOTER_MAGIC);
        let crc = crc32c::crc32c(&out[..60]);
        out[60..64].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes a footer, returning it with its `footer_crc`.
    fn decode(bytes: &[u8]) -> std::result::Result<(Footer, u32), String> {
        let b: &[u8; FOOTER_LEN] = bytes.try_into().map_err(|_| "footer truncated")?;
        if b[56..60] != FOOTER_MAGIC {
            return Err("footer magic".to_owned());
        }
        let crc = u32_at(b, 60);
        if crc32c::crc32c(&b[..60]) != crc {
            return Err("footer CRC".to_owned());
        }
        let footer = Footer {
            index_offset: u64_at(b, 0),
            index_len: u32_at(b, 8),
            filter_offset: u64_at(b, 12),
            filter_len: u32_at(b, 20),
            props_offset: u64_at(b, 28),
            props_len: u32_at(b, 36),
            meta_crc: u32_at(b, 40),
            block_count: u32_at(b, 44),
            file_id: u64_at(b, 48),
        };
        if b[24..28] != [0; 4] {
            return Err("footer reserved bytes".to_owned());
        }
        Ok((footer, crc))
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// Options of a [`RunWriter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOptions {
    /// Target size of a data block's encoded entries (`LsmConfig::block_bytes`).
    pub block_bytes: usize,
    /// Bloom filter density (`LsmConfig::bloom_bits_per_key`).
    pub bloom_bits_per_key: u32,
    /// What writes the run.
    pub origin: Origin,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            block_bytes: DEFAULT_BLOCK_BYTES,
            bloom_bits_per_key: DEFAULT_BLOOM_BITS_PER_KEY,
            origin: Origin::Flush,
        }
    }
}

/// Streaming writer of one run file: `push` entries in entry order, then `finish`.
///
/// Memory: one block being filled, the index entries, the Bloom filter's key hashes (8 B per
/// distinct key) and the properties. The file is created under its final name, appended block
/// by block, and synced by `finish`; the caller syncs the directory before a manifest
/// references it (13a: until then it is an orphan). A failed append poisons the writer, so a
/// file whose bytes are unknown is never finished.
pub struct RunWriter {
    file: Box<dyn VfsFile>,
    name: String,
    id: FileId,
    tree: Tree,
    options: RunOptions,
    /// Bytes written to the file.
    written: u64,
    block: Vec<u8>,
    block_entries: u32,
    index_offsets: Vec<u32>,
    index_entries: Vec<u8>,
    hashes: Vec<u64>,
    props: RunProps,
    /// Key and ts of the last entry pushed.
    last: Option<(Box<[u8]>, Timestamp)>,
    poisoned: bool,
}

impl RunWriter {
    /// Creates `<id>.run` and writes its header.
    pub fn new(
        vfs: &dyn Vfs,
        id: FileId,
        tree: Tree,
        table: TableId,
        schema_columns: u32,
        options: RunOptions,
    ) -> Result<Self> {
        assert!(id.get() >= 1, "id 0 names no file");
        let name = file_name(id, FileKind::Run);
        let mut file = vfs.create(&name)?;
        let mut header = encode_header(FileKind::Run, id).to_vec();
        header.push(tree.tag());
        header.extend_from_slice(&[0; 3]);
        header.extend_from_slice(&table.get().to_le_bytes());
        file.append(&header)?;
        Ok(Self {
            file,
            name,
            id,
            tree,
            options,
            written: RUN_HEADER_LEN as u64,
            block: Vec::new(),
            block_entries: 0,
            index_offsets: Vec::new(),
            index_entries: Vec::new(),
            hashes: Vec::new(),
            props: RunProps {
                entries: 0,
                distinct_keys: 0,
                tombstones: 0,
                shadowed: 0,
                max_shadow_ts: Timestamp::ZERO,
                min_ts: Timestamp::new(u64::MAX),
                max_ts: Timestamp::ZERO,
                min_key: Box::new([]),
                max_key: Box::new([]),
                data_bytes: 0,
                schema_columns,
                origin: options.origin,
            },
            last: None,
            poisoned: false,
        })
    }

    fn check(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Io {
                op: "append",
                file: self.name.clone(),
                message: "the run writer failed earlier".to_owned(),
            });
        }
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.check()?;
        if let Err(e) = self.file.append(bytes) {
            self.poisoned = true;
            return Err(e);
        }
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Appends one entry (`value`: `None` for a tombstone; else the encoded put, see
    /// [`encode_row_value`] and [`encode_owner_value`]). Entries must come in entry order with
    /// distinct `(key, ts)` (panics otherwise: a caller bug). May write the filled block.
    ///
    /// # Panics
    ///
    /// Panics on an entry out of order, a row-tree key that is not 8 bytes, a key-tree value
    /// that is not 8 bytes, or a key or value longer than `u32::MAX`.
    pub fn push(&mut self, key: &[u8], ts: Timestamp, value: Option<&[u8]>) -> Result<()> {
        self.check()?;
        match self.tree {
            Tree::Rows => assert_eq!(key.len(), 8, "row keys are 8 bytes"),
            Tree::Keys => assert!(value.is_none_or(|v| v.len() == 8), "owners are 8 bytes"),
        }
        let key_len = u32::try_from(key.len()).expect("key fits a u32 length");
        let same_key = match &self.last {
            Some((k, t)) => {
                assert_eq!(
                    entry_cmp((k, *t), (key, ts)),
                    Ordering::Less,
                    "run entries in (key asc, ts desc) order, distinct"
                );
                **k == *key
            }
            None => false,
        };
        let mut entry = Vec::with_capacity(17 + key.len() + value.map_or(0, <[u8]>::len));
        entry.extend_from_slice(&key_len.to_le_bytes());
        entry.extend_from_slice(key);
        entry.extend_from_slice(&ts.get().to_le_bytes());
        match value {
            None => entry.push(0),
            Some(v) => {
                entry.push(1);
                let len = u32::try_from(v.len()).expect("value fits a u32 length");
                entry.extend_from_slice(&len.to_le_bytes());
                entry.extend_from_slice(v);
            }
        }
        if self.block_entries > 0
            && (self.block.len() + entry.len() > self.options.block_bytes
                || self.block_entries as usize >= MAX_BLOCK_ENTRIES)
        {
            self.write_block()?;
        }
        self.block.extend_from_slice(&entry);
        self.block_entries += 1;
        let p = &mut self.props;
        p.entries += 1;
        if same_key {
            p.shadowed += 1;
            let newer = self.last.as_ref().map_or(Timestamp::ZERO, |(_, t)| *t);
            p.max_shadow_ts = p.max_shadow_ts.max(newer);
        } else {
            p.distinct_keys += 1;
            self.hashes.push(key_hash(key));
            if p.distinct_keys == 1 {
                p.min_key = key.into();
            }
        }
        p.tombstones += u64::from(value.is_none());
        p.data_bytes += value.map_or(0, |v| v.len() as u64);
        p.min_ts = p.min_ts.min(ts);
        p.max_ts = p.max_ts.max(ts);
        self.last = Some((key.into(), ts));
        Ok(())
    }

    /// Writes the block being filled and its index entry.
    fn write_block(&mut self) -> Result<()> {
        let mut block = std::mem::take(&mut self.block);
        block.extend_from_slice(&self.block_entries.to_le_bytes());
        let crc = crc32c::crc32c(&block);
        block.extend_from_slice(&crc.to_le_bytes());
        let offset = self.written;
        let len = u32::try_from(block.len()).expect("a block fits a u32 length");
        self.append(&block)?;
        let (key, ts) = self.last.as_ref().expect("a block holds an entry");
        let at = u32::try_from(self.index_entries.len()).expect("index fits a u32 offset");
        self.index_offsets.push(at);
        let mut w = Writer::new();
        put_bytes(&mut w, key);
        w.u64(ts.get());
        w.u64(offset);
        w.u32(len);
        self.index_entries.extend_from_slice(&w.into_bytes());
        self.block_entries = 0;
        block.clear();
        self.block = block;
        Ok(())
    }

    /// Entries pushed.
    pub fn entries(&self) -> u64 {
        self.props.entries
    }

    /// Whether no entry was pushed.
    pub fn is_empty(&self) -> bool {
        self.props.entries == 0
    }

    /// Bytes written so far plus the block being filled (output splitting).
    pub fn bytes(&self) -> u64 {
        self.written + self.block.len() as u64
    }

    /// Data blocks written so far (step accounting).
    pub fn blocks_written(&self) -> usize {
        self.index_offsets.len()
    }

    /// The last entry's key, if any (outputs split only between keys).
    pub fn last_key(&self) -> Option<&[u8]> {
        self.last.as_ref().map(|(k, _)| &**k)
    }

    /// The file id.
    pub fn id(&self) -> FileId {
        self.id
    }

    /// Writes the last block, the index, filter and properties blocks, the footer, and syncs
    /// the file. Returns the manifest's reference to the run.
    ///
    /// # Panics
    ///
    /// Panics if no entry was pushed (a tree with no entries writes no run).
    pub fn finish(mut self) -> Result<RunRef> {
        assert!(!self.is_empty(), "a run holds at least one entry");
        self.check()?;
        if self.block_entries > 0 {
            self.write_block()?;
        }
        self.props.max_key = self.last.take().expect("entries").0;
        let count = u32::try_from(self.index_offsets.len()).expect("blocks fit a u32");
        let header_len = 4 + 4 * self.index_offsets.len();
        let mut meta = Vec::with_capacity(header_len + self.index_entries.len());
        meta.extend_from_slice(&count.to_le_bytes());
        for at in &self.index_offsets {
            let at = u32::try_from(header_len).expect("index fits") + at;
            meta.extend_from_slice(&at.to_le_bytes());
        }
        meta.extend_from_slice(&self.index_entries);
        let index_len = meta.len();
        let filter = BloomFilter::build(&self.hashes, self.options.bloom_bits_per_key);
        filter.encode_into(&mut meta);
        let filter_len = meta.len() - index_len;
        self.props.encode_into(&mut meta);
        let props_len = meta.len() - index_len - filter_len;
        let index_offset = self.written;
        let footer = Footer {
            index_offset,
            index_len: u32::try_from(index_len).expect("index fits a u32 length"),
            filter_offset: index_offset + index_len as u64,
            filter_len: u32::try_from(filter_len).expect("filter fits a u32 length"),
            props_offset: index_offset + (index_len + filter_len) as u64,
            props_len: u32::try_from(props_len).expect("properties fit a u32 length"),
            meta_crc: crc32c::crc32c(&meta),
            block_count: count,
            file_id: self.id.get(),
        };
        let footer_bytes = footer.encode();
        meta.extend_from_slice(&footer_bytes);
        self.append(&meta)?;
        if let Err(e) = self.file.sync() {
            self.poisoned = true;
            return Err(e);
        }
        let p = self.props;
        Ok(RunRef {
            file: FileRef {
                id: self.id,
                len: self.written,
                footer_crc: u32_at(&footer_bytes, 60),
            },
            entries: p.entries,
            data_bytes: p.data_bytes,
            min_ts: p.min_ts,
            max_ts: p.max_ts,
            min_key: p.min_key,
            max_key: p.max_key,
        })
    }
}

/// The index block as its bytes on disk, validated at open and searched in place.
#[derive(Debug)]
struct Index {
    bytes: Box<[u8]>,
    count: usize,
}

/// One parsed index entry.
#[derive(Clone, Copy, Debug)]
struct IndexEntry<'a> {
    last_key: &'a [u8],
    last_ts: Timestamp,
    offset: u64,
    len: u32,
}

impl Index {
    /// Parses entry `i` (bounds and framing were checked at open).
    fn entry(&self, i: usize) -> IndexEntry<'_> {
        Self::parse(&self.bytes, i).expect("index entries validated at open")
    }

    fn parse(bytes: &[u8], i: usize) -> std::result::Result<IndexEntry<'_>, String> {
        let at_pos = 4 + 4 * i;
        let at = bytes
            .get(at_pos..at_pos + 4)
            .ok_or("index offset array truncated")?;
        let at = u32::from_le_bytes(at.try_into().expect("4 bytes")) as usize;
        let mut r = Reader::new(bytes.get(at..).ok_or("index entry offset out of range")?);
        Ok(IndexEntry {
            last_key: get_bytes(&mut r)?,
            last_ts: Timestamp::new(r.u64()?),
            offset: r.u64()?,
            len: r.u32()?,
        })
    }

    /// Checks the whole index block: count, offsets, framing (entries consumed exactly, in
    /// order), last keys strictly ascending in entry order, and blocks contiguous from the
    /// header to `data_end`. Total on any input.
    fn decode(bytes: &[u8], block_count: u32, data_end: u64) -> std::result::Result<Self, String> {
        let count = bytes
            .get(..4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or("index truncated")?;
        if count != block_count || count == 0 {
            return Err(format!("index of {count} blocks, footer {block_count}"));
        }
        let count = count as usize;
        let header_len = 4usize
            .checked_add(count.checked_mul(4).ok_or("index count")?)
            .ok_or("index count")?;
        if header_len > bytes.len() {
            return Err("index offset array truncated".to_owned());
        }
        let mut expected_at = header_len;
        let mut next_block = RUN_HEADER_LEN as u64;
        let mut prev: Option<IndexEntry<'_>> = None;
        for i in 0..count {
            let at = u32_at(bytes, 4 + 4 * i) as usize;
            if at != expected_at {
                return Err(format!("index entry {i} at {at}, expected {expected_at}"));
            }
            let e = Self::parse(bytes, i)?;
            expected_at = at + 4 + e.last_key.len() + 20;
            if e.offset != next_block {
                return Err(format!("block {i} at {}, expected {next_block}", e.offset));
            }
            if (e.len as usize) < TRAILER_LEN + 13 {
                return Err(format!("block {i} of {} bytes", e.len));
            }
            next_block = e.offset + u64::from(e.len);
            if let Some(p) = prev
                && entry_cmp((p.last_key, p.last_ts), (e.last_key, e.last_ts)) != Ordering::Less
            {
                return Err(format!("index entry {i} out of order"));
            }
            prev = Some(e);
        }
        if expected_at != bytes.len() {
            return Err("index entries do not fill the block".to_owned());
        }
        if next_block != data_end {
            return Err(format!("blocks end at {next_block}, index at {data_end}"));
        }
        Ok(Self {
            bytes: bytes.into(),
            count,
        })
    }

    /// The first block whose last entry is not `before` (the block holding the first entry
    /// that is not), if any.
    fn search(&self, before: &impl Fn(&[u8], Timestamp) -> bool) -> Option<usize> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.entry(mid);
            if before(e.last_key, e.last_ts) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        (lo < self.count).then_some(lo)
    }
}

/// A decoded data block: what the block cache holds (rows decoded to `Row` once).
#[derive(Debug)]
pub struct Block {
    keys: Box<[u8]>,
    key_ends: Box<[u32]>,
    ts: Box<[u64]>,
    values: Box<[Option<RunValue>]>,
    encoded_len: usize,
    /// Heap bytes of the decoded block (the cache's charge), see [`Block::charge`].
    charge: u64,
}

/// Heap bytes of an `Arc<str>` of `len` bytes (counts, then the bytes, padded to 8).
fn arc_str_bytes(len: usize) -> usize {
    (16 + len).next_multiple_of(8)
}

/// Heap bytes a decoded put value holds outside its slot: a row's `Arc<[Value]>` and the
/// `Arc<str>` of each text and JSON value.
fn value_heap_bytes(value: &RunValue) -> usize {
    match value {
        RunValue::Owner(_) => 0,
        RunValue::Row(row) => {
            16 + std::mem::size_of_val(row.values())
                + row
                    .values()
                    .iter()
                    .map(|v| match v {
                        Value::Text(s) => arc_str_bytes(s.len()),
                        Value::Json(j) => arc_str_bytes(j.as_str().len()),
                        Value::Null | Value::Bool(_) | Value::Int64(_) | Value::Float64(_) => 0,
                    })
                    .sum::<usize>()
        }
    }
}

impl Block {
    /// Decodes a block of `tree` (trailer included): checks the CRC, the framing, the entry
    /// count, the values of the tree and the entry order. Total on any input.
    pub fn decode(bytes: &[u8], tree: Tree) -> std::result::Result<Self, String> {
        if bytes.len() < TRAILER_LEN {
            return Err("block truncated".to_owned());
        }
        let body = bytes.len() - 4;
        if crc32c::crc32c(&bytes[..body]) != u32_at(bytes, body) {
            return Err("block CRC".to_owned());
        }
        let count = u32_at(bytes, body - 4) as usize;
        let mut r = Reader::new(&bytes[..body - 4]);
        // Each entry takes at least 13 bytes, so the count bounds the allocations.
        if count == 0 || count.saturating_mul(13) > r.remaining() {
            return Err(format!("block entry count {count}"));
        }
        let mut keys = Vec::new();
        let mut key_ends = Vec::with_capacity(count);
        let mut ts = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(count);
        let mut prev: Option<(usize, Timestamp)> = None;
        let mut value_heap = 0;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            let t = Timestamp::new(r.u64()?);
            let value = match r.u8()? {
                0 => None,
                1 => {
                    let v = get_bytes(&mut r)?;
                    Some(decode_value(tree, key, v)?)
                }
                k => return Err(format!("entry kind {k}")),
            };
            if let Some((start, pt)) = prev {
                let pk = &keys[start..];
                if entry_cmp((pk, pt), (key, t)) != Ordering::Less {
                    return Err("block entries out of order".to_owned());
                }
            }
            if tree == Tree::Rows && key.len() != 8 {
                return Err(format!("row key of {} bytes", key.len()));
            }
            prev = Some((keys.len(), t));
            keys.extend_from_slice(key);
            key_ends.push(u32::try_from(keys.len()).map_err(|_| "block keys too long")?);
            ts.push(t.get());
            value_heap += value.as_ref().map_or(0, value_heap_bytes);
            values.push(value);
        }
        r.finish()?;
        // The cache holds an `Arc<Block>`: its counts and the struct, then the arrays and the
        // values' own allocations.
        let charge = 16
            + std::mem::size_of::<Self>()
            + keys.len()
            + count * (4 + 8 + std::mem::size_of::<Option<RunValue>>())
            + value_heap;
        Ok(Self {
            keys: keys.into(),
            key_ends: key_ends.into(),
            ts: ts.into(),
            values: values.into(),
            encoded_len: bytes.len(),
            charge: charge as u64,
        })
    }

    /// Entries in the block (at least one).
    pub fn len(&self) -> usize {
        self.ts.len()
    }

    /// Whether the block is empty (never, for a decoded block).
    pub fn is_empty(&self) -> bool {
        self.ts.is_empty()
    }

    /// The key of entry `i`.
    pub fn key(&self, i: usize) -> &[u8] {
        let start = if i == 0 {
            0
        } else {
            self.key_ends[i - 1] as usize
        };
        &self.keys[start..self.key_ends[i] as usize]
    }

    /// The commit timestamp of entry `i`.
    pub fn ts(&self, i: usize) -> Timestamp {
        Timestamp::new(self.ts[i])
    }

    /// The value of entry `i` (`None`: tombstone).
    pub fn value(&self, i: usize) -> Option<&RunValue> {
        self.values[i].as_ref()
    }

    /// The first entry that is not `before` (`len()` if every entry is).
    fn search(&self, before: &impl Fn(&[u8], Timestamp) -> bool) -> usize {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if before(self.key(mid), self.ts(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The block's length on disk, trailer included.
    pub fn encoded_len(&self) -> usize {
        self.encoded_len
    }

    /// The block's charge in the cache: its decoded heap bytes, computed by
    /// [`Block::decode`] from the real sizes (the `Arc<Block>` and the struct, the key, offset,
    /// timestamp and value arrays, each row's `Arc<[Value]>` and its text and JSON
    /// `Arc<str>`s; no allocator overhead). Review of 13b items 2–3 (2026-11-03): twice the
    /// encoded length underestimated wide, NULL, bool and short-text rows about 4×.
    pub fn charge(&self) -> u64 {
        self.charge
    }
}

/// Where a cursor starts.
#[derive(Clone, Copy, Debug)]
pub enum Seek<'a> {
    /// The first entry of the run.
    First,
    /// The first entry at or after the position `(key, ts)`: the newest entry of `key` with a
    /// timestamp `≤ ts`, or else the first entry of a larger key.
    At(&'a [u8], Timestamp),
    /// The first entry of a key larger than this one.
    AfterKey(&'a [u8]),
}

impl Seek<'_> {
    fn before(&self) -> impl Fn(&[u8], Timestamp) -> bool + '_ {
        move |key: &[u8], ts: Timestamp| match *self {
            Seek::First => false,
            Seek::At(k, t) => entry_cmp((key, ts), (k, t)) == Ordering::Less,
            Seek::AfterKey(k) => key <= k,
        }
    }
}

/// Called with a run's id when its last handle drops (the checkpointer's retire queue: the
/// file is deleted only once no durable manifest references it, Phase 13b "Run file
/// lifecycle").
pub type Retire = Arc<dyn Fn(FileId) + Send + Sync>;

/// An open run: the file's shared read handle and its pinned metadata (index, filter,
/// properties). Immutable; shared by every root that names the run.
pub struct RunHandle {
    file: Box<dyn VfsReadFile>,
    name: String,
    run: RunRef,
    tree: Tree,
    table: TableId,
    index: Index,
    filter: BloomFilter,
    props: RunProps,
    retire: Option<Retire>,
    cache: Option<Arc<BlockCache>>,
}

impl std::fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHandle")
            .field("name", &self.name)
            .field("tree", &self.tree)
            .field("table", &self.table)
            .field("blocks", &self.index.count)
            .field("props", &self.props)
            .finish_non_exhaustive()
    }
}

impl RunHandle {
    /// Opens the run a manifest references and checks it: 13a's `FileRef` checks (length,
    /// footer magic and CRC equal to the reference, footer id), the header (envelope magic and
    /// id, `tree`, `table`), the layout of the meta region and its `meta_crc` (one `read_at`),
    /// the index, filter and properties, and the properties against `run` (`entries`,
    /// `data_bytes`, `min/max_ts`, `min/max_key`). Any failure is `StorageCorrupted` naming the
    /// check; a missing file is the `Io` error of [`Vfs::open_read`].
    pub fn open(vfs: &dyn Vfs, run: &RunRef, tree: Tree, table: TableId) -> Result<Self> {
        let name = file_name(run.file.id, FileKind::Run);
        let file = vfs.open_read(&name)?;
        let corrupt = |offset: u64, reason: String| Error::StorageCorrupted {
            file: name.clone(),
            offset,
            reason,
        };
        let len = file.len()?;
        if len != run.file.len {
            return Err(corrupt(
                0,
                format!("length {len}, manifest {}", run.file.len),
            ));
        }
        let min_len = (RUN_HEADER_LEN + FOOTER_LEN) as u64;
        if len < min_len {
            return Err(corrupt(0, format!("length {len} below {min_len}")));
        }
        let footer_at = len - FOOTER_LEN as u64;
        let (footer, footer_crc) = Footer::decode(&file.read_at(footer_at, FOOTER_LEN)?)
            .map_err(|r| corrupt(footer_at, r))?;
        if footer_crc != run.file.footer_crc {
            return Err(corrupt(
                footer_at,
                "footer CRC differs from the manifest".into(),
            ));
        }
        if footer.file_id != run.file.id.get() {
            return Err(corrupt(footer_at, format!("footer id {}", footer.file_id)));
        }
        let header = file.read_at(0, RUN_HEADER_LEN)?;
        check_header(&header, FileKind::Run, run.file.id).map_err(|r| corrupt(0, r))?;
        if header.len() < RUN_HEADER_LEN {
            return Err(corrupt(0, "header truncated".into()));
        }
        if header[16] != tree.tag() {
            return Err(corrupt(
                0,
                format!("tree {} instead of {}", header[16], tree.tag()),
            ));
        }
        if header[17..20] != [0; 3] {
            return Err(corrupt(0, "header padding".into()));
        }
        let found = u32_at(&header, 20);
        if found != table.get() {
            return Err(corrupt(
                0,
                format!("table {found} instead of {}", table.get()),
            ));
        }
        let f = footer;
        let layout_ok = f.index_offset >= RUN_HEADER_LEN as u64
            && f.filter_offset == f.index_offset + u64::from(f.index_len)
            && f.props_offset == f.filter_offset + u64::from(f.filter_len)
            && f.props_offset.checked_add(u64::from(f.props_len)) == Some(footer_at);
        if !layout_ok {
            return Err(corrupt(footer_at, "meta region layout".into()));
        }
        let meta_len = usize::try_from(footer_at - f.index_offset)
            .map_err(|_| corrupt(f.index_offset, "meta region too long".into()))?;
        let meta = file.read_at(f.index_offset, meta_len)?;
        if meta.len() != meta_len {
            return Err(corrupt(f.index_offset, "meta region truncated".into()));
        }
        if crc32c::crc32c(&meta) != f.meta_crc {
            return Err(corrupt(f.index_offset, "meta CRC".into()));
        }
        let (index_bytes, rest) = meta.split_at(f.index_len as usize);
        let (filter_bytes, props_bytes) = rest.split_at(f.filter_len as usize);
        let index = Index::decode(index_bytes, f.block_count, f.index_offset)
            .map_err(|r| corrupt(f.index_offset, format!("index: {r}")))?;
        let filter = BloomFilter::decode(filter_bytes)
            .map_err(|r| corrupt(f.filter_offset, format!("filter: {r}")))?;
        let props = RunProps::decode(props_bytes)
            .map_err(|r| corrupt(f.props_offset, format!("properties: {r}")))?;
        let last = index.entry(index.count - 1);
        if *props.max_key != *last.last_key {
            return Err(corrupt(
                f.props_offset,
                "max_key is not the last key".into(),
            ));
        }
        // Tie the skipping properties to the data (review of 13b items 2–3): every block holds
        // 1 to `MAX_BLOCK_ENTRIES` entries, and the filter has at least a bit per distinct key
        // (else a lookup's "certainly not" could hide keys). `min_key` is checked against
        // block 0 when it is read; the entry count against the blocks by a full scan in debug
        // builds (`RunCursor`).
        let blocks = index.count as u64;
        if props.entries < blocks || props.entries > blocks * MAX_BLOCK_ENTRIES as u64 {
            return Err(corrupt(
                f.props_offset,
                format!("properties entries {} for {blocks} blocks", props.entries),
            ));
        }
        if filter.bits() < props.distinct_keys {
            return Err(corrupt(
                f.filter_offset,
                format!(
                    "filter of {} bits for {} distinct keys",
                    filter.bits(),
                    props.distinct_keys
                ),
            ));
        }
        let mismatch = [
            ("entries", props.entries == run.entries),
            ("data_bytes", props.data_bytes == run.data_bytes),
            ("min_ts", props.min_ts == run.min_ts),
            ("max_ts", props.max_ts == run.max_ts),
            ("min_key", props.min_key == run.min_key),
            ("max_key", props.max_key == run.max_key),
        ]
        .into_iter()
        .find(|(_, ok)| !ok);
        if let Some((field, _)) = mismatch {
            return Err(corrupt(
                f.props_offset,
                format!("properties {field} differ from the manifest"),
            ));
        }
        Ok(Self {
            file,
            name,
            run: run.clone(),
            tree,
            table,
            index,
            filter,
            props,
            retire: None,
            cache: None,
        })
    }

    /// Reads data blocks through `cache` (lookup by `(file id, offset)`, insert on a miss) and
    /// evicts the run's blocks from it when the handle drops.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<BlockCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Data block `i`: from the cache if attached and cached, else read with
    /// [`RunHandle::read_block`] and inserted.
    pub fn block(&self, i: usize) -> Result<Arc<Block>> {
        let offset = self.index.entry(i).offset;
        if let Some(cache) = &self.cache
            && let Some(block) = cache.get(self.id(), offset)
        {
            return Ok(block);
        }
        let block = Arc::new(self.read_block(i)?);
        if let Some(cache) = &self.cache {
            cache.insert(self.id(), offset, block.clone());
        }
        Ok(block)
    }

    /// Calls `retire` with the run's id when the handle drops.
    #[must_use]
    pub fn on_drop(mut self, retire: Retire) -> Self {
        self.retire = Some(retire);
        self
    }

    /// The manifest's reference.
    pub fn run(&self) -> &RunRef {
        &self.run
    }

    /// The file id.
    pub fn id(&self) -> FileId {
        self.run.file.id
    }

    /// The file name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tree.
    pub fn tree(&self) -> Tree {
        self.tree
    }

    /// The table.
    pub fn table(&self) -> TableId {
        self.table
    }

    /// The properties.
    pub fn props(&self) -> &RunProps {
        &self.props
    }

    /// The filter.
    pub fn filter(&self) -> &BloomFilter {
        &self.filter
    }

    /// Data blocks.
    pub fn block_count(&self) -> usize {
        self.index.count
    }

    /// Pinned run metadata in bytes (index, filter, properties; `LsmStats::metadata_bytes`).
    pub fn metadata_bytes(&self) -> usize {
        self.index.bytes.len() + self.filter.heap_bytes() + self.props.heap_bytes()
    }

    /// Whether `key` may be in the run: inside `[min_key, max_key]` and passing the filter.
    pub fn may_contain(&self, key: &[u8], hash: u64) -> bool {
        *self.props.min_key <= *key && *key <= *self.props.max_key && self.filter.may_contain(hash)
    }

    /// Reads and decodes data block `i` (one `read_at`, bypassing the cache); a CRC or decode failure, or a last
    /// entry that differs from the index's, is `StorageCorrupted` with the block's offset.
    pub fn read_block(&self, i: usize) -> Result<Block> {
        let e = self.index.entry(i);
        let corrupt = |reason: String| Error::StorageCorrupted {
            file: self.name.clone(),
            offset: e.offset,
            reason,
        };
        let bytes = self.file.read_at(e.offset, e.len as usize)?;
        if bytes.len() != e.len as usize {
            return Err(corrupt("block truncated".into()));
        }
        let block = Block::decode(&bytes, self.tree).map_err(corrupt)?;
        let last = block.len() - 1;
        if block.key(last) != e.last_key || block.ts(last) != e.last_ts {
            return Err(corrupt("last entry differs from the index".into()));
        }
        if i > 0 {
            let p = self.index.entry(i - 1);
            if entry_cmp((p.last_key, p.last_ts), (block.key(0), block.ts(0))) != Ordering::Less {
                return Err(corrupt("first entry not after the previous block".into()));
            }
        } else if block.key(0) != &*self.props.min_key {
            // The last block's last key is `max_key` through the index (checked at open).
            return Err(corrupt("first key differs from min_key".into()));
        }
        Ok(block)
    }

    /// The newest entry of `key` with `ts ≤ at`: `None` = no entry in this run, `Some((t,
    /// None))` = a tombstone, `Some((t, Some(v)))` = a put. Filter and key range first, then
    /// the index search in place and one block. `hash` is [`key_hash`]`(key)`.
    pub fn get(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<(Timestamp, Option<RunValue>)>> {
        if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
            return Ok(None);
        }
        let passed = self.filter.may_contain(hash);
        if let Some(cache) = &self.cache {
            cache.count_filter_probe(passed);
        }
        if !passed {
            return Ok(None);
        }
        let seek = Seek::At(key, at);
        let before = seek.before();
        let found = match self.index.search(&before) {
            None => None,
            Some(b) => {
                let block = self.block(b)?;
                let i = block.search(&before);
                (i < block.len() && block.key(i) == key)
                    .then(|| (block.ts(i), block.value(i).cloned()))
            }
        };
        if found.is_none()
            && let Some(cache) = &self.cache
        {
            cache.count_filter_false_positive();
        }
        Ok(found)
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(cache) = &self.cache {
            let index = &self.index;
            cache.evict_file(self.id(), (0..index.count).map(|i| index.entry(i).offset));
        }
        if let Some(retire) = &self.retire {
            retire(self.run.file.id);
        }
    }
}

/// An entry a cursor is on.
#[derive(Clone, Copy, Debug)]
pub struct EntryRef<'a> {
    /// The key.
    pub key: &'a [u8],
    /// The commit timestamp.
    pub ts: Timestamp,
    /// The value (`None`: tombstone).
    pub value: Option<&'a RunValue>,
}

/// A cursor over a run's entries in entry order, one block in memory at a time.
#[derive(Debug)]
pub struct RunCursor {
    run: Arc<RunHandle>,
    /// The block the cursor is in (`block_count` at the end).
    block_index: usize,
    block: Option<Arc<Block>>,
    pos: usize,
    /// Entries passed since `Seek::First` (debug builds: checked against `props.entries` at
    /// the end; `None` for other seeks).
    #[cfg(debug_assertions)]
    scanned: Option<u64>,
}

impl RunCursor {
    /// A cursor at the first entry that `to` selects (at the end if there is none).
    pub fn seek(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        let before = to.before();
        let mut c = Self {
            block_index: run.index.count,
            run,
            block: None,
            pos: 0,
            #[cfg(debug_assertions)]
            scanned: matches!(to, Seek::First).then_some(0),
        };
        if let Some(b) = c.run.index.search(&before) {
            let block = c.run.block(b)?;
            c.pos = block.search(&before);
            debug_assert!(c.pos < block.len(), "the block's last entry is not before");
            c.block_index = b;
            c.block = Some(block);
        }
        Ok(c)
    }

    /// The current entry, `None` at the end.
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        let block = self.block.as_ref()?;
        Some(EntryRef {
            key: block.key(self.pos),
            ts: block.ts(self.pos),
            value: block.value(self.pos),
        })
    }

    /// Moves to the next entry (reading the next block when the current one ends). At the end
    /// it stays at the end.
    pub fn advance(&mut self) -> Result<()> {
        let Some(block) = &self.block else {
            return Ok(());
        };
        self.pos += 1;
        #[cfg(debug_assertions)]
        if let Some(n) = &mut self.scanned {
            *n += 1;
        }
        if self.pos < block.len() {
            return Ok(());
        }
        self.block = None;
        self.pos = 0;
        self.block_index += 1;
        if self.block_index < self.run.index.count {
            self.block = Some(self.run.block(self.block_index)?);
        }
        #[cfg(debug_assertions)]
        if self.block.is_none()
            && let Some(n) = self.scanned
            && n != self.run.props.entries
        {
            return Err(Error::StorageCorrupted {
                file: self.run.name.clone(),
                offset: 0,
                reason: format!(
                    "{n} entries in the blocks, properties {}",
                    self.run.props.entries
                ),
            });
        }
        Ok(())
    }

    /// The run.
    pub fn run(&self) -> &Arc<RunHandle> {
        &self.run
    }
}
