//! Run files (`<id>.run`): the immutable sorted files of an LSM tree (Phase 13b spec, "Run
//! file"; LevelDB `doc/table_format.md` without restart points and compression).
//!
//! All integers are little-endian. Layout:
//!
//! | Region | Layout |
//! | --- | --- |
//! | Header (32 bytes) | 13a envelope (`NXRUN\0\0\x01`, `file_id: u64`) \| `tree: u8` (1 rows, 2 primary keys, 3 ordered index) \| `format: u8` (0 entries; Phase 25a: 2 row groups, `crate::group`; 1, Phase 15's column blocks, is refused: G0) \| 2 bytes 0 \| `table: u32` \| `index: u32` (Phase 23: 0 unless `tree = 3`) \| 4 bytes 0 |
//! | Data blocks | consecutive; each `entries ‖ entry_count: u32 ‖ crc: u32` with `crc = crc32c(entries ‖ entry_count)` |
//! | Index block | `count: u32` \| `count × u32` entry offsets \| per block `last_key: u32 len + bytes \| last_ts: u64 \| offset: u64 \| len: u32` |
//! | Filter block | [`BloomFilter`] |
//! | Properties block | [`RunProps`] |
//! | Directory block (format 2) | the row groups' directory ([`crate::group`]) |
//! | Footer (64 bytes) | offsets and lengths of the three meta blocks, the directory's length (bytes 24–28; 0 for an entries run), `meta_crc`, `block_count`, `file_id`, `NXRF`, `footer_crc` |
//!
//! An entry is `key_len: u32 | key | ts: u64 | kind: u8 (0 tombstone, 1 put) | value_len: u32
//! | value` (no `value_len` and value for a tombstone); entries are sorted by key ascending,
//! then `ts` descending, with at most one entry per `(key, ts)`. The row tree's keys are
//! [`crate::key::row_key`]s and its values `put_row` encodings; the key tree's values are an
//! owner `RowId.sequence` as `u64`. An ordered index tree (Phase 23, ADR 0029) has entry keys
//! `tuple ‖ seq` (`seq` big-endian), the owner `u64` as value (equal to the key's last 8
//! bytes, checked at decode), and its Bloom filter over the keys without their last 8 bytes
//! (the tuple prefixes).
//!
//! The index, filter and properties stay in a [`RunHandle`] (pinned run metadata; the index as
//! its bytes on disk, searched in place through its offset array). Every check failure is
//! [`Error::StorageCorrupted`] naming the file, the offset and the check; I/O failures stay
//! [`Error::Io`].

use std::cmp::Ordering;
use std::sync::Arc;

use nexdb_core::{Error, Physical, Result, Row, TableId, Timestamp, Value};
use nexdb_log::codec::{Reader, Writer, get_row, get_row_slots, put_row, skip_row};
use nexdb_log::files::{
    FileId, FileKind, FileRef, HEADER_LEN, check_header, encode_header, file_name,
};
use nexdb_log::manifest::RunRef;
use nexdb_log::{Vfs, VfsFile, VfsReadFile};

use crate::bloom::{BloomFilter, key_hash};
use crate::cache::BlockCache;
use crate::colblock::{BlockFormat, ColumnSpec, Zone};
use crate::encoding::{PackedU64, ValueChunk};
use crate::group::{
    CheckedChunk, CheckedGroup, ChunkId, Close, GroupBounds, GroupBuilder, GroupMeta,
    MAX_GROUP_ENTRIES, PutBits, RawGroup, check_sequences, check_timestamps, decode_directory,
    encode_directory,
};
use crate::key::{entry_cmp, row_key, row_sequence};

/// Length of the run header: the envelope plus `tree`, `format`, padding, `table`, `index`
/// and padding (Phase 23: 32 bytes).
pub const RUN_HEADER_LEN: usize = HEADER_LEN + 16;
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

/// Which tree of a table a run belongs to. Ordered as a table lists its trees: the row tree
/// first, then the key tree, then the ordered indexes by id (Phase 23: the table's trees are a
/// list).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tree {
    /// `RowId.sequence → row image` (tag 1).
    Rows,
    /// `primary key → RowId.sequence` (tag 2).
    Keys,
    /// Phase 23 (ADR 0029): ordered index `id`, `tuple ‖ seq → RowId.sequence` (tag 3).
    Index(nexdb_core::IndexId),
}

impl Tree {
    /// The persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            Tree::Rows => 1,
            Tree::Keys => 2,
            Tree::Index(_) => 3,
        }
    }

    /// The persisted index id (0 unless an index tree).
    pub const fn index_id(self) -> u32 {
        match self {
            Tree::Index(i) => i.get(),
            Tree::Rows | Tree::Keys => 0,
        }
    }

    /// The tree of a persisted tag and index id; `None` for an unknown tag or an index id
    /// on a tree other than an index tree.
    pub const fn from_tag(tag: u8, index: u32) -> Option<Self> {
        match (tag, index) {
            (1, 0) => Some(Tree::Rows),
            (2, 0) => Some(Tree::Keys),
            (3, i) => Some(Tree::Index(nexdb_core::IndexId::new(i))),
            _ => None,
        }
    }

    /// The bytes the Bloom filter holds for `key`: the key itself, or for an index tree the
    /// key without its 8-byte `RowId` suffix (the tuple prefix).
    pub fn filter_key(self, key: &[u8]) -> &[u8] {
        match self {
            Tree::Index(_) => &key[..key.len().saturating_sub(8)],
            Tree::Rows | Tree::Keys => key,
        }
    }

    /// The trees every table has, in list order: the row tree and the primary-key tree.
    pub const PRIMARY: [Tree; 2] = [Tree::Rows, Tree::Keys];

    /// The manifest's name of the tree (`LsmEntry::tree`).
    pub const fn kind(self) -> nexdb_log::manifest::LsmTreeKind {
        match self {
            Tree::Rows => nexdb_log::manifest::LsmTreeKind::Rows,
            Tree::Keys => nexdb_log::manifest::LsmTreeKind::Keys,
            Tree::Index(i) => nexdb_log::manifest::LsmTreeKind::Index(i),
        }
    }

    /// The tree a manifest tree names.
    pub const fn of_kind(kind: nexdb_log::manifest::LsmTreeKind) -> Self {
        match kind {
            nexdb_log::manifest::LsmTreeKind::Rows => Tree::Rows,
            nexdb_log::manifest::LsmTreeKind::Keys => Tree::Keys,
            nexdb_log::manifest::LsmTreeKind::Index(i) => Tree::Index(i),
        }
    }

    /// Whether the tree's memtable is a key log (`KeyLogWriter`): every tree but the row
    /// tree, whose memtable is the delta log.
    pub const fn is_key_form(self) -> bool {
        !matches!(self, Tree::Rows)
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
    /// Phase 23 (ADR 0030 decision 3): an index backfill's run, temporary or installed
    /// (tag 4).
    Backfill,
}

impl Origin {
    /// The persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            Origin::Flush => 1,
            Origin::Compaction => 2,
            Origin::Spill => 3,
            Origin::Backfill => 4,
        }
    }

    /// The origin of a persisted tag.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Origin::Flush),
            2 => Some(Origin::Compaction),
            3 => Some(Origin::Spill),
            4 => Some(Origin::Backfill),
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
        Tree::Index(_) => {
            let raw: [u8; 8] = value
                .try_into()
                .map_err(|_| format!("owner value of {} bytes", value.len()))?;
            let owner = u64::from_le_bytes(raw);
            // ADR 0029 decision 2: the value is the entry's own `RowId` suffix.
            let suffix = key
                .len()
                .checked_sub(8)
                .map(|at| u64::from_be_bytes(key[at..].try_into().expect("8 bytes")));
            if suffix != Some(owner) {
                return Err(format!("index entry owner {owner} differs from its key"));
            }
            Ok(RunValue::Owner(owner))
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
    /// Phase 25a: the directory block's length (bytes 24–28; 0 for an entries run).
    zones_len: u32,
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
        out[24..28].copy_from_slice(&self.zones_len.to_le_bytes());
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
            zones_len: u32_at(b, 24),
            meta_crc: u32_at(b, 40),
            block_count: u32_at(b, 44),
            file_id: u64_at(b, 48),
        };
        Ok((footer, crc))
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// A put value handed to the writer: encoded (`put_row` or an owner) or a decoded row.
enum Put<'a> {
    Bytes(&'a [u8]),
    Row(&'a Row),
    /// Phase 25a: put `j` of a decoded group's columns, with the slots to write as NULL.
    Columns(&'a [nexdb_core::Column], usize, &'a [usize]),
}

/// Options of a [`RunWriter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOptions {
    /// Target size of a data block's encoded entries (`LsmConfig::block_bytes`).
    pub block_bytes: usize,
    /// Bloom filter density (`LsmConfig::bloom_bits_per_key`).
    pub bloom_bits_per_key: u32,
    /// What writes the run.
    pub origin: Origin,
    /// How the data blocks are encoded (Phase 15; the key tree is always `Entries`).
    pub format: BlockFormat,
    /// Format 2: a group closes at this many entries, at the next sequence boundary
    /// (`LsmConfig::group_entries`, shallow or deep by the output level).
    pub group_entries: usize,
    /// Format 2: a group closes when its estimate reaches this (see "Writing a group";
    /// `LsmConfig::group_bytes`).
    pub group_bytes: usize,
    /// Format 2: a group closes **inside** a sequence when its entries reach this (≤ the format
    /// bound 2^20, which G2 checks; default 2^20, 128 under `NEXDB_LSM_TINY`, never below the
    /// deep `group_entries`; `LsmConfig::max_group_entries`; findings R2-M2, R2-M3).
    pub max_group_entries: usize,
}

/// Phase 25a decision 3: the group targets, shallow (flush, spill and level-0 outputs) then
/// deep (rewrites into level 1 and below), in entries.
pub const DEFAULT_GROUP_ENTRIES: [usize; 2] = [4_096, 65_536];
/// The same in estimated bytes.
pub const DEFAULT_GROUP_BYTES: [usize; 2] = [64 << 10, 512 << 10];

impl RunOptions {
    /// The group bounds of the options.
    pub fn group_bounds(&self) -> GroupBounds {
        GroupBounds {
            group_entries: self.group_entries,
            group_bytes: self.group_bytes,
            max_group_entries: self.max_group_entries,
        }
    }
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            block_bytes: DEFAULT_BLOCK_BYTES,
            bloom_bits_per_key: DEFAULT_BLOOM_BITS_PER_KEY,
            origin: Origin::Flush,
            format: BlockFormat::Entries,
            group_entries: DEFAULT_GROUP_ENTRIES[0],
            group_bytes: DEFAULT_GROUP_BYTES[0],
            max_group_entries: MAX_GROUP_ENTRIES,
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
    /// Phase 25a: the row group being filled (column runs only).
    columns: Option<GroupBuilder>,
    /// Phase 25a: the encoded directory entries of the written groups.
    dir: Vec<u8>,
    /// The group being written continues into the next (a close inside a sequence).
    continued: bool,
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
        let origin = options.origin;
        // The key and index trees are always entries-format (Phase 15 decision 4).
        let mut options = options;
        if tree.is_key_form() {
            options.format = BlockFormat::Entries;
        }
        // Phase 16: a column run's slots are the first `schema_columns` of the format (a
        // compaction's inputs may predate an `ADD COLUMN` of the format).
        if let BlockFormat::Columns(specs) = &options.format {
            let n = (schema_columns as usize).min(specs.len());
            if n < specs.len() {
                options.format = BlockFormat::Columns(specs[..n].into());
            }
        }
        let columns = match &options.format {
            BlockFormat::Entries => None,
            BlockFormat::Columns(specs) => {
                // R3-M5: `max_group_entries` is a hard cap within the format bound, and never
                // below the group target.
                if options.max_group_entries > MAX_GROUP_ENTRIES
                    || options.max_group_entries < options.group_entries
                    || options.group_entries == 0
                {
                    return Err(Error::Unsupported {
                        message: format!(
                            "max_group_entries {} must lie in [group_entries {}, 2^20]",
                            options.max_group_entries, options.group_entries
                        ),
                    });
                }
                Some(GroupBuilder::new(specs.clone()))
            }
        };
        let mut file = vfs.create(&name)?;
        let mut header = encode_header(FileKind::Run, id).to_vec();
        header.push(tree.tag());
        header.push(options.format.tag());
        header.extend_from_slice(&[0; 2]);
        header.extend_from_slice(&table.get().to_le_bytes());
        header.extend_from_slice(&tree.index_id().to_le_bytes());
        header.extend_from_slice(&[0; 4]);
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
                origin,
            },
            last: None,
            poisoned: false,
            columns,
            dir: Vec::new(),
            continued: false,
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
        self.push_with(key, ts, value.map(Put::Bytes))
    }

    /// [`RunWriter::push`] of a decoded value (flushes and compactions): a column run takes the
    /// row directly (no `put_row` encode and decode, code review of Phase 15 items 1a–1b); an
    /// entries run encodes it.
    ///
    /// # Panics
    ///
    /// As [`RunWriter::push`].
    pub fn push_value(
        &mut self,
        key: &[u8],
        ts: Timestamp,
        value: Option<&RunValue>,
    ) -> Result<()> {
        match (value, self.columns.is_some()) {
            (Some(RunValue::Row(row)), true) => self.push_with(key, ts, Some(Put::Row(row))),
            (Some(v), _) => {
                let bytes = match v {
                    RunValue::Row(row) => encode_row_value(row),
                    RunValue::Owner(o) => encode_owner_value(*o).to_vec(),
                };
                self.push_with(key, ts, Some(Put::Bytes(&bytes)))
            }
            (None, _) => self.push_with(key, ts, None),
        }
    }

    /// Phase 25a (finding M1): [`RunWriter::push`] of put `j` of a decoded row group's
    /// `columns`, with the slots in `nulled` written as NULL (Phase 16 data removal). A column
    /// run copies the values by index (`Column::push_from`), building no `Row`; an entries run
    /// encodes the row.
    ///
    /// # Panics
    ///
    /// As [`RunWriter::push`].
    pub fn push_columns(
        &mut self,
        key: &[u8],
        ts: Timestamp,
        columns: &[nexdb_core::Column],
        j: usize,
        nulled: &[usize],
    ) -> Result<()> {
        if self.columns.is_some() {
            return self.push_with(key, ts, Some(Put::Columns(columns, j, nulled)));
        }
        let row = Row::new(
            columns
                .iter()
                .enumerate()
                .map(|(c, col)| {
                    if nulled.contains(&c) {
                        Value::Null
                    } else {
                        col.get(j)
                    }
                })
                .collect(),
        );
        self.push_with(key, ts, Some(Put::Row(&row)))
    }

    fn push_with(&mut self, key: &[u8], ts: Timestamp, put: Option<Put<'_>>) -> Result<()> {
        self.check()?;
        match (self.tree, &put) {
            (Tree::Rows, _) => assert_eq!(key.len(), 8, "row keys are 8 bytes"),
            (Tree::Keys | Tree::Index(_), Some(Put::Bytes(v))) => {
                assert_eq!(v.len(), 8, "owners are 8 bytes");
            }
            (Tree::Keys | Tree::Index(_), Some(Put::Row(_) | Put::Columns(..))) => {
                panic!("a row in a key tree")
            }
            (Tree::Keys | Tree::Index(_), None) => {}
        }
        if let Tree::Index(_) = self.tree {
            assert!(key.len() >= 8, "index entries end with their RowId");
        }
        let value_len = match &put {
            None => None,
            Some(Put::Bytes(v)) => Some(v.len() as u64),
            Some(Put::Row(r)) => Some(nexdb_log::codec::row_len(r) as u64),
            // `row_len` of the row the columns hold, without building it.
            Some(Put::Columns(cols, j, nulled)) => Some(
                4 + cols
                    .iter()
                    .enumerate()
                    .map(|(c, col)| {
                        if nulled.contains(&c) {
                            1
                        } else {
                            nexdb_log::codec::value_len(&col.get(*j))
                        }
                    })
                    .sum::<usize>() as u64,
            ),
        };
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
        if self.columns.is_some() {
            self.push_column(key, ts, put)?;
        } else {
            let bytes = match put {
                None => None,
                Some(Put::Bytes(v)) => Some(std::borrow::Cow::Borrowed(v)),
                Some(Put::Row(r)) => Some(std::borrow::Cow::Owned(encode_row_value(r))),
                Some(Put::Columns(..)) => unreachable!("push_columns encodes for entries runs"),
            };
            self.push_entry(key, key_len, ts, bytes.as_deref())?;
        }
        let p = &mut self.props;
        p.entries += 1;
        if same_key {
            p.shadowed += 1;
            let newer = self.last.as_ref().map_or(Timestamp::ZERO, |(_, t)| *t);
            p.max_shadow_ts = p.max_shadow_ts.max(newer);
        } else {
            p.distinct_keys += 1;
            // Phase 23: an index tree's filter holds the tuple prefixes (one hash per distinct
            // key, so the filter keeps a bit per distinct key, the open check's rule).
            self.hashes.push(key_hash(self.tree.filter_key(key)));
            if p.distinct_keys == 1 {
                p.min_key = key.into();
            }
        }
        p.tombstones += u64::from(value_len.is_none());
        p.data_bytes += value_len.unwrap_or(0);
        p.min_ts = p.min_ts.min(ts);
        p.max_ts = p.max_ts.max(ts);
        self.last = Some((key.into(), ts));
        Ok(())
    }

    /// Phase 25a: adds a row-tree entry to the row group, closing the group first by the
    /// spec's "Closing a group" (`GroupBuilder::close_before`). A row that does not fit the
    /// format poisons the writer (`StorageCorrupted`, a caller bug).
    fn push_column(&mut self, key: &[u8], ts: Timestamp, put: Option<Put<'_>>) -> Result<()> {
        let decoded;
        let (row, columns) = match put {
            None => (None, None),
            Some(Put::Row(r)) => (Some(r), None),
            Some(Put::Columns(cols, j, nulled)) => (None, Some((cols, j, nulled))),
            Some(Put::Bytes(v)) => {
                let mut r = Reader::new(v);
                match get_row(&mut r).and_then(|row| r.finish().map(|()| row)) {
                    Ok(row) => {
                        decoded = row;
                        (Some(&decoded), None)
                    }
                    Err(e) => return Err(self.poison(format!("column run value: {e}"))),
                }
            }
        };
        let sequence = row_sequence(key).expect("row keys are 8 bytes");
        let width = row
            .map(|r| r.values().len())
            .or(columns.map(|(cols, _, _)| cols.len()));
        let b = self.columns.as_ref().expect("column run");
        match b.close_before(sequence, width, &self.options.group_bounds()) {
            Close::No => {}
            Close::Boundary => self.write_block()?,
            Close::Continuation => {
                self.continued = true;
                self.write_block()?;
            }
        }
        let b = self.columns.as_mut().expect("column run");
        let pushed = match columns {
            Some((cols, j, nulled)) => b.push_columns(sequence, ts, cols, j, nulled),
            None => b.push(sequence, ts, row),
        };
        if let Err(e) = pushed {
            return Err(self.poison(format!("column run row: {e}")));
        }
        self.block_entries += 1;
        Ok(())
    }

    /// Poisons the writer with a `StorageCorrupted` error (a row that does not fit the format).
    fn poison(&mut self, reason: String) -> Error {
        self.poisoned = true;
        Error::StorageCorrupted {
            file: self.name.clone(),
            offset: self.written,
            reason,
        }
    }

    /// 13b: adds an entry to the entries block.
    fn push_entry(
        &mut self,
        key: &[u8],
        key_len: u32,
        ts: Timestamp,
        value: Option<&[u8]>,
    ) -> Result<()> {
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
        Ok(())
    }

    /// Writes the block being filled and its index entry.
    fn write_block(&mut self) -> Result<()> {
        let mut block = std::mem::take(&mut self.block);
        if let Some(b) = &mut self.columns {
            let (bytes, meta) = b.finish(std::mem::take(&mut self.continued));
            meta.encode(&mut self.dir);
            block = bytes;
        } else {
            block.extend_from_slice(&self.block_entries.to_le_bytes());
            let crc = crc32c::crc32c(&block);
            block.extend_from_slice(&crc.to_le_bytes());
        }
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

    /// Bytes written so far plus the block being filled (output splitting; a column block's
    /// estimated encoded size).
    pub fn bytes(&self) -> u64 {
        self.written
            + self.block.len() as u64
            + self
                .columns
                .as_ref()
                .filter(|b| !b.is_empty())
                .map_or(0, |b| b.estimate() as u64)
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
        let zones_len = if self.columns.is_some() {
            let from = meta.len();
            encode_directory(&self.dir, self.index_offsets.len(), &mut meta);
            meta.len() - from
        } else {
            0
        };
        let index_offset = self.written;
        let footer = Footer {
            index_offset,
            index_len: u32::try_from(index_len).expect("index fits a u32 length"),
            filter_offset: index_offset + index_len as u64,
            filter_len: u32::try_from(filter_len).expect("filter fits a u32 length"),
            props_offset: index_offset + (index_len + filter_len) as u64,
            props_len: u32::try_from(props_len).expect("properties fit a u32 length"),
            zones_len: u32::try_from(zones_len).expect("zones fit a u32 length"),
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

    /// [`Index::search`] when every block before `start` is known to be `before` (the
    /// previous, smaller key's result in a sorted batch): galloping forward from `start`, so
    /// a batch of nearby keys costs about one comparison each.
    fn search_from(
        &self,
        start: usize,
        before: &impl Fn(&[u8], Timestamp) -> bool,
    ) -> Option<usize> {
        let is_before = |i: usize| {
            let e = self.entry(i);
            before(e.last_key, e.last_ts)
        };
        if start >= self.count {
            return None;
        }
        if !is_before(start) {
            return Some(start);
        }
        // `lo` is before; the answer lies in (lo, hi].
        let (mut lo, mut step) = (start, 1usize);
        let mut hi = loop {
            let probe = start.saturating_add(step);
            if probe >= self.count {
                break self.count;
            }
            if !is_before(probe) {
                break probe;
            }
            lo = probe;
            step = step.saturating_mul(2);
        };
        let mut l = lo + 1;
        while l < hi {
            let mid = l + (hi - l) / 2;
            if is_before(mid) {
                l = mid + 1;
            } else {
                hi = mid;
            }
        }
        (l < self.count).then_some(l)
    }
}

/// A decoded data block: what the block cache holds (rows decoded to `Row` once).
#[derive(Debug)]
pub struct Block {
    keys: Box<[u8]>,
    key_ends: Box<[u32]>,
    ts: Box<[u64]>,
    values: Values,
    encoded_len: usize,
    /// Heap bytes of the block when decoded (the cache's charge at insert), see
    /// [`Block::charge`].
    charge: u64,
    /// Heap bytes the lazy values decoded since (Phase 21 review of item 9: a lazy block is
    /// charged what it holds, so its charge grows with each first decode).
    grown: std::sync::atomic::AtomicU64,
}

/// One lazily decoded put value of an entries-format block: the decode's result, kept.
type LazyCell = std::sync::OnceLock<std::result::Result<Option<RunValue>, String>>;

/// The values of a block: decoded at once (key-tree entries, 8-byte owners), decoded on
/// first access from the kept raw bytes (row-tree entries, Phase 21: the framing was walked
/// at decode, the value itself is checked when decoded), or materialized row by row from a
/// checked column block (Phase 15 decision 9: infallible after the whole-block check).
#[derive(Debug)]
enum Values {
    Eager(Box<[Option<RunValue>]>),
    LazyEntries {
        raw: Box<[u8]>,
        /// Per entry, the put value's bytes in `raw` (`None`: a tombstone).
        ranges: Box<[Option<(u32, u32)>]>,
        cells: Box<[LazyCell]>,
        /// Counts the decodes ([`crate::cache::CacheStats::entry_values_decoded`]).
        decoded: Option<Arc<std::sync::atomic::AtomicU64>>,
    },
    Lazy {
        block: Box<CheckedGroup>,
        cells: Box<[std::sync::OnceLock<Option<RunValue>>]>,
    },
    /// Phase 25a item A5: a row group read by a row-read cursor through the chunk cache. Only
    /// the row keys are unpacked (8 bytes an entry, so the cursor's search and `key` work as
    /// for any block); the timestamps, kinds and slots are read in place from the cached
    /// checked chunks, and a row is built by the cursor when it is asked for
    /// ([`Block::build_row`]).
    Chunks {
        n: usize,
        ts: Arc<CheckedChunk>,
        kinds: Option<Arc<CheckedChunk>>,
        slots: Box<[Arc<CheckedChunk>]>,
    },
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
                    .map(|v| match v.physical() {
                        Physical::Text(s) => arc_str_bytes(s.len()),
                        Physical::Json(j) => arc_str_bytes(j.as_str().len()),
                        Physical::Null
                        | Physical::Bool(_)
                        | Physical::I64(_)
                        | Physical::F64(_) => 0,
                    })
                    .sum::<usize>()
        }
    }
}

/// The heap bytes every row of a checked group holds once materialized (13b's
/// `value_heap_bytes` per row: its `Arc<[Value]>`; text and JSON share the columns' `Arc<str>`).
fn materialized_heap(group: &CheckedGroup) -> usize {
    group.keys.puts.iter().filter(|p| **p).count()
        * (16 + std::mem::size_of::<Value>() * group.columns.len())
}

impl Block {
    /// Decodes a block of `tree` (trailer included): [`Block::decode_owned`] of a copy.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_owned`].
    pub fn decode(bytes: &[u8], tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_owned(bytes.to_vec(), tree)
    }

    /// [`Block::decode_owned`] decoding every row-tree value at once (as key-tree values are),
    /// with every check, and charged in full: what a scan cursor loads, since it reads
    /// (almost) every value of its blocks (Phase 21 review of item 9). Point reads keep the
    /// lazy form.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_owned`]; a value's own check (UTF-8, JSON) as well.
    pub fn decode_eager(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_mode(bytes, tree, true)
    }

    /// Decodes a block of `tree` (trailer included), keeping `bytes`: checks the CRC, the
    /// framing, the entry count, the entry order and the row-key lengths. Key-tree values are
    /// decoded at once; a row-tree value's framing is walked without allocating (type tags
    /// and lengths: no UTF-8 check, no JSON parse) and the value itself is decoded, with every
    /// check, on first access ([`Block::value`], Phase 21). Total on any input.
    ///
    /// # Errors
    ///
    /// The rule that failed.
    pub fn decode_owned(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_mode(bytes, tree, false)
    }

    fn decode_mode(bytes: Vec<u8>, tree: Tree, eager: bool) -> std::result::Result<Self, String> {
        let eager = eager || tree.is_key_form();
        if bytes.len() < TRAILER_LEN {
            return Err("block truncated".to_owned());
        }
        let body = bytes.len() - 4;
        if crc32c::crc32c(&bytes[..body]) != u32_at(&bytes, body) {
            return Err("block CRC".to_owned());
        }
        let count = u32_at(&bytes, body - 4) as usize;
        let mut r = Reader::new(&bytes[..body - 4]);
        // Each entry takes at least 13 bytes, so the count bounds the allocations.
        if count == 0 || count.saturating_mul(13) > r.remaining() {
            return Err(format!("block entry count {count}"));
        }
        let mut keys = Vec::new();
        let mut key_ends = Vec::with_capacity(count);
        let mut ts = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(if eager { count } else { 0 });
        let mut ranges = Vec::with_capacity(if eager { 0 } else { count });
        let mut prev: Option<(usize, Timestamp)> = None;
        let mut value_heap = 0;
        let base = bytes.as_ptr() as usize;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            let t = Timestamp::new(r.u64()?);
            let value = match r.u8()? {
                0 => None,
                1 => Some(get_bytes(&mut r)?),
                k => return Err(format!("entry kind {k}")),
            };
            match eager {
                true => {
                    let v = value.map(|v| decode_value(tree, key, v)).transpose()?;
                    value_heap += v.as_ref().map_or(0, value_heap_bytes);
                    values.push(v);
                }
                false => {
                    let range = match value {
                        None => None,
                        Some(v) => {
                            if key.len() != 8 {
                                return Err(format!("row key of {} bytes", key.len()));
                            }
                            let mut vr = Reader::new(v);
                            let (_, heap) = skip_row(&mut vr)?;
                            vr.finish()?;
                            value_heap += heap;
                            let start = v.as_ptr() as usize - base;
                            let end = start + v.len();
                            Some((
                                u32::try_from(start).map_err(|_| "block too long")?,
                                u32::try_from(end).map_err(|_| "block too long")?,
                            ))
                        }
                    };
                    ranges.push(range);
                }
            }
            if let Some((start, pt)) = prev {
                let pk = &keys[start..];
                if entry_cmp((pk, pt), (key, t)) != Ordering::Less {
                    return Err("block entries out of order".to_owned());
                }
            }
            if tree == Tree::Rows && key.len() != 8 {
                return Err(format!("row key of {} bytes", key.len()));
            }
            if matches!(tree, Tree::Index(_)) && key.len() < 8 {
                return Err(format!("index entry of {} bytes", key.len()));
            }
            prev = Some((keys.len(), t));
            keys.extend_from_slice(key);
            key_ends.push(u32::try_from(keys.len()).map_err(|_| "block keys too long")?);
            ts.push(t.get());
        }
        r.finish()?;
        let encoded_len = bytes.len();
        // The cache holds an `Arc<Block>`: its counts and the struct, then the arrays and the
        // values' own allocations. A lazy block keeps its raw bytes instead and is charged
        // what it holds: no value yet (each first decode adds its value's heap to `grown`).
        let (values, per_entry, value_heap, raw) = if eager {
            (
                Values::Eager(values.into()),
                std::mem::size_of::<Option<RunValue>>(),
                value_heap,
                0,
            )
        } else {
            (
                Values::LazyEntries {
                    raw: bytes.into_boxed_slice(),
                    ranges: ranges.into(),
                    cells: (0..count).map(|_| LazyCell::new()).collect(),
                    decoded: None,
                },
                std::mem::size_of::<Option<(u32, u32)>>() + std::mem::size_of::<LazyCell>(),
                0,
                encoded_len,
            )
        };
        let charge = 16
            + std::mem::size_of::<Self>()
            + keys.len()
            + count * (4 + 8 + per_entry)
            + value_heap
            + raw;
        Ok(Self {
            keys: keys.into(),
            key_ends: key_ends.into(),
            ts: ts.into(),
            values,
            encoded_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Decodes a row group (Phase 25a, run format 2) of a run of `specs` described by `meta`:
    /// checks it completely (keys and every slot, rules G1 and G3–G16 that need no run
    /// context), then keeps it with its keys and materializes rows on first access. The charge
    /// is fixed here as an upper bound of the group's heap at any time (decision 9).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_group(
        bytes: Arc<[u8]>,
        specs: &[ColumnSpec],
        meta: &GroupMeta,
    ) -> std::result::Result<Self, String> {
        let group = CheckedGroup::check(bytes, specs, meta)?;
        let n = group.keys.sequences.len();
        let mut keys = Vec::with_capacity(8 * n);
        let mut key_ends = Vec::with_capacity(n);
        for seq in &group.keys.sequences {
            keys.extend_from_slice(&row_key(*seq));
            key_ends.push(u32::try_from(keys.len()).map_err(|_| "group keys too long")?);
        }
        let ts: Vec<u64> = group.keys.ts.iter().map(|t| t.get()).collect();
        let encoded_len = group.raw.encoded_len();
        let charge = 16
            + std::mem::size_of::<Self>()
            + std::mem::size_of::<CheckedGroup>()
            + encoded_len
            + keys.len()
            + n * (4
                + 8
                + 8
                + 8
                + 1
                + 4
                + std::mem::size_of::<std::sync::OnceLock<Option<RunValue>>>())
            + group.heap_bytes()
            + materialized_heap(&group);
        let cells = (0..n).map(|_| std::sync::OnceLock::new()).collect();
        Ok(Self {
            keys: keys.into(),
            key_ends: key_ends.into(),
            ts: ts.into(),
            encoded_len,
            values: Values::Lazy {
                block: Box::new(group),
                cells,
            },
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The checked row group, for a column run's block (its raw bytes serve columnar scans).
    pub fn column_block(&self) -> Option<&CheckedGroup> {
        match &self.values {
            Values::Lazy { block, .. } => Some(block),
            Values::Eager(_) | Values::LazyEntries { .. } | Values::Chunks { .. } => None,
        }
    }

    /// Counts this block's lazy value decodes in `counter` (the run's cache's).
    pub fn count_decodes_in(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) {
        if let Values::LazyEntries { decoded, .. } = &mut self.values {
            *decoded = Some(counter);
        }
    }

    /// Whether entry `i` is a put (not a tombstone), without decoding it.
    pub fn is_put(&self, i: usize) -> bool {
        match &self.values {
            Values::Eager(v) => v[i].is_some(),
            Values::LazyEntries { ranges, .. } => ranges[i].is_some(),
            Values::Lazy { block, .. } => block.is_put(i),
            Values::Chunks { kinds, .. } => kinds.as_ref().is_none_or(|k| k.kinds().is_put(i)),
        }
    }

    /// Entries in the block (at least one).
    pub fn len(&self) -> usize {
        match &self.values {
            Values::Chunks { n, .. } => *n,
            _ => self.ts.len(),
        }
    }

    /// Whether the block is empty (never, for a decoded block).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key of entry `i`.
    pub fn key(&self, i: usize) -> &[u8] {
        if self.key_ends.is_empty() {
            // A block of cached chunks: fixed 8-byte row keys.
            return &self.keys[8 * i..8 * i + 8];
        }
        let start = if i == 0 {
            0
        } else {
            self.key_ends[i - 1] as usize
        };
        &self.keys[start..self.key_ends[i] as usize]
    }

    /// The commit timestamp of entry `i`.
    pub fn ts(&self, i: usize) -> Timestamp {
        if let Values::Chunks { ts, .. } = &self.values {
            // A fully checked key chunk (G7: no `base + delta` overflows) reads every value.
            return Timestamp::new(
                ts.keys()
                    .get(i)
                    .expect("a fully checked timestamps chunk reads every value"),
            );
        }
        Timestamp::new(self.ts[i])
    }

    /// Phase 25a item A5: entry `i`'s value built from a block of cached chunks (`None`: a
    /// tombstone; a row-read cursor keeps the current one). For other blocks, the value
    /// [`Block::value`] holds, cloned.
    ///
    /// # Errors
    ///
    /// A value rule a chunk breaks (`ValueChunk::get`), as [`Block::value`].
    pub fn build_row(&self, i: usize) -> std::result::Result<Option<RunValue>, String> {
        let Values::Chunks { kinds, slots, .. } = &self.values else {
            return self.value(i).map(Option::<&RunValue>::cloned);
        };
        let j = match kinds {
            None => i,
            Some(k) if k.kinds().is_put(i) => k.kinds().rank(i),
            Some(_) => return Ok(None),
        };
        let values = slots
            .iter()
            .enumerate()
            .map(|(c, chunk)| chunk.slot().get(j).map_err(|e| format!("{e} (slot {c})")))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some(RunValue::Row(Row::new(values))))
    }

    /// The value of entry `i` (`None`: tombstone). A row-tree entries block decodes it on
    /// first access, with every check (UTF-8, JSON), and keeps the result; a column block
    /// materializes the row on first access.
    ///
    /// # Errors
    ///
    /// The decode rule a row-tree value broke (bytes under a valid CRC: a writer bug); the
    /// error is kept, so every access reports it.
    pub fn value(&self, i: usize) -> std::result::Result<Option<&RunValue>, String> {
        match &self.values {
            Values::Eager(v) => Ok(v[i].as_ref()),
            Values::LazyEntries {
                raw,
                ranges,
                cells,
                decoded,
            } => {
                let Some((start, end)) = ranges[i] else {
                    return Ok(None);
                };
                // Runs once per cell (the winner of a race), so each value's heap is added to
                // the block's charge exactly once.
                let cell = cells[i].get_or_init(|| {
                    if let Some(c) = decoded {
                        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let v =
                        decode_value(Tree::Rows, self.key(i), &raw[start as usize..end as usize]);
                    if let Ok(v) = &v {
                        self.grown.fetch_add(
                            value_heap_bytes(v) as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    v.map(Some)
                });
                match cell {
                    Ok(v) => Ok(v.as_ref()),
                    Err(e) => Err(e.clone()),
                }
            }
            Values::Lazy { block, cells } => Ok(cells[i]
                .get_or_init(|| {
                    let row = block.row(i).map(RunValue::Row);
                    if row.is_some() {
                        count_row_materialized();
                    }
                    row
                })
                .as_ref()),
            // Built by its cursor (`Block::build_row`), which holds the current row.
            Values::Chunks { .. } => Err("a value of cached chunks is built by its cursor".into()),
        }
    }

    /// The values of `slots` of entry `i`'s row (`None` overall: a tombstone; `None` per slot:
    /// a slot the stored row does not have), decoding only those slots of a row-tree value not
    /// decoded yet (Phase 21, projected decode; it does not fill the whole-row cell).
    ///
    /// # Errors
    ///
    /// As [`Block::value`]; a key-tree entry is not a row.
    pub fn value_columns(
        &self,
        i: usize,
        slots: &[usize],
    ) -> std::result::Result<Option<Vec<Option<Value>>>, String> {
        let project = |row: &Row| {
            slots
                .iter()
                .map(|s| row.values().get(*s).cloned())
                .collect::<Vec<_>>()
        };
        if let Values::LazyEntries {
            raw,
            ranges,
            cells,
            decoded,
        } = &self.values
        {
            let Some((start, end)) = ranges[i] else {
                return Ok(None);
            };
            match cells[i].get() {
                Some(Ok(Some(RunValue::Row(row)))) => return Ok(Some(project(row))),
                Some(Ok(_)) => return Err("a row-tree value that is not a row".to_owned()),
                Some(Err(e)) => return Err(e.clone()),
                None => {}
            }
            if let Some(c) = decoded {
                c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let mut r = Reader::new(&raw[start as usize..end as usize]);
            let values = get_row_slots(&mut r, slots)?;
            r.finish()?;
            return Ok(Some(values));
        }
        match self.value(i)? {
            None => Ok(None),
            Some(RunValue::Row(row)) => Ok(Some(project(row))),
            Some(RunValue::Owner(_)) => Err("value_columns of a key-tree entry".to_owned()),
        }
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

    /// The block's charge in the cache: the heap bytes it holds now, computed by
    /// [`Block::decode`] from the real sizes (the `Arc<Block>` and the struct, the key, offset,
    /// timestamp and value arrays, each row's `Arc<[Value]>` and its text and JSON
    /// `Arc<str>`s; no allocator overhead). Review of 13b items 2–3 (2026-11-03): twice the
    /// encoded length underestimated wide, NULL, bool and short-text rows about 4×.
    ///
    /// Phase 21 (review of item 9): a lazy entries block holds its raw bytes and the values
    /// decoded so far, so its charge starts without values and grows by each value's heap at
    /// its first decode (a projected decode keeps nothing and adds nothing). It never shrinks.
    /// Eager and column blocks keep the charge fixed at decode.
    pub fn charge(&self) -> u64 {
        self.charge + self.grown.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How a chunk is read ([`RunHandle::read_chunk`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkMode {
    /// Fully checked, for the cache.
    Cached,
    /// Structurally checked, not inserted (scans).
    Scan,
    /// Fully checked, outside the cache and the counters (debug checks).
    #[cfg(debug_assertions)]
    Unaccounted,
}

/// The cache part of chunk `c` (`1 +` its index; part 0 is an entries block).
fn part_of(c: ChunkId) -> u16 {
    match c {
        ChunkId::Sequences => 1,
        ChunkId::Timestamps => 2,
        ChunkId::Kinds => 3,
        ChunkId::Slot(s) => 4 + s,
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
    /// Phase 15: the data block format; Phase 25a: a column run's group directory.
    format: BlockFormat,
    groups: Vec<GroupMeta>,
    dir_bytes: usize,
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
        Self::open_format(vfs, run, tree, table, &BlockFormat::Entries)
    }

    /// [`RunHandle::open`] for a run of data block `format` (Phase 15): the header's format
    /// byte must match it and the footer's `zones_len` must be 0 exactly for an entries run
    /// (rule C1); a column run's zone block is read and checked (C11 layout, C12) and pinned.
    pub fn open_format(
        vfs: &dyn Vfs,
        run: &RunRef,
        tree: Tree,
        table: TableId,
        format: &BlockFormat,
    ) -> Result<Self> {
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
        let want = if tree.is_key_form() { 0 } else { format.tag() };
        // G0 (Phase 25a): a format-1 column run (Phase 15's blocks) is refused by name.
        if header[17] == 1 && want == 2 {
            return Err(corrupt(0, "G0: format 1 column run".into()));
        }
        if header[17] != want {
            return Err(corrupt(
                0,
                format!("C1: block format {} instead of {want}", header[17]),
            ));
        }
        if header[18..20] != [0; 2] {
            return Err(corrupt(0, "header padding".into()));
        }
        if (want == 0) != (footer.zones_len == 0) {
            return Err(corrupt(
                footer_at,
                format!("C1: zones_len {} for block format {want}", footer.zones_len),
            ));
        }
        let found = u32_at(&header, 20);
        if found != table.get() {
            return Err(corrupt(
                0,
                format!("table {found} instead of {}", table.get()),
            ));
        }
        let index = u32_at(&header, 24);
        if index != tree.index_id() {
            return Err(corrupt(
                0,
                format!("index {index} instead of {}", tree.index_id()),
            ));
        }
        if header[28..32] != [0; 4] {
            return Err(corrupt(0, "header padding".into()));
        }
        let f = footer;
        let layout_ok = f.index_offset >= RUN_HEADER_LEN as u64
            && f.filter_offset == f.index_offset + u64::from(f.index_len)
            && f.props_offset == f.filter_offset + u64::from(f.filter_len)
            && f.props_offset
                .checked_add(u64::from(f.props_len))
                .and_then(|e| e.checked_add(u64::from(f.zones_len)))
                == Some(footer_at);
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
        let (filter_bytes, rest) = rest.split_at(f.filter_len as usize);
        let (props_bytes, zone_bytes) = rest.split_at(f.props_len as usize);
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
        let groups = want == 2;
        if props.entries < blocks || (!groups && props.entries > blocks * MAX_BLOCK_ENTRIES as u64)
        {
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
        let dir_at = f.props_offset + u64::from(f.props_len);
        let mut groups = Vec::new();
        if let (BlockFormat::Columns(specs), Tree::Rows) = (format, tree) {
            // Phase 16 (C13): a run's slots are a prefix of the format's (slots only append).
            if props.schema_columns as usize > specs.len() {
                return Err(corrupt(
                    f.props_offset,
                    format!(
                        "C13: schema_columns {} above the format's {} columns",
                        props.schema_columns,
                        specs.len()
                    ),
                ));
            }
            let run_specs = &specs[..props.schema_columns as usize];
            let mut last_seqs = Vec::with_capacity(index.count);
            let mut lens = Vec::with_capacity(index.count);
            for g in 0..index.count {
                let e = index.entry(g);
                let seq = row_sequence(e.last_key).ok_or_else(|| {
                    corrupt(
                        f.index_offset,
                        format!("G2: group {g}: a row key of {} bytes", e.last_key.len()),
                    )
                })?;
                last_seqs.push(seq);
                lens.push(e.len);
            }
            // G2 and the open checks (finding M1): Σ entries and the distinct sum rule.
            groups = decode_directory(
                zone_bytes,
                run_specs,
                &last_seqs,
                &lens,
                props.entries,
                props.distinct_keys,
            )
            .map_err(|r| corrupt(dir_at, r))?;
        }
        let schema_columns = props.schema_columns as usize;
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
            // Phase 16: a column run's own slots, the first `schema_columns` of the format.
            format: match (format, tree) {
                (BlockFormat::Columns(specs), Tree::Rows) => {
                    BlockFormat::Columns(specs[..schema_columns].into())
                }
                _ => format.clone(),
            },
            groups,
            dir_bytes: zone_bytes.len(),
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
        self.block_as(i, false)
    }

    /// [`RunHandle::block`] for a scan cursor: a block read from the file is decoded eagerly
    /// and charged in full ([`Block::decode_eager`]), since a scan reads (almost) every value;
    /// a cached block is returned as cached, lazy or not (Phase 21 review of item 9).
    ///
    /// # Errors
    ///
    /// As [`RunHandle::block`].
    pub fn block_for_scan(&self, i: usize) -> Result<Arc<Block>> {
        self.block_as(i, true)
    }

    /// The block a run cursor loads (item A5). An entries run's: [`RunHandle::block_for_scan`].
    /// A format-2 group: for an `isolated` cursor (compaction and GC inputs) read from the file
    /// and checked whole, neither looked up nor inserted (coordinator, after the review of
    /// A3–A4 M3); for a row-read cursor built from the cached checked chunks (keys unpacked,
    /// rows built on first access), which it shares with point reads.
    fn block_for_cursor(&self, i: usize, isolated: bool) -> Result<Arc<Block>> {
        if !self.grouped() {
            return self.block_for_scan(i);
        }
        if isolated {
            return Ok(Arc::new(self.read_block_as(i, true)?));
        }
        Ok(Arc::new(self.group_from_chunks(i)?))
    }

    /// Group `g` as a block of cached chunks (row-read cursors): its row keys unpacked (8
    /// bytes an entry), its timestamps, kinds and slots held as checked chunks and read in
    /// place. Not counted in `chunks_read` (the point path's counter).
    fn group_from_chunks(&self, g: usize) -> Result<Block> {
        let m = &self.groups[g];
        let n = m.entries as usize;
        let corrupt = |r: String| self.corrupt_block(g, r);
        let seqs = self.chunk_as(g, ChunkId::Sequences, false)?;
        let tss = self.chunk_as(g, ChunkId::Timestamps, false)?;
        let kinds = if m.clean {
            None
        } else {
            Some(self.chunk_as(g, ChunkId::Kinds, false)?)
        };
        let mut keys = Vec::with_capacity(8 * n);
        for s in seqs.keys().to_vec().map_err(corrupt)? {
            keys.extend_from_slice(&row_key(s));
        }
        let slots = (0..m.slots)
            .map(|c| self.chunk_as(g, ChunkId::Slot(c), false))
            .collect::<Result<Vec<_>>>()?;
        let block = Block {
            encoded_len: m.encoded_len(),
            keys: keys.into(),
            key_ends: Box::default(),
            ts: Box::default(),
            values: Values::Chunks {
                n,
                ts: tss,
                kinds,
                slots: slots.into(),
            },
            charge: 0,
            grown: std::sync::atomic::AtomicU64::new(0),
        };
        let last = n - 1;
        self.check_bounds(
            g,
            (block.key(0), block.ts(0)),
            (block.key(last), block.ts(last)),
        )
        .map_err(|r| corrupt(r.into()))?;
        Ok(block)
    }

    fn block_as(&self, i: usize, eager: bool) -> Result<Arc<Block>> {
        if self.grouped() {
            // Phase 25a item A5: the cache holds a format-2 run's chunks, never a decoded
            // group. A group read as a block (run cursors: compactions, GC, row reads; and
            // tests) is read from the file and checked whole, neither looked up nor inserted
            // (coordinator, review of A3–A4 M3: cursors are isolated from the cache).
            return Ok(Arc::new(self.read_block_as(i, eager)?));
        }
        let offset = self.index.entry(i).offset;
        if let Some(cache) = &self.cache
            && let Some(block) = cache.get(self.id(), offset)
        {
            return Ok(block);
        }
        let block = Arc::new(self.read_block_as(i, eager)?);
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
        self.index.bytes.len()
            + self.filter.heap_bytes()
            + self.props.heap_bytes()
            + self.dir_bytes
            + self
                .groups
                .iter()
                .map(|g| {
                    std::mem::size_of::<GroupMeta>()
                        + 4 * g.chunk_lens.len()
                        + g.zones.len() * std::mem::size_of::<Zone>()
                        + g.zones.iter().map(Zone::heap_bytes).sum::<usize>()
                })
                .sum::<usize>()
    }

    /// The data block format.
    pub fn format(&self) -> &BlockFormat {
        &self.format
    }

    /// The zone maps of group `i` (column runs; one per zoned slot, Json excluded).
    pub fn zones(&self, i: usize) -> Option<&[Zone]> {
        self.groups.get(i).map(|g| &*g.zones)
    }

    /// The group directory (format 2 only; empty otherwise).
    pub fn groups(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// Counts `n` values decoded from this run's chunks in `CacheStats::column_values_decoded`
    /// (item A10c: the batched gather of `multi_point_read_columns`).
    pub(crate) fn count_column_values(&self, n: u64) {
        if let Some(cache) = &self.cache {
            cache.count_column_values(n);
        }
    }

    /// Whether the run is of row groups (format 2: a column-primary row tree).
    fn grouped(&self) -> bool {
        !self.groups.is_empty()
    }

    /// Chunk `c` of group `g`, cached or read, fully checked and inserted (point reads,
    /// `multi_get` and fetches; item A5). Counted in `CacheStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming the violated rule, or `Io`.
    pub fn chunk(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        self.chunk_as(g, c, true)
    }

    /// [`RunHandle::chunk`], counted in `chunks_read` if `count` (not the sequences a
    /// timestamps check reads for itself).
    fn chunk_as(&self, g: usize, c: ChunkId, count: bool) -> Result<Arc<CheckedChunk>> {
        let offset = self.index.entry(g).offset;
        if let Some(cache) = &self.cache {
            if count {
                cache.count_chunk_read();
            }
            if let Some(chunk) = cache.get_chunk(self.id(), offset, part_of(c)) {
                return Ok(chunk);
            }
        }
        let chunk = Arc::new(self.read_chunk(g, c, ChunkMode::Cached)?);
        if let Some(cache) = &self.cache {
            cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
        }
        Ok(chunk)
    }

    /// Without inserting: the cached chunk through `peek`, else read and structurally checked
    /// (scans; Phase 15 decision 8). Not counted in `CacheStats::chunks_read` (the point
    /// path's): a scan counts its chunks in `ScanStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunk_for_scan(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        Ok(self.chunk_for_scan_read(g, c)?.0)
    }

    /// [`RunHandle::chunk_for_scan`], and whether the chunk was read from the file (`true`:
    /// structurally checked, its CRC verified; `false`: peeked from the cache, fully checked).
    /// Item A6b: the scan's `chunks_checked_structural` and `crc_bytes`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunk_for_scan_read(&self, g: usize, c: ChunkId) -> Result<(Arc<CheckedChunk>, bool)> {
        if let Some(cache) = &self.cache {
            let offset = self.index.entry(g).offset;
            if let Some(chunk) = cache.peek_chunk(self.id(), offset, part_of(c)) {
                return Ok((chunk, false));
            }
        }
        Ok((Arc::new(self.read_chunk(g, c, ChunkMode::Scan)?), true))
    }

    /// **Test support** (corruption tests, item A6b): the file offset of chunk `c` of group
    /// `g`.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn chunk_offset(&self, g: usize, c: ChunkId) -> u64 {
        self.index.entry(g).offset + self.groups[g].chunk_range(c).start as u64
    }

    /// Debug checks only: chunk `c` of group `g` read and fully checked, without the cache
    /// and without counters (finding M8).
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    #[cfg(debug_assertions)]
    pub fn read_chunk_unaccounted(&self, g: usize, c: ChunkId) -> Result<CheckedChunk> {
        self.read_chunk(g, c, ChunkMode::Unaccounted)
    }

    /// Reads and checks chunk `c` of group `g` (rules G1, G3–G14 by chunk; the full check in
    /// every mode but `Scan`).
    fn read_chunk(&self, g: usize, c: ChunkId, mode: ChunkMode) -> Result<CheckedChunk> {
        let corrupt = |r: String| self.corrupt_block(g, format!("{r} (chunk {c:?})"));
        let (Some(m), BlockFormat::Columns(specs)) = (self.groups.get(g), &self.format) else {
            return Err(self.corrupt_block(g, "a chunk of a run without groups".into()));
        };
        let range = m.chunk_range(c);
        if range.is_empty() {
            return Err(corrupt("G1: the chunk is absent".into()));
        }
        let at = self.index.entry(g).offset + range.start as u64;
        let bytes = self.file.read_at(at, range.len())?;
        if bytes.len() != range.len() {
            return Err(corrupt("G1: chunk truncated".into()));
        }
        let bytes: Arc<[u8]> = bytes.into();
        let full = mode != ChunkMode::Scan;
        let n = m.entries as usize;
        let keys = |bytes: Arc<[u8]>| {
            if full {
                PackedU64::full(bytes, n)
            } else {
                PackedU64::structural(bytes, n)
            }
        };
        Ok(match c {
            ChunkId::Sequences => {
                let k = keys(bytes).map_err(corrupt)?;
                check_sequences(&k, m).map_err(corrupt)?;
                CheckedChunk::Keys(k)
            }
            ChunkId::Timestamps => {
                let k = keys(bytes).map_err(corrupt)?;
                // Within a sequence's entries the timestamps descend: they need the sequences.
                let seqs = if m.distinct < m.entries {
                    Some(match mode {
                        ChunkMode::Cached => self.chunk_as(g, ChunkId::Sequences, false)?,
                        ChunkMode::Scan => self.chunk_for_scan(g, ChunkId::Sequences)?,
                        #[cfg(debug_assertions)]
                        ChunkMode::Unaccounted => {
                            Arc::new(self.read_chunk(g, ChunkId::Sequences, mode)?)
                        }
                    })
                } else {
                    None
                };
                check_timestamps(&k, seqs.as_deref().map(CheckedChunk::keys), m)
                    .map_err(corrupt)?;
                // G4 with the index: across a continuation the first is below the previous
                // group's last; the last is the index entry's.
                if m.continues
                    && k.get(0).map_err(corrupt)? >= self.index.entry(g - 1).last_ts.get()
                {
                    return Err(corrupt(
                        "G4: a continuation's timestamp does not descend".into(),
                    ));
                }
                let last = k.get(n - 1).map_err(corrupt)?;
                if last != self.index.entry(g).last_ts.get() {
                    return Err(corrupt(
                        "G4: the last timestamp differs from the index".into(),
                    ));
                }
                CheckedChunk::Keys(k)
            }
            ChunkId::Kinds => CheckedChunk::Kinds(
                PutBits::structural(bytes, n, m.puts as usize).map_err(corrupt)?,
            ),
            ChunkId::Slot(slot) => {
                let spec = specs[usize::from(slot)];
                let v = if full {
                    let v = ValueChunk::full(bytes, spec, m.puts).map_err(corrupt)?;
                    v.check_zone(m.zone(specs, usize::from(slot)))
                        .map_err(corrupt)?;
                    v
                } else {
                    ValueChunk::structural(bytes, spec, m.puts).map_err(corrupt)?
                };
                CheckedChunk::Slot(v)
            }
        })
    }

    /// Group `i`'s raw bytes with its directory entry (G1 for its length), read from the file
    /// without the cache (Phase 15 decision 8; item A5: the cache holds chunks, not groups).
    /// Column runs only.
    pub fn read_raw(&self, i: usize) -> Result<RawGroup> {
        let e = self.index.entry(i);
        let corrupt = |reason: String| Error::StorageCorrupted {
            file: self.name.clone(),
            offset: e.offset,
            reason,
        };
        let Some(meta) = self.groups.get(i) else {
            return Err(corrupt("read_raw of an entries run".into()));
        };
        let bytes = self.read_block_bytes(i)?;
        RawGroup::new(bytes.into(), meta.clone()).map_err(corrupt)
    }

    /// Checks a group's keys against the run (G3 and G4 with the index): the last entry is the
    /// index entry's, the first follows the previous group's last (across a continuation too:
    /// a lower timestamp), group 0 starts at `min_key`.
    pub fn check_keys(&self, i: usize, keys: &crate::colblock::BlockKeys) -> Result<()> {
        let n = keys.sequences.len();
        let (first, last) = (row_key(keys.sequences[0]), row_key(keys.sequences[n - 1]));
        self.check_bounds(i, (&first, keys.ts[0]), (&last, keys.ts[n - 1]))
            .map_err(|r| Error::StorageCorrupted {
                file: self.name.clone(),
                offset: self.index.entry(i).offset,
                reason: format!("G4: {r}"),
            })
    }

    /// Block `i`'s first and last entries against the run (13b's checks, rule C4): the last is
    /// the index entry's, the first follows the previous block's last, block 0 starts at
    /// `min_key` (the last block's last key is `max_key` through the index, checked at open).
    fn check_bounds(
        &self,
        i: usize,
        first: (&[u8], Timestamp),
        last: (&[u8], Timestamp),
    ) -> std::result::Result<(), &'static str> {
        let e = self.index.entry(i);
        if last.0 != e.last_key || last.1 != e.last_ts {
            return Err("last entry differs from the index");
        }
        if i > 0 {
            let p = self.index.entry(i - 1);
            if entry_cmp((p.last_key, p.last_ts), first) != Ordering::Less {
                return Err("first entry not after the previous block");
            }
        } else if first.0 != &*self.props.min_key {
            return Err("first key differs from min_key");
        }
        Ok(())
    }

    /// Phase 23: whether an index tree's run may hold an entry starting with `prefix` (a
    /// tuple prefix; `hash` is [`key_hash`]`(prefix)`): its key range reaches keys with the
    /// prefix and its filter, over the entries' prefixes, passes it (counted as a filter
    /// probe).
    pub fn may_contain_prefix(&self, prefix: &[u8], hash: u64) -> bool {
        let p = &self.props;
        if *p.max_key < *prefix || (*p.min_key > *prefix && !p.min_key.starts_with(prefix)) {
            return false;
        }
        let passed = self.filter.may_contain(hash);
        if let Some(cache) = &self.cache {
            cache.count_filter_probe(passed);
        }
        passed
    }

    /// Whether `key` may be in the run: inside `[min_key, max_key]` and passing the filter.
    pub fn may_contain(&self, key: &[u8], hash: u64) -> bool {
        *self.props.min_key <= *key && *key <= *self.props.max_key && self.filter.may_contain(hash)
    }

    /// `StorageCorrupted` naming this run and data block `i`'s offset (a decode failure).
    pub fn corrupt_block(&self, i: usize, reason: String) -> Error {
        Error::StorageCorrupted {
            file: self.name.clone(),
            offset: self.index.entry(i).offset,
            reason,
        }
    }

    /// Reads data block `i` into a buffer of its index length (one read into the caller's
    /// buffer, Phase 21: no intermediate copy).
    fn read_block_bytes(&self, i: usize) -> Result<Vec<u8>> {
        let e = self.index.entry(i);
        let mut bytes = vec![0; e.len as usize];
        let n = self.file.read_into(e.offset, &mut bytes)?;
        if n != bytes.len() {
            return Err(self.corrupt_block(i, "block truncated".into()));
        }
        Ok(bytes)
    }

    /// Reads and decodes data block `i` (one read, bypassing the cache); a CRC or decode failure, or a last
    /// entry that differs from the index's, is `StorageCorrupted` with the block's offset.
    pub fn read_block(&self, i: usize) -> Result<Block> {
        self.read_block_as(i, false)
    }

    fn read_block_as(&self, i: usize, eager: bool) -> Result<Block> {
        let corrupt = |reason: String| self.corrupt_block(i, reason);
        let bytes = self.read_block_bytes(i)?;
        let block = match (&self.format, self.tree) {
            (BlockFormat::Columns(specs), Tree::Rows) => {
                let meta = self
                    .groups
                    .get(i)
                    .ok_or_else(|| corrupt("a group beyond the directory".into()))?;
                Block::decode_group(bytes.into(), specs, meta).map_err(corrupt)?
            }
            _ => {
                let decode = if eager {
                    Block::decode_eager
                } else {
                    Block::decode_owned
                };
                let mut block = decode(bytes, self.tree).map_err(corrupt)?;
                if let Some(cache) = &self.cache {
                    if eager && self.tree == Tree::Rows {
                        // An eager decode decodes every put value now (counted as decodes).
                        let puts = (0..block.len()).filter(|i| block.is_put(*i)).count();
                        cache
                            .entry_values_counter()
                            .fetch_add(puts as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    block.count_decodes_in(cache.entry_values_counter());
                }
                block
            }
        };
        let last = block.len() - 1;
        self.check_bounds(
            i,
            (block.key(0), block.ts(0)),
            (block.key(last), block.ts(last)),
        )
        .map_err(|r| corrupt(r.into()))?;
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
        self.get_as(key, hash, at, true)
    }

    /// [`RunHandle::get`] without the entry's timestamp (review of A5, 8; the design's step
    /// 3): a clean format-2 group with `max_ts ≤ at` then reads no timestamps (the row-tree
    /// point reads of `TableReader::get` and `get_by_key`, which drop the timestamp).
    /// `Some(None)` is a tombstone, `Some(Some(v))` a put.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::get`].
    pub fn get_value(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<Option<RunValue>>> {
        Ok(self.get_as(key, hash, at, false)?.map(|(_, v)| v))
    }

    fn get_as(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
        need_ts: bool,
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
            Some(g) if self.grouped() => {
                let s = row_sequence(key).expect("row keys are 8 bytes");
                let mut t = Touched::new(self, g, 1);
                match t.find(s, at, need_ts)? {
                    Some((i, ts)) => Some((ts, t.value(i, None)?)),
                    None => None,
                }
            }
            Some(b) => {
                let block = self.block(b)?;
                let i = block.search(&before);
                if i < block.len() && block.key(i) == key {
                    let value = block.value(i).map_err(|r| self.corrupt_block(b, r))?;
                    Some((block.ts(i), value.cloned()))
                } else {
                    None
                }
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

impl RunHandle {
    /// Every entry of `key` in a format-2 run, newest first (`Levels::versions`, review of A5,
    /// 2): by the point path, not a cursor. The key's first entry is found as a point read
    /// finds it (a computed position in a dense group, else galloping in the sequences chunk);
    /// its entries are read in place from the timestamps, kinds and slot chunks, into each
    /// group it continues into. Work: the chunks of the groups holding the key, never a group
    /// rebuilt.
    ///
    /// # Errors
    ///
    /// A chunk's `StorageCorrupted` or `Io`.
    ///
    /// # Panics
    ///
    /// For a run that is not of row groups (a caller bug).
    pub fn versions_of(&self, key: &[u8]) -> Result<Vec<(Timestamp, Option<RunValue>)>> {
        assert!(self.grouped(), "versions_of a format-2 run");
        let mut out = Vec::new();
        if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
            return Ok(out);
        }
        let s = row_sequence(key).expect("row keys are 8 bytes");
        let seek = Seek::At(key, Timestamp::new(u64::MAX));
        let Some(mut g) = self.index.search(&seek.before()) else {
            return Ok(out);
        };
        loop {
            let m = &self.groups[g];
            let n = m.entries as usize;
            let mut t = Touched::new(self, g, 1);
            let Some(p) = t.locate(s)? else {
                break;
            };
            let mut i = p;
            while i < n && t.seq_at(i)? == s {
                let ts = if m.min_ts == m.max_ts {
                    m.max_ts
                } else {
                    t.ts_at(i)?
                };
                out.push((ts, t.value(i, None)?));
                i += 1;
            }
            if i == n && m.continued && g + 1 < self.index.count {
                g += 1;
                continue;
            }
            break;
        }
        Ok(out)
    }

    /// The batched point read of a run (Phase 21 item 7): for each `pending` index `k` (keys
    /// ascending), the newest entry of `keys[k]` at or below `at`, stored in `out[k]`; keys
    /// without one are left `None`. Each key is checked against the key range and the Bloom
    /// filter (counted as in [`RunHandle::get`]); the index search gallops forward from the
    /// previous key's block and the current block is reused while the next key falls in it,
    /// so each needed block is touched once. With `slots`, a put of the row tree is decoded
    /// projected ([`Block::value_columns`], packed by [`sparse_row`]).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn get_sorted(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        if self.grouped() {
            return self.get_sorted_groups(keys, hashes, pending, at, slots, out);
        }
        let mut hint = 0;
        let mut current: Option<(usize, Arc<Block>)> = None;
        for &k in pending {
            let key = keys[k];
            if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
                continue;
            }
            let passed = self.filter.may_contain(hashes[k]);
            if let Some(cache) = &self.cache {
                cache.count_filter_probe(passed);
            }
            if !passed {
                continue;
            }
            let seek = Seek::At(key, at);
            let before = seek.before();
            let found = match self.index.search_from(hint, &before) {
                None => {
                    hint = self.index.count;
                    None
                }
                Some(b) => {
                    hint = b;
                    let block = match &current {
                        Some((i, block)) if *i == b => block.clone(),
                        _ => {
                            let block = self.block(b)?;
                            current = Some((b, block.clone()));
                            block
                        }
                    };
                    let i = block.search(&before);
                    if i < block.len() && block.key(i) == key {
                        let value = match slots {
                            None => block
                                .value(i)
                                .map_err(|r| self.corrupt_block(b, r))?
                                .cloned(),
                            Some(slots) => block
                                .value_columns(i, slots)
                                .map_err(|r| self.corrupt_block(b, r))?
                                .map(|v| RunValue::Row(sparse_row(slots, v))),
                        };
                        Some((block.ts(i), value))
                    } else {
                        None
                    }
                }
            };
            match found {
                Some(f) => out[k] = Some(f),
                None => {
                    if let Some(cache) = &self.cache {
                        cache.count_filter_false_positive();
                    }
                }
            }
        }
        Ok(())
    }
}

impl RunHandle {
    /// [`RunHandle::get_sorted`] over a format-2 run (item A5; spec "Point reads, `multi_get`
    /// and fetches"): the keys are walked group by group; per touched group the chunks it
    /// needs are read once and held while it serves its keys, then dropped (R2-H2). A key's
    /// position is computed in a dense group, found by galloping from the previous key's
    /// position when the group serves few keys (`k_g < distinct / 16`), and by one linear
    /// pass over the decoded sequences otherwise (M4). A sequence continued across groups is
    /// found in the group the index search names (its first entry at or below `at`, R2-M3).
    #[allow(clippy::type_complexity)]
    fn get_sorted_groups(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let mut hint = 0;
        let mut touched: Option<Touched<'_>> = None;
        for (n, &k) in pending.iter().enumerate() {
            let key = keys[k];
            if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
                continue;
            }
            let passed = self.filter.may_contain(hashes[k]);
            if let Some(cache) = &self.cache {
                cache.count_filter_probe(passed);
            }
            if !passed {
                continue;
            }
            let seek = Seek::At(key, at);
            let before = seek.before();
            let found = match self.index.search_from(hint, &before) {
                None => {
                    hint = self.index.count;
                    None
                }
                Some(g) => {
                    hint = g;
                    if touched.as_ref().is_none_or(|t| t.g != g) {
                        // The keys this group may serve: the pending ones up to its last.
                        let last = self.index.entry(g).last_key;
                        let k_g = pending[n..]
                            .iter()
                            .take_while(|j| keys[**j] <= last)
                            .count();
                        touched = Some(Touched::new(self, g, k_g));
                    }
                    let t = touched.as_mut().expect("set above");
                    let s = row_sequence(key).expect("row keys are 8 bytes");
                    match t.find(s, at, slots.is_none())? {
                        Some((i, ts)) => Some((ts, t.value(i, slots)?)),
                        None => None,
                    }
                }
            };
            match found {
                Some(f) => out[k] = Some(f),
                None => {
                    if let Some(cache) = &self.cache {
                        cache.count_filter_false_positive();
                    }
                }
            }
        }
        Ok(())
    }
}

/// How a fetch finds its keys' positions in a group that is not dense (test hook:
/// `galloping_and_linear_fetch_agree`).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchSearch {
    /// By the rule (`k_g < distinct / 16`: galloping, else linear).
    Auto,
    /// Always galloping in the sequences chunk.
    Gallop,
    /// Always one linear pass over the decoded sequences.
    Linear,
}

// Phase 29a (criterion 4): the two test hooks below exist only with the `testing` feature;
// their call sites go through `fetch_search` and `count_row_materialized`, which without it
// return the rule and do nothing.
#[cfg(feature = "testing")]
thread_local! {
    static FETCH_SEARCH: std::cell::Cell<FetchSearch> = const {
        std::cell::Cell::new(FetchSearch::Auto)
    };
    static ROWS_MATERIALIZED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// **Test only:** forces this thread's fetches to one way of finding positions.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn set_fetch_search(mode: FetchSearch) {
    FETCH_SEARCH.with(|m| m.set(mode));
}

/// **Test only:** rows this thread materialized from decoded row groups (run cursors'
/// `EntryRef::value`; `compaction_copies_values_without_rows`).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn rows_materialized() -> u64 {
    ROWS_MATERIALIZED.with(std::cell::Cell::get)
}

/// This thread's way of finding positions: [`FetchSearch::Auto`] unless a test forced one.
#[inline]
fn fetch_search() -> FetchSearch {
    #[cfg(feature = "testing")]
    return FETCH_SEARCH.with(std::cell::Cell::get);
    #[cfg(not(feature = "testing"))]
    FetchSearch::Auto
}

/// Counts a row materialized from a decoded row group (a no-op without `testing`).
#[inline]
fn count_row_materialized() {
    #[cfg(feature = "testing")]
    ROWS_MATERIALIZED.with(|n| n.set(n.get() + 1));
}

/// One group touched by a point read or a fetch: the chunks it has needed so far, read once
/// each and held while the group serves its keys (R2-H2), and the search position.
struct Touched<'a> {
    run: &'a RunHandle,
    g: usize,
    /// Whether positions are found by one linear pass (`linear`) or by galloping.
    linear_wanted: bool,
    linear: Option<Vec<u64>>,
    seqs: Option<Arc<CheckedChunk>>,
    ts: Option<Arc<CheckedChunk>>,
    kinds: Option<Arc<CheckedChunk>>,
    slots: Vec<Option<Arc<CheckedChunk>>>,
    /// The previous key's position (galloping and the linear pass start there).
    from: usize,
    #[cfg(debug_assertions)]
    dense_checked: bool,
}

impl<'a> Touched<'a> {
    /// Group `g` of `run`, which is to serve about `k_g` keys.
    fn new(run: &'a RunHandle, g: usize, k_g: usize) -> Self {
        let m = &run.groups[g];
        let linear_wanted = match fetch_search() {
            FetchSearch::Auto => k_g >= (m.distinct as usize) / 16 && k_g > 1,
            FetchSearch::Gallop => false,
            FetchSearch::Linear => true,
        };
        Self {
            run,
            g,
            linear_wanted,
            linear: None,
            seqs: None,
            ts: None,
            kinds: None,
            slots: vec![None; usize::from(m.slots)],
            from: 0,
            #[cfg(debug_assertions)]
            dense_checked: false,
        }
    }

    fn meta(&self) -> &'a GroupMeta {
        &self.run.groups[self.g]
    }

    fn corrupt(&self, reason: String) -> Error {
        self.run.corrupt_block(self.g, reason)
    }

    fn held(
        run: &RunHandle,
        g: usize,
        cell: &mut Option<Arc<CheckedChunk>>,
        c: ChunkId,
    ) -> Result<Arc<CheckedChunk>> {
        if let Some(chunk) = cell {
            return Ok(chunk.clone());
        }
        let chunk = run.chunk(g, c)?;
        *cell = Some(chunk.clone());
        Ok(chunk)
    }

    fn seqs(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(self.run, self.g, &mut self.seqs, ChunkId::Sequences)
    }

    fn ts(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(self.run, self.g, &mut self.ts, ChunkId::Timestamps)
    }

    fn kinds(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(self.run, self.g, &mut self.kinds, ChunkId::Kinds)
    }

    fn slot(&mut self, c: usize) -> Result<Arc<CheckedChunk>> {
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit"));
        Self::held(self.run, self.g, &mut self.slots[c], id)
    }

    /// The sequence at entry `i`.
    fn seq_at(&mut self, i: usize) -> Result<u64> {
        let m = self.meta();
        if m.dense() {
            return Ok(m.first_seq + i as u64);
        }
        if let Some(v) = &self.linear {
            return Ok(v[i]);
        }
        let seqs = self.seqs()?;
        seqs.keys().get(i).map_err(|r| self.corrupt(r))
    }

    /// The first entry at or after the previous key's position whose sequence is `≥ s`.
    fn position(&mut self, s: u64) -> Result<usize> {
        if self.linear_wanted && self.linear.is_none() {
            let seqs = self.seqs()?;
            let k = seqs.keys();
            let v = (0..k.len())
                .map(|i| k.get(i))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|r| self.corrupt(r))?;
            self.linear = Some(v);
        }
        let from = self.from;
        if let Some(v) = &self.linear {
            let mut p = from;
            while p < v.len() && v[p] < s {
                p += 1;
            }
            return Ok(p);
        }
        let seqs = self.seqs()?;
        seqs.keys().gallop(from, s).map_err(|r| self.corrupt(r))
    }

    /// Debug builds (G15, R4-L5): a dense group's sequences are `first_seq + i`, checked once
    /// per touched group by an unaccounted read of its sequences chunk (G3 with `distinct =
    /// entries` and the ends implies it).
    #[cfg(debug_assertions)]
    fn check_dense(&mut self) -> Result<()> {
        if !self.dense_checked {
            self.run
                .read_chunk_unaccounted(self.g, ChunkId::Sequences)?;
            self.dense_checked = true;
        }
        Ok(())
    }

    /// The first entry of sequence `s` in this group, if it holds one: its computed position
    /// in a dense group, else found from the previous key's position.
    fn locate(&mut self, s: u64) -> Result<Option<usize>> {
        let m = self.meta();
        if s < m.first_seq || s > m.last_seq {
            return Ok(None);
        }
        if m.dense() {
            #[cfg(debug_assertions)]
            self.check_dense()?;
            return Ok(Some(
                usize::try_from(s - m.first_seq).expect("within the group"),
            ));
        }
        let p = self.position(s)?;
        self.from = p;
        Ok((p < m.entries as usize && self.seq_at(p)? == s).then_some(p))
    }

    /// Entry `i`'s timestamp, from the timestamps chunk.
    fn ts_at(&mut self, i: usize) -> Result<Timestamp> {
        let ts = self.ts()?;
        ts.keys()
            .get(i)
            .map(Timestamp::new)
            .map_err(|r| self.corrupt(r))
    }

    /// The entry of sequence `s` deciding a read at `at` in this group, with its timestamp:
    /// the first of `s`'s entries with `ts ≤ at`. A clean group with `max_ts ≤ at` reads no
    /// timestamps and no kinds (finding L2); its timestamp is then `max_ts` unless `need_ts`
    /// asks for the entry's own and `min_ts < max_ts` (a projected read does not use it).
    fn find(&mut self, s: u64, at: Timestamp, need_ts: bool) -> Result<Option<(usize, Timestamp)>> {
        let Some(p) = self.locate(s)? else {
            return Ok(None);
        };
        let m = self.meta();
        if m.clean {
            if m.max_ts <= at {
                let t = if need_ts && m.min_ts != m.max_ts {
                    self.ts_at(p)?
                } else {
                    m.max_ts
                };
                return Ok(Some((p, t)));
            }
            let t = self.ts_at(p)?;
            return Ok((t <= at).then_some((p, t)));
        }
        let n = m.entries as usize;
        let mut i = p;
        while i < n && self.seq_at(i)? == s {
            let t = self.ts_at(i)?;
            if t <= at {
                return Ok(Some((i, t)));
            }
            i += 1;
        }
        Ok(None)
    }

    /// Entry `i`'s value: `None` for a tombstone; else its row of the group's slots, or with
    /// `slots` those slots packed by [`sparse_row`] (a slot at or beyond the group's reads as
    /// absent: the default). Each value is decoded and checked as it is handed out
    /// (`ValueChunk::get`), and counted in `CacheStats::column_values_decoded`.
    fn value(&mut self, i: usize, slots: Option<&[usize]>) -> Result<Option<RunValue>> {
        let m = self.meta();
        let j = if m.clean {
            i
        } else {
            let kinds = self.kinds()?;
            let k = kinds.kinds();
            if !k.is_put(i) {
                return Ok(None);
            }
            k.rank(i)
        };
        let width = usize::from(m.slots);
        // Item A10b: the held chunk read in place (no `Arc` clone per value).
        let get = |t: &mut Self, c: usize| -> Result<Value> {
            if t.slots[c].is_none() {
                t.slot(c)?;
            }
            let chunk = t.slots[c].as_ref().expect("held above");
            chunk
                .slot()
                .get(j)
                .map_err(|r| t.corrupt(format!("{r} (slot {c})")))
        };
        let (row, decoded) = match slots {
            None => {
                let values = (0..width)
                    .map(|c| get(self, c))
                    .collect::<Result<Vec<_>>>()?;
                (Row::new(values), width)
            }
            // Item A10b: the sparse row built in place (one allocation): as wide as the group's
            // slots allow up to the first slot past them, `sparse_row`'s rule.
            Some(slots) => {
                let row_width = slots
                    .iter()
                    .filter(|c| **c >= width)
                    .min()
                    .copied()
                    .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
                let mut row = vec![Value::Null; row_width];
                let mut decoded = 0;
                for &c in slots {
                    if c < width {
                        let v = get(self, c)?;
                        if c < row_width {
                            row[c] = v;
                        }
                        decoded += 1;
                    }
                }
                (Row::new(row), decoded)
            }
        };
        if let Some(cache) = &self.run.cache {
            cache.count_column_values(decoded as u64);
        }
        Ok(Some(RunValue::Row(row)))
    }
}

/// A row holding the projected `values` of `slots` ([`Block::value_columns`]: `None` past the
/// stored row's width) such that [`Row::slot`](nexdb_core::Row::slot) reads every requested
/// slot as it would on the whole row: the row is as wide as the stored one up to the first
/// slot past it (those read the default), and slots not requested hold `Null`.
pub fn sparse_row(slots: &[usize], values: Vec<Option<Value>>) -> Row {
    let width = slots
        .iter()
        .zip(&values)
        .filter(|(_, v)| v.is_none())
        .map(|(s, _)| *s)
        .min()
        .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
    let mut row = vec![Value::Null; width];
    for (s, v) in slots.iter().zip(values) {
        if let Some(v) = v
            && *s < width
        {
            row[*s] = v;
        }
    }
    Row::new(row)
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(cache) = &self.cache {
            let index = &self.index;
            if self.groups.is_empty() {
                cache.evict_file(
                    self.id(),
                    (0..index.count).map(|i| (index.entry(i).offset, 0)),
                );
            } else {
                // Phase 25a: a group's chunks, parts 1 to 3 + slots.
                let keys = self.groups.iter().enumerate().flat_map(|(g, m)| {
                    let offset = index.entry(g).offset;
                    (1..=3 + m.slots).map(move |part| (offset, part))
                });
                cache.evict_file(self.id(), keys);
            }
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
    value: EntryValue<'a>,
}

/// Where an entry's value is.
#[derive(Clone, Copy, Debug)]
enum EntryValue<'a> {
    Tombstone,
    Value(&'a RunValue),
    /// Entry `i` of a decoded row group (Phase 25a, finding M1): values by index into its
    /// columns; the row is built only if asked for.
    Group(&'a Block, usize),
    /// Entry `i` of a block of cached chunks (a row-read cursor's): the row is built on the
    /// first call into the cursor's cell for its current entry.
    Built(&'a std::cell::OnceCell<Option<RunValue>>, &'a Block, usize),
}

impl<'a> EntryRef<'a> {
    /// An entry with `value` (`None`: a tombstone).
    pub fn new(key: &'a [u8], ts: Timestamp, value: Option<&'a RunValue>) -> Self {
        Self {
            key,
            ts,
            value: value.map_or(EntryValue::Tombstone, EntryValue::Value),
        }
    }

    /// Whether the entry is a put.
    pub fn is_put(&self) -> bool {
        match self.value {
            EntryValue::Tombstone => false,
            EntryValue::Value(_) => true,
            EntryValue::Group(b, i) | EntryValue::Built(_, b, i) => b.is_put(i),
        }
    }

    /// The value (`None`: a tombstone). A row group's entry builds its row on the first call
    /// (kept by the cursor's group), as a lazy block does.
    pub fn value(&self) -> Option<&'a RunValue> {
        match self.value {
            EntryValue::Tombstone => None,
            EntryValue::Value(v) => Some(v),
            // A decoded group was checked whole (`CheckedGroup::check`): materializing it is
            // infallible.
            EntryValue::Group(b, i) => b.value(i).expect("a checked group materializes every row"),
            // Cached chunks are fully checked at insert (G6–G12, G16): every value reads.
            EntryValue::Built(cell, b, i) => cell
                .get_or_init(|| {
                    b.build_row(i)
                        .expect("a fully checked chunk hands out every value")
                })
                .as_ref(),
        }
    }

    /// Phase 25a (finding M1): a put of a decoded row group as its group's columns and its
    /// index into them (`None` for a tombstone and for entries of other runs). A compaction
    /// copies these with `Column::push_from`, building no `Row`.
    pub fn columns(&self) -> Option<(&'a [nexdb_core::Column], usize)> {
        match self.value {
            EntryValue::Group(b, i) => {
                let g = b.column_block()?;
                g.is_put(i).then(|| (&g.columns[..], g.put_of[i] as usize))
            }
            _ => None,
        }
    }
}

/// A cursor over a run's entries in entry order, one block in memory at a time.
#[derive(Debug)]
pub struct RunCursor {
    run: Arc<RunHandle>,
    /// Phase 25a: a compaction's or GC rewrite's input, which reads without the cache.
    isolated: bool,
    /// The block the cursor is in (`block_count` at the end).
    block_index: usize,
    block: Option<Arc<Block>>,
    pos: usize,
    /// Phase 25a: a row-read cursor's current row over cached chunks, built on first use
    /// and dropped at the next move.
    row: std::cell::OnceCell<Option<RunValue>>,
    /// Entries passed since `Seek::First` (debug builds: checked against `props.entries` at
    /// the end; `None` for other seeks).
    #[cfg(debug_assertions)]
    scanned: Option<u64>,
}

impl RunCursor {
    /// A cursor at the first entry that `to` selects (at the end if there is none).
    pub fn seek(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        Self::seek_as(run, to, false)
    }

    /// [`RunCursor::seek`] for a compaction's or a GC rewrite's input (Phase 25a item A5): a
    /// format-2 group is read from the file and checked whole, outside the cache, and its
    /// entries expose their columns ([`EntryRef::columns`]).
    ///
    /// # Errors
    ///
    /// As [`RunCursor::seek`].
    pub fn seek_isolated(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        Self::seek_as(run, to, true)
    }

    pub(crate) fn seek_as(run: Arc<RunHandle>, to: Seek<'_>, isolated: bool) -> Result<Self> {
        let before = to.before();
        let mut c = Self {
            isolated,
            block_index: run.index.count,
            run,
            block: None,
            pos: 0,
            row: std::cell::OnceCell::new(),
            #[cfg(debug_assertions)]
            scanned: matches!(to, Seek::First).then_some(0),
        };
        if let Some(b) = c.run.index.search(&before) {
            let block = c.run.block_for_cursor(b, isolated)?;
            c.pos = block.search(&before);
            debug_assert!(c.pos < block.len(), "the block's last entry is not before");
            c.block_index = b;
            c.block = Some(block);
        }
        c.check_value()?;
        Ok(c)
    }

    /// The current entry, `None` at the end. Its value was decoded when the cursor moved
    /// onto it ([`RunCursor::seek`], [`RunCursor::advance`] fail on a corrupt value); after
    /// such a failed move it is `None` as well.
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        let block = self.block.as_ref()?;
        let (key, ts) = (block.key(self.pos), block.ts(self.pos));
        if self.run.grouped() {
            let value = if self.isolated {
                EntryValue::Group(block, self.pos)
            } else {
                EntryValue::Built(&self.row, block, self.pos)
            };
            return Some(EntryRef { key, ts, value });
        }
        // A value that failed to decode: the move onto it returned the error, and the
        // cursor shows no entry there (never a panic).
        Some(EntryRef::new(key, ts, block.value(self.pos).ok()?))
    }

    /// Decodes the current entry's value (lazy blocks), mapping a failure to
    /// `StorageCorrupted` naming the run and the block.
    fn check_value(&self) -> Result<()> {
        if let Some(block) = &self.block
            && !self.run.grouped()
        {
            block
                .value(self.pos)
                .map_err(|r| self.run.corrupt_block(self.block_index, r))?;
        }
        Ok(())
    }

    /// Moves to the next entry (reading the next block when the current one ends). At the end
    /// it stays at the end.
    pub fn advance(&mut self) -> Result<()> {
        let Some(block) = &self.block else {
            return Ok(());
        };
        self.pos += 1;
        self.row = std::cell::OnceCell::new();
        #[cfg(debug_assertions)]
        if let Some(n) = &mut self.scanned {
            *n += 1;
        }
        if self.pos < block.len() {
            return self.check_value();
        }
        self.block = None;
        self.pos = 0;
        self.block_index += 1;
        if self.block_index < self.run.index.count {
            self.block = Some(self.run.block_for_cursor(self.block_index, self.isolated)?);
            self.check_value()?;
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
