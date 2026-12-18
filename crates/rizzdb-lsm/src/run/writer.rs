//! The one job writing a run file: [`RunWriter`] and its options.

use std::cmp::Ordering;

use rizzdb_core::{Error, Result, Row, TableId, Timestamp, Value};
use rizzdb_log::codec::{Reader, Writer, get_row};
use rizzdb_log::files::{FileId, FileKind, FileRef, encode_header, file_name};
use rizzdb_log::manifest::RunRef;
use rizzdb_log::{Vfs, VfsFile};

use super::{
    BLOCK_LZ4_FLAG, BlockCompression, DEFAULT_BLOCK_BYTES, DEFAULT_BLOOM_BITS_PER_KEY,
    ENTRIES_COMPRESSED_FORMAT, ENTRIES_DELTA_FORMAT, Footer, MAX_BLOCK_ENTRIES, Origin,
    RESTART_INTERVAL, RUN_HEADER_LEN, RunProps, RunValue, Tree, common_prefix_len,
    encode_owner_value, encode_row_value, put_bytes, put_varint_u32, put_varint_u64, u32_at,
    u64_at, zigzag_encode_i64,
};
use crate::bloom::{BloomFilter, key_hash};
use crate::colblock::BlockFormat;
use crate::group::{
    Close, GroupBounds, GroupBuilder, GroupMeta, MAX_GROUP_BYTES, MAX_GROUP_ENTRIES,
    encode_directory,
};
use crate::key::{entry_cmp, row_sequence};

/// A put value handed to the writer: encoded (`put_row` or an owner) or a decoded row.
enum Put<'a> {
    Bytes(&'a [u8]),
    Row(&'a Row),
    /// Put `j` of a decoded group's columns, with the slots to write as NULL.
    Columns(&'a [rizzdb_core::Column], usize, &'a [usize]),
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
    /// How the data blocks are encoded (the key tree is always `Entries`).
    pub format: BlockFormat,
    /// Compression policy for entries-format runs (`Lz4` writes Format 3; `None` writes Format 0).
    pub compression: BlockCompression,
    /// Format 2: a group closes at this many entries, at the next sequence boundary
    /// (`LsmConfig::group_entries`, shallow or deep by the output level).
    pub group_entries: usize,
    /// Format 2: a group closes when its estimate reaches this (`LsmConfig::group_bytes`).
    pub group_bytes: usize,
    /// Format 2: a group closes **inside** a sequence when its entries reach this (≤ the format
    /// bound 2^20, which G2 checks; default 2^20, 128 under `RIZZDB_LSM_TINY`, never below the
    /// deep `group_entries`; `LsmConfig::max_group_entries`).
    pub max_group_entries: usize,
    /// Format 2: a group closes **inside** a sequence when its estimated bytes reach this (≤
    /// [`MAX_GROUP_BYTES`], which G2 checks; default 16 MiB, 16 KiB under `RIZZDB_LSM_TINY`, never
    /// below `group_bytes`; `LsmConfig::max_group_bytes`).
    pub max_group_bytes: usize,
    /// Format 2: the groups written together, column by column, hold at most this many bytes
    /// (one group may hold more); 0 writes each group alone (ADR-0034, amendment of
    /// 2026-12-04; `LsmConfig::cluster_bytes`). The writer keeps a cluster in memory.
    pub cluster_bytes: usize,
}

/// ADR-0034, amendment of 2026-12-04: the default bound of a cluster of groups.
pub const DEFAULT_CLUSTER_BYTES: usize = 8 << 20;
/// Default per-group byte cap inside a single sequence (`LsmConfig::max_group_bytes`; ADR-0034).
pub const DEFAULT_MAX_GROUP_BYTES: usize = 16 << 20;

/// Default group targets, shallow (flush, spill and level-0 outputs) then deep (rewrites into
/// level 1 and below), in entries.
pub const DEFAULT_GROUP_ENTRIES: [usize; 2] = [4_096, 65_536];
/// The same in estimated bytes.
pub const DEFAULT_GROUP_BYTES: [usize; 2] = [64 << 10, 2 << 20];

impl RunOptions {
    /// The group bounds of the options.
    pub fn group_bounds(&self) -> GroupBounds {
        GroupBounds {
            group_entries: self.group_entries,
            group_bytes: self.group_bytes,
            max_group_entries: self.max_group_entries,
            max_group_bytes: self.max_group_bytes,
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
            compression: BlockCompression::Lz4,
            group_entries: DEFAULT_GROUP_ENTRIES[0],
            group_bytes: DEFAULT_GROUP_BYTES[0],
            max_group_entries: MAX_GROUP_ENTRIES,
            max_group_bytes: DEFAULT_MAX_GROUP_BYTES,
            cluster_bytes: DEFAULT_CLUSTER_BYTES,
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
    /// Uncompressed logical entry bytes accumulated in `block` (for block-size targeting).
    block_raw_bytes: usize,
    /// Previous key (or index tuple prefix) in the current Format-3/4 block (empty at block start).
    block_prev_key: Vec<u8>,
    /// Previous owner sequence in the current Format-4 key/index block.
    block_prev_owner: u64,
    /// Previous commit timestamp in the current Format-4 key/index block.
    block_prev_ts: u64,
    /// Reusable scratch buffer for LZ4 block compression.
    comp_scratch: Vec<u8>,
    index_offsets: Vec<u32>,
    index_entries: Vec<u8>,
    hashes: Vec<u64>,
    props: RunProps,
    /// Key and ts of the last entry pushed.
    last: Option<(Box<[u8]>, Timestamp)>,
    poisoned: bool,
    /// The row group being filled (column runs only).
    columns: Option<GroupBuilder>,
    /// The encoded directory entries of the written groups.
    dir: Vec<u8>,
    /// The group being written continues into the next (a close inside a sequence).
    continued: bool,
    /// The closed groups of the cluster being filled, not yet in the file: each group's bytes
    /// and chunk lengths. `written` counts them (a cluster takes the bytes its groups would).
    cluster: Vec<(Vec<u8>, Box<[u32]>)>,
    /// The bytes of `cluster`.
    cluster_len: usize,
    /// Distinct `.blb` file ids referenced by entries pushed into this run (`ADR-0089`).
    blob_ids: std::collections::BTreeSet<u64>,
    /// Reusable scratch buffer for scanning raw row bytes for blob ids.
    blob_id_scratch: Vec<u64>,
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
        // The key and index trees are always entries-format.
        let mut options = options;
        if tree.is_key_form() {
            options.format = BlockFormat::Entries;
        }
        // A column run's slots are the first `schema_columns` of the format (a compaction's
        // inputs may predate an `ADD COLUMN` of the format).
        if let BlockFormat::Columns(specs) = &options.format {
            let n = (schema_columns as usize).min(specs.len());
            if n < specs.len() {
                options.format = BlockFormat::Columns(specs[..n].into());
            }
        }
        let columns = match &options.format {
            BlockFormat::Entries => None,
            BlockFormat::Columns(specs) => {
                // R3-M5: `max_group_entries` and `max_group_bytes` are hard caps within the format
                // bounds, and never below the group targets.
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
                if options.max_group_bytes > MAX_GROUP_BYTES
                    || options.max_group_bytes < options.group_bytes
                    || options.group_bytes == 0
                {
                    return Err(Error::Unsupported {
                        message: format!(
                            "max_group_bytes {} must lie in [group_bytes {}, {}]",
                            options.max_group_bytes, options.group_bytes, MAX_GROUP_BYTES
                        ),
                    });
                }
                Some(GroupBuilder::new(specs.clone()))
            }
        };
        let mut file = vfs.create(&name)?;
        let mut header = encode_header(FileKind::Run, id).to_vec();
        header.push(tree.tag());
        let format_tag = if columns.is_none() && options.compression == BlockCompression::Lz4 {
            if tree.is_key_form() {
                ENTRIES_DELTA_FORMAT
            } else {
                ENTRIES_COMPRESSED_FORMAT
            }
        } else {
            options.format.tag()
        };
        header.push(format_tag);
        header.extend_from_slice(&[0; 2]);
        header.extend_from_slice(&table.get().to_le_bytes());
        header.extend_from_slice(&tree.index_id().to_le_bytes());
        if format_tag == ENTRIES_DELTA_FORMAT {
            let crc = super::format::format4_header_crc(&header);
            header.extend_from_slice(&crc);
        } else {
            header.extend_from_slice(&[0; 4]);
        }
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
            block_raw_bytes: 0,
            block_prev_key: Vec::new(),
            block_prev_owner: 0,
            block_prev_ts: 0,
            comp_scratch: Vec::new(),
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
                blob_ids: Vec::new(),
            },
            last: None,
            poisoned: false,
            columns,
            dir: Vec::new(),
            continued: false,
            cluster: Vec::new(),
            cluster_len: 0,
            blob_ids: std::collections::BTreeSet::new(),
            blob_id_scratch: Vec::new(),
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

    /// Whether the run is one of entries, which takes a put's encoded bytes as they are
    /// ([`RunWriter::push`]); a run of row groups takes rows or columns.
    pub fn is_entries(&self) -> bool {
        self.columns.is_none()
    }

    /// [`RunWriter::push`] of a decoded value (flushes and compactions): a column run takes the
    /// row directly (avoiding a `put_row` encode and decode); an entries run encodes it.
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

    /// [`RunWriter::push`] of put `j` of a decoded row group's `columns`, with the slots in
    /// `nulled` written as NULL (dropped-column data removal). A column run copies the values by
    /// index (`Column::push_from`), building no `Row`; an entries run encodes the row.
    ///
    /// # Panics
    ///
    /// As [`RunWriter::push`].
    pub fn push_columns(
        &mut self,
        key: &[u8],
        ts: Timestamp,
        columns: &[rizzdb_core::Column],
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
            Some(Put::Row(r)) => Some(rizzdb_log::codec::row_len(r) as u64),
            // `row_len` of the row the columns hold, without building it.
            Some(Put::Columns(cols, j, nulled)) => Some(
                4 + cols
                    .iter()
                    .enumerate()
                    .map(|(c, col)| {
                        if nulled.contains(&c) {
                            1
                        } else {
                            rizzdb_log::codec::value_len(&col.get(*j))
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
        if self.tree == Tree::Rows {
            match &put {
                Some(Put::Row(r)) if r.has_blobs() => {
                    self.blob_ids.extend(r.blob_file_ids());
                }
                Some(Put::Bytes(v)) => {
                    self.blob_id_scratch.clear();
                    let mut r = Reader::new(v);
                    if rizzdb_log::codec::collect_blob_ids_from_row_bytes(
                        &mut r,
                        &mut self.blob_id_scratch,
                    )
                    .is_ok()
                    {
                        self.blob_ids.extend(self.blob_id_scratch.iter().copied());
                    }
                }
                _ => {}
            }
        }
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
            // An index tree's filter holds the tuple prefixes (one hash per distinct key, so the
            // filter keeps a bit per distinct key, the open check's rule).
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

    /// Adds a row-tree entry to the row group, closing the group first according to
    /// `GroupBuilder::close_before`. A row that does not fit the format poisons the writer
    /// (`StorageCorrupted`, a caller bug).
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
        let added_bytes = match columns {
            Some((cols, j, nulled)) => b.columns_entry_bytes_hint(sequence, ts, cols, j, nulled),
            None => b.entry_bytes_hint(sequence, ts, row),
        };
        match b.close_before_with_bytes(sequence, width, added_bytes, &self.options.group_bounds())
        {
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

    /// Adds an entry to the entries block (Format 0 raw or Format 3 prefix + varint).
    fn push_entry(
        &mut self,
        key: &[u8],
        key_len: u32,
        ts: Timestamp,
        value: Option<&[u8]>,
    ) -> Result<()> {
        if self.options.compression == BlockCompression::None {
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
            return Ok(());
        }

        let raw_est = 13 + key.len() + value.map_or(0, |v| 4 + v.len());
        if self.block_entries > 0
            && (self.block_raw_bytes + raw_est > self.options.block_bytes
                || self.block_entries as usize >= MAX_BLOCK_ENTRIES)
        {
            self.write_block()?;
        }
        if self.tree.is_key_form() {
            // Format 4 (ENTRIES_DELTA_FORMAT): prefix-compress the key (or tuple prefix before
            // the trailing 8-byte RowId for ordered indexes) and zigzag-delta-encode owner & ts.
            match self.tree {
                Tree::Index(_) => {
                    let tuple = &key[..key.len() - 8];
                    let owner = u64::from_be_bytes(
                        key[key.len() - 8..].try_into().expect("index key >= 8"),
                    );
                    let shared = common_prefix_len(&self.block_prev_key, tuple);
                    let unshared = tuple.len() - shared;
                    put_varint_u32(
                        u32::try_from(shared).expect("shared prefix fits u32"),
                        &mut self.block,
                    );
                    put_varint_u32(
                        u32::try_from(unshared).expect("unshared suffix fits u32"),
                        &mut self.block,
                    );
                    self.block.extend_from_slice(&tuple[shared..]);
                    let d_owner = owner.wrapping_sub(self.block_prev_owner) as i64;
                    put_varint_u64(zigzag_encode_i64(d_owner), &mut self.block);
                    let d_ts = ts.get().wrapping_sub(self.block_prev_ts) as i64;
                    put_varint_u64(zigzag_encode_i64(d_ts), &mut self.block);
                    match value {
                        None => self.block.push(0),
                        Some(v) => {
                            assert_eq!(
                                u64_at(v, 0),
                                owner,
                                "ordered-index owner must match key RowId suffix"
                            );
                            self.block.push(1);
                        }
                    }
                    self.block_prev_key.clear();
                    self.block_prev_key.extend_from_slice(tuple);
                    self.block_prev_owner = owner;
                    self.block_prev_ts = ts.get();
                }
                Tree::Keys => {
                    let shared = common_prefix_len(&self.block_prev_key, key);
                    let unshared = key.len() - shared;
                    put_varint_u32(
                        u32::try_from(shared).expect("shared prefix fits u32"),
                        &mut self.block,
                    );
                    put_varint_u32(
                        u32::try_from(unshared).expect("unshared suffix fits u32"),
                        &mut self.block,
                    );
                    self.block.extend_from_slice(&key[shared..]);
                    let d_ts = ts.get().wrapping_sub(self.block_prev_ts) as i64;
                    put_varint_u64(zigzag_encode_i64(d_ts), &mut self.block);
                    match value {
                        None => self.block.push(0),
                        Some(v) => {
                            debug_assert_eq!(v.len(), 8);
                            let owner = u64_at(v, 0);
                            self.block.push(1);
                            let d_owner = owner.wrapping_sub(self.block_prev_owner) as i64;
                            put_varint_u64(zigzag_encode_i64(d_owner), &mut self.block);
                            self.block_prev_owner = owner;
                        }
                    }
                    self.block_prev_key.clear();
                    self.block_prev_key.extend_from_slice(key);
                    self.block_prev_ts = ts.get();
                }
                Tree::Rows => unreachable!("checked by is_key_form"),
            }
            self.block_raw_bytes += raw_est;
            self.block_entries += 1;
            return Ok(());
        }

        let shared = if (self.block_entries as usize).is_multiple_of(RESTART_INTERVAL) {
            0
        } else {
            common_prefix_len(&self.block_prev_key, key)
        };
        let unshared = key.len() - shared;
        put_varint_u32(
            u32::try_from(shared).expect("shared prefix fits u32"),
            &mut self.block,
        );
        put_varint_u32(
            u32::try_from(unshared).expect("unshared suffix fits u32"),
            &mut self.block,
        );
        self.block.extend_from_slice(&key[shared..]);
        put_varint_u64(ts.get(), &mut self.block);
        match value {
            None => self.block.push(0),
            Some(v) => {
                self.block.push(1);
                let len = u32::try_from(v.len()).expect("value fits a u32 length");
                put_varint_u32(len, &mut self.block);
                self.block.extend_from_slice(v);
            }
        }
        self.block_prev_key.clear();
        self.block_prev_key.extend_from_slice(key);
        self.block_raw_bytes += raw_est;
        self.block_entries += 1;
        Ok(())
    }

    /// Writes the block being filled and its index entry.
    fn write_block(&mut self) -> Result<()> {
        let mut block = std::mem::take(&mut self.block);
        let mut chunk_lens = None;
        if let Some(b) = &mut self.columns {
            let (bytes, mut meta) = b.finish(std::mem::take(&mut self.continued));
            if self.cluster_len + bytes.len() > self.options.cluster_bytes {
                self.write_cluster()?;
            }
            meta.clustered = !self.cluster.is_empty();
            meta.encode(&mut self.dir);
            chunk_lens = Some(meta.chunk_lens);
            block = bytes;
        } else if self.options.compression == BlockCompression::Lz4 {
            crate::lz4::compress_block(&block, &mut self.comp_scratch);
            if self.comp_scratch.len() + 4 < block.len() {
                let raw_len = u32::try_from(block.len()).expect("block raw length fits u32");
                block.clear();
                block.extend_from_slice(&self.comp_scratch);
                block.extend_from_slice(&raw_len.to_le_bytes());
                block.extend_from_slice(&(self.block_entries | BLOCK_LZ4_FLAG).to_le_bytes());
            } else {
                block.extend_from_slice(&self.block_entries.to_le_bytes());
            }
            let crc = crate::sum::crc32c(&block);
            block.extend_from_slice(&crc.to_le_bytes());
        } else {
            block.extend_from_slice(&self.block_entries.to_le_bytes());
            let crc = crate::sum::crc32c(&block);
            block.extend_from_slice(&crc.to_le_bytes());
        }
        let offset = self.written;
        let len = u32::try_from(block.len()).expect("a block fits a u32 length");
        match chunk_lens {
            // A group waits in its cluster; its place in the file is already its own.
            Some(lens) => {
                self.check()?;
                self.written += block.len() as u64;
                self.cluster_len += block.len();
                self.cluster.push((std::mem::take(&mut block), lens));
            }
            None => self.append(&block)?,
        }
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
        self.block_raw_bytes = 0;
        self.block_prev_key.clear();
        self.block_prev_owner = 0;
        self.block_prev_ts = 0;
        block.clear();
        self.block = block;
        Ok(())
    }

    /// Appends a pre-encoded clean dense column row group produced by [`GroupBuilder::finish`]
    /// (for parallel pipelined bulk loading).
    ///
    /// # Panics
    ///
    /// Panics if this writer is not a `Tree::Rows` column run, if a partial group is buffered,
    /// if `meta` is not clean/dense, or if `meta.first_seq` is not strictly greater than the
    /// previously pushed sequence.
    pub fn push_encoded_group(
        &mut self,
        bytes: Vec<u8>,
        mut meta: GroupMeta,
        data_bytes: u64,
    ) -> Result<()> {
        self.check()?;
        assert!(
            self.columns.is_some(),
            "push_encoded_group requires a column run"
        );
        assert_eq!(
            self.tree,
            Tree::Rows,
            "push_encoded_group requires Tree::Rows"
        );
        assert_eq!(
            self.block_entries, 0,
            "cannot call push_encoded_group with buffered entries"
        );
        assert!(
            meta.clean && !meta.continues && !meta.continued && meta.entries > 0,
            "push_encoded_group requires a clean non-empty group"
        );
        assert_eq!(
            u64::from(meta.entries),
            meta.last_seq - meta.first_seq + 1,
            "push_encoded_group requires dense contiguous sequences"
        );
        if let Some((prev_key, _)) = &self.last {
            let prev_seq = row_sequence(prev_key).expect("row keys are 8 bytes");
            assert!(
                meta.first_seq > prev_seq,
                "push_encoded_group sequences must strictly increase"
            );
        }

        for seq in meta.first_seq..=meta.last_seq {
            let rk = crate::key::row_key(seq);
            self.hashes.push(key_hash(&rk));
        }
        let first_key = crate::key::row_key(meta.first_seq);
        let last_key = crate::key::row_key(meta.last_seq);
        if self.props.distinct_keys == 0 {
            self.props.min_key = first_key.into();
        }
        self.props.entries += u64::from(meta.entries);
        self.props.distinct_keys += u64::from(meta.distinct);
        self.props.data_bytes += data_bytes;
        self.props.min_ts = self.props.min_ts.min(meta.min_ts);
        self.props.max_ts = self.props.max_ts.max(meta.max_ts);
        self.last = Some((last_key.into(), meta.max_ts));

        if self.cluster_len + bytes.len() > self.options.cluster_bytes {
            self.write_cluster()?;
        }
        meta.clustered = !self.cluster.is_empty();
        meta.encode(&mut self.dir);
        let lens = meta.chunk_lens;
        let offset = self.written;
        let len = u32::try_from(bytes.len()).expect("a block fits a u32 length");
        self.written += bytes.len() as u64;
        self.cluster_len += bytes.len();
        self.cluster.push((bytes, lens));

        let at = u32::try_from(self.index_entries.len()).expect("index fits a u32 offset");
        self.index_offsets.push(at);
        let mut w = Writer::new();
        put_bytes(&mut w, &last_key);
        w.u64(meta.max_ts.get());
        w.u64(offset);
        w.u32(len);
        self.index_entries.extend_from_slice(&w.into_bytes());
        Ok(())
    }

    /// Writes the cluster being filled: chunk 0 of each of its groups, then chunk 1 of each,
    /// and so on (a group without a chunk, absent kinds or fewer slots, adds nothing there).
    /// The bytes are those the groups would take one after another, in another order.
    fn write_cluster(&mut self) -> Result<()> {
        let cluster = std::mem::take(&mut self.cluster);
        self.cluster_len = 0;
        self.check()?;
        if let [(bytes, _)] = &cluster[..] {
            if let Err(e) = self.file.append(bytes) {
                self.poisoned = true;
                return Err(e);
            }
            return Ok(());
        }
        let chunks = cluster.iter().map(|(_, l)| l.len()).max().unwrap_or(0);
        let mut at = vec![0usize; cluster.len()];
        let mut column = Vec::new();
        for c in 0..chunks {
            column.clear();
            for ((bytes, lens), at) in cluster.iter().zip(&mut at) {
                let len = lens.get(c).map_or(0, |l| *l as usize);
                column.extend_from_slice(&bytes[*at..*at + len]);
                *at += len;
            }
            if let Err(e) = self.file.append(&column) {
                self.poisoned = true;
                return Err(e);
            }
        }
        debug_assert!(cluster.iter().zip(&at).all(|((b, _), at)| b.len() == *at));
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

    /// Records out-of-row `.blb` file ids referenced by a pre-encoded group pushed via
    /// [`RunWriter::push_encoded_group`] (`ADR-0089`).
    pub fn note_blob_ids(&mut self, ids: impl IntoIterator<Item = u64>) {
        self.blob_ids.extend(ids);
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
        self.write_cluster()?;
        self.props.max_key = self.last.take().expect("entries").0;
        self.props.blob_ids = self.blob_ids.iter().copied().collect();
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
            meta_crc: crate::sum::crc32c(&meta),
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
