//! The open run: the index, opening and checking a file, its properties, and retire on
//! drop.

use std::cmp::Ordering;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use rizzdb_core::{Error, Result, TableId, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::codec::Reader;
use rizzdb_log::files::{FileId, FileKind, check_header, file_name};
use rizzdb_log::manifest::RunRef;

use super::{
    ENTRIES_COMPRESSED_FORMAT, ENTRIES_DELTA_FORMAT, FOOTER_LEN, Footer, MAX_BLOCK_ENTRIES,
    RUN_HEADER_LEN, RunFile, RunHandle, RunProps, TRAILER_LEN, Tree, get_bytes, u32_at,
};
use crate::bloom::BloomFilter;
use crate::cache::BlockCache;
use crate::colblock::{BlockFormat, ColumnSpec, Zone};
use crate::files::RunFiles;
use crate::group::{ChunkId, GroupMeta, decode_directory};
use crate::key::{entry_cmp, row_sequence};

/// Reserved `BlockCache` part tag for a run's block index (disjoint from entries block part `0`
/// and column chunk parts `1..=3 + u16::MAX`).
pub(super) const META_PART_INDEX: u32 = u32::MAX - 2;
/// Reserved `BlockCache` part tag for a run's Bloom filter.
pub(super) const META_PART_FILTER: u32 = u32::MAX - 1;
/// Reserved `BlockCache` part tag for a format-2 run's group directory.
pub(super) const META_PART_DIR: u32 = u32::MAX;

/// Constant-size section descriptors always pinned on [`RunHandle`] so evicted metadata blocks
/// can be reloaded and CRC-verified on demand (ADR-0014).
#[derive(Clone, Copy, Debug)]
pub(super) struct RunMetaLoc {
    pub(super) index_offset: u64,
    pub(super) index_len: u32,
    pub(super) index_crc: u32,
    pub(super) block_count: usize,
    pub(super) data_bytes: u64,
    pub(super) filter_offset: u64,
    pub(super) filter_len: u32,
    pub(super) filter_crc: u32,
    pub(super) dir_offset: u64,
    pub(super) dir_len: u32,
    pub(super) dir_crc: u32,
    pub(super) grouped: bool,
}

/// Pinned run metadata kept only by standalone handles without an attached [`BlockCache`].
pub(super) struct PinnedMeta {
    pub(super) index: Arc<Index>,
    pub(super) filter: Arc<BloomFilter>,
    pub(super) dir: Option<Arc<GroupDir>>,
}

/// Decoded format-2 row-group directory and optional multi-group cluster layout (ADR-0034),
/// cached in [`BlockCache`] when attached (ADR-0014).
#[derive(Debug)]
pub struct GroupDir {
    groups: Box<[GroupMeta]>,
    clusters: Option<Clusters>,
    charge_bytes: u64,
}

impl GroupDir {
    /// Shared empty group directory for non-grouped (entries-format) runs.
    #[must_use]
    pub fn empty() -> Arc<Self> {
        static EMPTY: OnceLock<Arc<GroupDir>> = OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| {
            Arc::new(Self {
                groups: Box::new([]),
                clusters: None,
                charge_bytes: 0,
            })
        }))
    }

    /// The decoded group metadata entries in order.
    #[must_use]
    pub fn as_slice(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// The zone maps of group `i`, if present.
    #[must_use]
    pub fn zones(&self, i: usize) -> Option<&[Zone]> {
        self.groups.get(i).map(|g| &*g.zones)
    }

    /// If group `g` belongs to a multi-group cluster (ADR-0034, column-by-column layout),
    /// returns that cluster's group index range `first..end`.
    #[must_use]
    pub fn cluster_bounds(&self, g: usize) -> Option<std::ops::Range<usize>> {
        self.clusters.as_ref().and_then(|cl| cl.group_cluster(g))
    }

    /// Whether group `g` lies in the file as one range (not in a cluster of several groups).
    pub(super) fn group_is_contiguous(&self, g: usize) -> bool {
        self.clusters
            .as_ref()
            .and_then(|cl| cl.of_group(g))
            .is_none()
    }

    /// The file offset of chunk `c` of group `g` (a column run).
    pub(super) fn chunk_at(&self, index: &Index, g: usize, c: ChunkId) -> u64 {
        let i = c.index();
        match self.clusters.as_ref().and_then(|cl| cl.of_group(g)) {
            None => index.entry(g).offset + self.groups[g].chunk_range(c).start as u64,
            Some((first, columns)) => {
                let Some(&col_start) = columns.get(i) else {
                    return index.entry(g).offset + self.groups[g].encoded_len() as u64;
                };
                let before: u64 = self.groups[first..g]
                    .iter()
                    .map(|m| m.chunk_lens.get(i).map_or(0, |l| u64::from(*l)))
                    .sum();
                col_start + before
            }
        }
    }

    /// Approximate heap bytes charged in [`BlockCache`].
    #[must_use]
    pub fn heap_bytes(&self) -> u64 {
        self.charge_bytes
    }

    fn compute_charge(groups: &[GroupMeta], clusters: Option<&Clusters>, dir_bytes: usize) -> u64 {
        let groups_bytes: usize = groups
            .iter()
            .map(|g| {
                std::mem::size_of::<GroupMeta>()
                    + 4 * g.chunk_lens.len()
                    + g.zones.len() * std::mem::size_of::<Zone>()
                    + g.zones.iter().map(Zone::heap_bytes).sum::<usize>()
            })
            .sum();
        let total = dir_bytes + clusters.map_or(0, Clusters::bytes) + groups_bytes;
        total.max(1) as u64
    }
}

impl Deref for GroupDir {
    type Target = [GroupMeta];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.groups
    }
}

/// The index block as its bytes on disk, validated at open and searched in place.
#[derive(Debug)]
pub(super) struct Index {
    bytes: Box<[u8]>,
    pub(super) count: usize,
}

/// One parsed index entry.
#[derive(Clone, Copy, Debug)]
pub(super) struct IndexEntry<'a> {
    pub(super) last_key: &'a [u8],
    pub(super) last_ts: Timestamp,
    pub(super) offset: u64,
    pub(super) len: u32,
}

impl Index {
    #[inline]
    pub(super) fn heap_bytes(&self) -> u64 {
        self.bytes.len().max(1) as u64
    }

    /// Parses entry `i` (bounds and framing were checked at open).
    pub(super) fn entry(&self, i: usize) -> IndexEntry<'_> {
        Self::parse(&self.bytes, i).expect("index entries validated at open")
    }

    fn parse(
        bytes: &[u8],
        i: usize,
    ) -> std::result::Result<IndexEntry<'_>, super::BlockDecodeError> {
        use super::BlockDecodeError;
        let at_pos = 4 + 4 * i;
        let at = bytes
            .get(at_pos..at_pos + 4)
            .ok_or(BlockDecodeError::Static("index offset array truncated"))?;
        let at = u32::from_le_bytes(at.try_into().expect("4 bytes")) as usize;
        let mut r = Reader::new(
            bytes
                .get(at..)
                .ok_or(BlockDecodeError::Static("index entry offset out of range"))?,
        );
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
    fn decode(
        bytes: &[u8],
        block_count: u32,
        data_end: u64,
        min_block_len: usize,
    ) -> std::result::Result<Self, super::BlockDecodeError> {
        use super::BlockDecodeError;
        let count = bytes
            .get(..4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or(BlockDecodeError::Static("index truncated"))?;
        if count != block_count || count == 0 {
            return Err(BlockDecodeError::IndexBlockCount {
                found: count,
                footer: block_count,
            });
        }
        let count = count as usize;
        let header_len = 4usize
            .checked_add(
                count
                    .checked_mul(4)
                    .ok_or(BlockDecodeError::Static("index count"))?,
            )
            .ok_or(BlockDecodeError::Static("index count"))?;
        if header_len > bytes.len() {
            return Err(BlockDecodeError::Static("index offset array truncated"));
        }
        let mut expected_at = header_len;
        let mut next_block = RUN_HEADER_LEN as u64;
        let mut prev: Option<IndexEntry<'_>> = None;
        for i in 0..count {
            let at = u32_at(bytes, 4 + 4 * i) as usize;
            if at != expected_at {
                return Err(BlockDecodeError::IndexEntryOffset {
                    entry: i,
                    found: at,
                    expected: expected_at,
                });
            }
            let e = Self::parse(bytes, i)?;
            expected_at = at + 4 + e.last_key.len() + 20;
            if e.offset != next_block {
                return Err(BlockDecodeError::IndexBlockOffset {
                    block: i,
                    found: e.offset,
                    expected: next_block,
                });
            }
            if (e.len as usize) < min_block_len {
                return Err(BlockDecodeError::IndexBlockTooShort {
                    block: i,
                    len: e.len,
                });
            }
            next_block = e.offset + u64::from(e.len);
            if let Some(p) = prev
                && entry_cmp((p.last_key, p.last_ts), (e.last_key, e.last_ts)) != Ordering::Less
            {
                return Err(BlockDecodeError::IndexEntryOutOfOrder(i));
            }
            prev = Some(e);
        }
        if expected_at != bytes.len() {
            return Err(BlockDecodeError::Static(
                "index entries do not fill the block",
            ));
        }
        if next_block != data_end {
            return Err(BlockDecodeError::BlocksEndMismatch {
                end: next_block,
                index_at: data_end,
            });
        }
        Ok(Self {
            bytes: bytes.into(),
            count,
        })
    }

    /// The first block whose last entry is not `before` (the block holding the first entry
    /// that is not), if any.
    pub(super) fn search(&self, before: &impl Fn(&[u8], Timestamp) -> bool) -> Option<usize> {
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
    pub(super) fn search_from(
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
    pub(super) fn before(&self) -> impl Fn(&[u8], Timestamp) -> bool + '_ {
        move |key: &[u8], ts: Timestamp| match *self {
            Seek::First => false,
            Seek::At(k, t) => entry_cmp((key, ts), (k, t)) == Ordering::Less,
            Seek::AfterKey(k) => key <= k,
        }
    }
}

/// Called with a run's id when its last handle drops (the checkpointer's retire queue: the
/// file is deleted only once no durable manifest references it).
pub type Retire = Arc<dyn Fn(FileId) + Send + Sync>;

impl std::fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHandle")
            .field("name", &self.name)
            .field("tree", &self.tree)
            .field("table", &self.table)
            .field("blocks", &self.meta.block_count)
            .field("props", &self.props)
            .finish_non_exhaustive()
    }
}

impl RunHandle {
    /// Opens the run a manifest references and checks it: `FileRef` checks (length, footer magic
    /// and CRC equal to the reference, footer id), the header (envelope magic and id, `tree`,
    /// `table`), the layout of the meta region and its `meta_crc` (one `read_at`), the index,
    /// filter and properties, and the properties against `run` (`entries`, `data_bytes`,
    /// `min/max_ts`, `min/max_key`). Any failure is `StorageCorrupted` naming the check; a
    /// missing file is the `Io` error of [`Vfs::open_read`].
    pub fn open(vfs: &dyn Vfs, run: &RunRef, tree: Tree, table: TableId) -> Result<Self> {
        Self::open_format(vfs, run, tree, table, &BlockFormat::Entries)
    }

    /// [`RunHandle::open`] for a run of data block `format`: the header's format byte must match
    /// it and the footer's `zones_len` must be 0 exactly for an entries run (rule C1); a column
    /// run's zone block is read and checked (C11 layout, C12). When [`RunHandle::with_cache`] is
    /// later attached, the index, filter, and group directory are dropped from the handle and
    /// read through the cache on demand (ADR-0014).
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
            .map_err(|r| corrupt(footer_at, r.to_string()))?;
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
        check_header(&header, FileKind::Run, run.file.id).map_err(|r| corrupt(0, r.to_string()))?;
        let hdr =
            super::format::wire::decode_run_header(&header).map_err(|r| corrupt(0, r.into()))?;
        if hdr.tree != tree.tag() {
            return Err(corrupt(
                0,
                format!("tree {} instead of {}", hdr.tree, tree.tag()),
            ));
        }
        let want = if tree.is_key_form() { 0 } else { format.tag() };
        // G0: a legacy format-1 column run is refused by name.
        if hdr.format == 1 && want == 2 {
            return Err(corrupt(0, "G0: format 1 column run".into()));
        }
        let entries_format = if want == 0 { hdr.format } else { 0 };
        let valid_entries = want == 0
            && (hdr.format == 0
                || hdr.format == ENTRIES_COMPRESSED_FORMAT
                || (hdr.format == ENTRIES_DELTA_FORMAT && tree.is_key_form()));
        if hdr.format != want && !valid_entries {
            return Err(corrupt(
                0,
                format!("C1: block format {} instead of {want}", hdr.format),
            ));
        }
        if hdr.pad0 != [0; 2] {
            return Err(corrupt(0, "header padding".into()));
        }
        if (want == 0) != (footer.zones_len == 0) {
            return Err(corrupt(
                footer_at,
                format!("C1: zones_len {} for block format {want}", footer.zones_len),
            ));
        }
        let found = hdr.table_id.get();
        if found != table.get() {
            return Err(corrupt(
                0,
                format!("table {found} instead of {}", table.get()),
            ));
        }
        let index_id = hdr.index_id.get();
        if index_id != tree.index_id() {
            return Err(corrupt(
                0,
                format!("index {index_id} instead of {}", tree.index_id()),
            ));
        }
        let hdr_crc_bytes = hdr.header_crc.get().to_le_bytes();
        if hdr_crc_bytes != super::format::run_header_crc(&header[..28]) {
            return Err(corrupt(0, "header CRC".into()));
        }
        let f = footer;
        let layout_ok = f.index_offset >= RUN_HEADER_LEN as u64
            && f.index_offset.checked_add(u64::from(f.index_len)) == Some(f.filter_offset)
            && f.filter_offset.checked_add(u64::from(f.filter_len)) == Some(f.props_offset)
            && f.props_offset
                .checked_add(u64::from(f.props_len))
                .and_then(|e| e.checked_add(u64::from(f.zones_len)))
                == Some(footer_at);
        if !layout_ok {
            return Err(corrupt(footer_at, "meta region layout".into()));
        }
        let meta_len = usize::try_from(footer_at - f.index_offset)
            .map_err(|_| corrupt(f.index_offset, "meta region too long".into()))?;
        let meta_bytes = file.read_at(f.index_offset, meta_len)?;
        if meta_bytes.len() != meta_len {
            return Err(corrupt(f.index_offset, "meta region truncated".into()));
        }
        if crate::sum::crc32c(&meta_bytes) != f.meta_crc {
            return Err(corrupt(f.index_offset, "meta CRC".into()));
        }
        let (index_bytes, rest) = meta_bytes.split_at(f.index_len as usize);
        let (filter_bytes, rest) = rest.split_at(f.filter_len as usize);
        let (props_bytes, zone_bytes) = rest.split_at(f.props_len as usize);
        let index_crc = crate::sum::crc32c(index_bytes);
        let filter_crc = crate::sum::crc32c(filter_bytes);
        let dir_crc = crate::sum::crc32c(zone_bytes);
        let min_block_len = if entries_format != 0 {
            TRAILER_LEN + 2
        } else {
            TRAILER_LEN + 13
        };
        let index = Index::decode(index_bytes, f.block_count, f.index_offset, min_block_len)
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
        for b in 0..index.count {
            let e = index.entry(b);
            if e.last_ts < props.min_ts || e.last_ts > props.max_ts {
                return Err(corrupt(
                    f.index_offset,
                    format!(
                        "index block {b} last_ts {} outside properties [{}, {}]",
                        e.last_ts.get(),
                        props.min_ts.get(),
                        props.max_ts.get()
                    ),
                ));
            }
        }
        // Tie the skipping properties to the data: every block holds 1 to `MAX_BLOCK_ENTRIES`
        // entries, and the filter has at least a bit per distinct key (else a lookup's
        // "certainly not" could hide keys). `min_key` is checked against block 0 when it is read;
        // the entry count against the blocks by a full scan in debug builds (`RunCursor`).
        let blocks = index.count as u64;
        let is_column_format = want == 2;
        if props.entries < blocks
            || (!is_column_format && props.entries > blocks * MAX_BLOCK_ENTRIES as u64)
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
        let dir = if let (BlockFormat::Columns(specs), Tree::Rows) = (format, tree) {
            // C13: a run's slots are a prefix of the format's (slots only append).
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
            Some(Arc::new(decode_group_dir(
                &name,
                f.index_offset,
                dir_at,
                zone_bytes,
                run_specs,
                &props,
                &index,
            )?))
        } else {
            None
        };
        let grouped = dir.as_ref().is_some_and(|d| !d.is_empty());
        let data_bytes = if index.count == 0 {
            0
        } else {
            let last_entry = index.entry(index.count - 1);
            last_entry.offset + u64::from(last_entry.len) - index.entry(0).offset
        };
        let schema_columns = props.schema_columns as usize;
        let parallel_reads = file.supports_parallel_reads();
        let batch_reads = file.supports_batch_reads();
        let meta = RunMetaLoc {
            index_offset: f.index_offset,
            index_len: f.index_len,
            index_crc,
            block_count: index.count,
            data_bytes,
            filter_offset: f.filter_offset,
            filter_len: f.filter_len,
            filter_crc,
            dir_offset: dir_at,
            dir_len: f.zones_len,
            dir_crc,
            grouped,
        };
        Ok(Self {
            file: RunFile::Own(Arc::from(file)),
            name,
            run: run.clone(),
            tree,
            table,
            props,
            meta,
            pinned: Some(PinnedMeta {
                index: Arc::new(index),
                filter: Arc::new(filter),
                dir,
            }),
            retire: None,
            cache: None,
            // A column run's own slots: the first `schema_columns` of the format.
            format: match (format, tree) {
                (BlockFormat::Columns(specs), Tree::Rows) => {
                    BlockFormat::Columns(specs[..schema_columns].into())
                }
                _ => format.clone(),
            },
            entries_format,
            parallel_reads,
            batch_reads,
            blobs: None,
        })
    }

    /// Loads this run's block index from pinned metadata, [`BlockCache`], or disk (verifying
    /// length and per-section CRC32C on miss). Inserts into the cache iff `fill_cache` is true.
    pub(super) fn load_index_as(&self, fill_cache: bool) -> Result<Arc<Index>> {
        if let Some(p) = &self.pinned {
            return Ok(Arc::clone(&p.index));
        }
        if let Some(cache) = &self.cache {
            let hit = if fill_cache {
                cache.get_meta::<Index>(self.id(), self.meta.index_offset, META_PART_INDEX)
            } else {
                cache.peek_meta::<Index>(self.id(), self.meta.index_offset, META_PART_INDEX)
            };
            if let Some(index) = hit {
                return Ok(index);
            }
        }
        let len = self.meta.index_len as usize;
        let bytes = self.file_read_at(self.meta.index_offset, len)?;
        if bytes.len() != len {
            return Err(self.corrupt_at(self.meta.index_offset, "index truncated"));
        }
        if crate::sum::crc32c(&bytes) != self.meta.index_crc {
            return Err(self.corrupt_at(self.meta.index_offset, "index CRC"));
        }
        let min_block_len = if self.entries_format != 0 {
            TRAILER_LEN + 2
        } else {
            TRAILER_LEN + 13
        };
        let block_count = u32::try_from(self.meta.block_count).expect("block count fits u32");
        let index = Arc::new(
            Index::decode(&bytes, block_count, self.meta.index_offset, min_block_len)
                .map_err(|r| self.corrupt_at(self.meta.index_offset, format!("index: {r}")))?,
        );
        if fill_cache && let Some(cache) = &self.cache {
            cache.insert_meta(
                self.id(),
                self.meta.index_offset,
                META_PART_INDEX,
                Arc::clone(&index),
                index.heap_bytes(),
            );
        }
        Ok(index)
    }

    /// Loads this run's block index through [`BlockCache`] (inserting on miss).
    pub(super) fn load_index(&self) -> Result<Arc<Index>> {
        self.load_index_as(true)
    }

    /// Peeks this run's block index from pinned metadata or [`BlockCache`] without performing
    /// disk I/O (used on error paths such as [`Self::corrupt_block`] and best-effort hints).
    pub(super) fn peek_index(&self) -> Option<Arc<Index>> {
        if let Some(p) = &self.pinned {
            return Some(Arc::clone(&p.index));
        }
        self.cache
            .as_ref()?
            .peek_meta::<Index>(self.id(), self.meta.index_offset, META_PART_INDEX)
    }

    /// Peeks this run's group directory from pinned metadata or [`BlockCache`] without
    /// performing disk I/O (used by best-effort read-ahead hints).
    pub(crate) fn peek_dir(&self) -> Option<Arc<GroupDir>> {
        if !self.meta.grouped {
            return Some(GroupDir::empty());
        }
        if let Some(p) = &self.pinned {
            return Some(p.dir.clone().unwrap_or_else(GroupDir::empty));
        }
        self.cache
            .as_ref()?
            .peek_meta::<GroupDir>(self.id(), self.meta.dir_offset, META_PART_DIR)
    }

    /// Loads this run's Bloom filter from pinned metadata, [`BlockCache`], or disk (verifying
    /// length and per-section CRC32C on miss). Inserts into the cache iff `fill_cache` is true.
    pub(super) fn load_filter_as(&self, fill_cache: bool) -> Result<Arc<BloomFilter>> {
        if let Some(p) = &self.pinned {
            return Ok(Arc::clone(&p.filter));
        }
        if let Some(cache) = &self.cache {
            let hit = if fill_cache {
                cache.get_meta::<BloomFilter>(self.id(), self.meta.filter_offset, META_PART_FILTER)
            } else {
                cache.peek_meta::<BloomFilter>(self.id(), self.meta.filter_offset, META_PART_FILTER)
            };
            if let Some(filter) = hit {
                return Ok(filter);
            }
        }
        let len = self.meta.filter_len as usize;
        let bytes = self.file_read_at(self.meta.filter_offset, len)?;
        if bytes.len() != len {
            return Err(self.corrupt_at(self.meta.filter_offset, "filter truncated"));
        }
        if crate::sum::crc32c(&bytes) != self.meta.filter_crc {
            return Err(self.corrupt_at(self.meta.filter_offset, "filter CRC"));
        }
        let filter = Arc::new(
            BloomFilter::decode(&bytes)
                .map_err(|r| self.corrupt_at(self.meta.filter_offset, format!("filter: {r}")))?,
        );
        if fill_cache && let Some(cache) = &self.cache {
            cache.insert_meta(
                self.id(),
                self.meta.filter_offset,
                META_PART_FILTER,
                Arc::clone(&filter),
                filter.heap_bytes().max(1) as u64,
            );
        }
        Ok(filter)
    }

    /// Loads this run's format-2 group directory from pinned metadata, [`BlockCache`], or disk
    /// (verifying length and per-section CRC32C on miss). Returns [`GroupDir::empty`] with zero
    /// I/O for non-grouped runs.
    pub(crate) fn load_dir_as(&self, fill_cache: bool) -> Result<Arc<GroupDir>> {
        self.load_dir_with_index(fill_cache, None)
    }

    /// Like [`Self::load_dir_as`], reusing a caller-held [`Index`] on cache miss instead of
    /// re-reading the index from disk.
    pub(super) fn load_dir_with_index(
        &self,
        fill_cache: bool,
        index: Option<&Index>,
    ) -> Result<Arc<GroupDir>> {
        if !self.meta.grouped {
            return Ok(GroupDir::empty());
        }
        if let Some(p) = &self.pinned {
            return Ok(p.dir.clone().unwrap_or_else(GroupDir::empty));
        }
        if let Some(cache) = &self.cache {
            let hit = if fill_cache {
                cache.get_meta::<GroupDir>(self.id(), self.meta.dir_offset, META_PART_DIR)
            } else {
                cache.peek_meta::<GroupDir>(self.id(), self.meta.dir_offset, META_PART_DIR)
            };
            if let Some(dir) = hit {
                return Ok(dir);
            }
        }
        let owned_index;
        let idx = match index {
            Some(i) => i,
            None => {
                owned_index = self.load_index_as(fill_cache)?;
                &owned_index
            }
        };
        let len = self.meta.dir_len as usize;
        let bytes = self.file_read_at(self.meta.dir_offset, len)?;
        if bytes.len() != len {
            return Err(self.corrupt_at(self.meta.dir_offset, "directory truncated"));
        }
        if crate::sum::crc32c(&bytes) != self.meta.dir_crc {
            return Err(self.corrupt_at(self.meta.dir_offset, "directory CRC"));
        }
        let BlockFormat::Columns(specs) = &self.format else {
            return Err(self.corrupt_at(self.meta.dir_offset, "directory on non-column run"));
        };
        let dir = Arc::new(decode_group_dir(
            &self.name,
            self.meta.index_offset,
            self.meta.dir_offset,
            &bytes,
            specs,
            &self.props,
            idx,
        )?);
        if fill_cache && let Some(cache) = &self.cache {
            cache.insert_meta(
                self.id(),
                self.meta.dir_offset,
                META_PART_DIR,
                Arc::clone(&dir),
                dir.charge_bytes,
            );
        }
        Ok(dir)
    }

    pub(super) fn corrupt_at(&self, offset: u64, reason: impl std::fmt::Display) -> Error {
        Error::StorageCorrupted {
            file: self.name.clone(),
            offset,
            reason: reason.to_string(),
        }
    }

    pub(super) fn decode_err_at(&self, offset: u64, err: rizzdb_core::DecodeError) -> Error {
        err.into_error(|reason| self.corrupt_at(offset, reason))
    }

    /// If group `g` belongs to a multi-group cluster (ADR-0034, column-by-column layout),
    /// returns that cluster's group index range `first..end`.
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the group directory must be reloaded and fails verification.
    pub fn cluster_bounds(&self, g: usize) -> Result<Option<std::ops::Range<usize>>> {
        if !self.meta.grouped {
            return Ok(None);
        }
        Ok(self.load_dir_as(true)?.cluster_bounds(g))
    }

    /// Reads data blocks and run metadata (block index, Bloom filter, group directory) through
    /// `cache` (ADR-0014), dropping pinned metadata from this handle so resident memory stays
    /// O(1) per run, and evicts all of the run's entries from `cache` when the handle drops.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<BlockCache>) -> Self {
        self.cache = Some(cache);
        self.pinned = None;
        self
    }

    /// Reads the run's file through `files` (ADR-0043), the environment's bounded cache of open
    /// run files, which takes the file this open checked (and may close it, and reopen it by
    /// name on a later read).
    #[must_use]
    pub fn with_files(mut self, files: Arc<RunFiles>) -> Self {
        self.blobs = Some(files.blob_reader());
        if let RunFile::Own(file) =
            std::mem::replace(&mut self.file, RunFile::Shared(files.clone()))
        {
            files.insert(self.id(), file);
        }
        self
    }

    /// Attaches an explicit [`rizzdb_core::BlobReader`] for resolving out-of-row values in
    /// standalone handles without [`RunHandle::with_files`] (`ADR-0089`).
    #[must_use]
    pub fn with_blobs(mut self, blobs: Arc<dyn rizzdb_core::BlobReader>) -> Self {
        self.blobs = Some(blobs);
        self
    }

    /// Returns the attached out-of-row [`rizzdb_core::BlobReader`], if any.
    #[must_use]
    pub fn blob_reader(&self) -> Option<&Arc<dyn rizzdb_core::BlobReader>> {
        self.blobs.as_ref()
    }

    /// Sorted, deduplicated `.blb` file ids referenced by this run (`ADR-0089`).
    #[must_use]
    pub fn blob_ids(&self) -> &[u64] {
        &self.props.blob_ids
    }

    /// Whether this run's VFS handle executes [`rizzdb_log::VfsReadFile::read_many`] concurrently.
    pub(crate) fn supports_parallel_reads(&self) -> bool {
        self.parallel_reads
    }

    /// Whether this run's VFS handle provides native or simulated batch reads (`ADR-0123`).
    pub(crate) fn supports_batch_reads(&self) -> bool {
        self.batch_reads
    }

    /// Returns a shared read handle for this run's file (reopening through [`RunFiles`] if needed).
    pub(super) fn read_file(&self) -> Result<Arc<dyn rizzdb_log::VfsReadFile>> {
        match &self.file {
            RunFile::Own(f) => Ok(Arc::clone(f)),
            RunFile::Shared(files) => files.get(self.id(), self.run.file.len),
        }
    }

    /// Reads `len` bytes at `offset` of the run's file ([`rizzdb_log::VfsReadFile::read_at`]).
    pub(super) fn file_read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, 1);
        profile::count(Counter::FileReadBytes, len as u64);
        match &self.file {
            RunFile::Own(f) => f.read_at(offset, len),
            RunFile::Shared(files) => files
                .get(self.id(), self.run.file.len)?
                .read_at(offset, len),
        }
    }

    /// Reserves a peak fallback buffer guard when any request in `reqs` cannot fit into the
    /// claimed `WorkSlab`s (either `len > max_slab` or no slab could be claimed), ensuring
    /// `ADR-0113` budget enforcement even on the sequential `read_at` fallback path.
    fn reserve_batch_fallback_guard(
        mem: Option<&Arc<rizzdb_core::MemoryManager>>,
        reqs: &[(&dyn rizzdb_log::VfsReadFile, u64, usize)],
        max_slab: usize,
    ) -> Result<Option<rizzdb_core::MemoryGuard>> {
        let Some(mem) = mem else {
            return Ok(None);
        };
        let fallback_peak = reqs
            .iter()
            .map(|&(_, _, len)| len)
            .filter(|&len| len > max_slab)
            .max()
            .unwrap_or(0);
        if fallback_peak == 0 {
            return Ok(None);
        }
        let class = if mem.share(rizzdb_core::MemoryClass::Cache) > 0 {
            rizzdb_core::MemoryClass::Cache
        } else {
            rizzdb_core::MemoryClass::Query
        };
        Ok(Some(mem.reserve_hard(class, fallback_peak as u64)?))
    }

    /// Dispatches `(file, offset, len)` batch reads through closure-scoped `IoBatch` over up to 4
    /// pre-reserved `WorkSlab`s (`ADR-0123`), avoiding heap allocations when `<= 64` requests fit
    /// in a single slab and metering any fallback `read_at` span through `MemoryManager`.
    fn dispatch_batch_with_slabs<F>(
        mem: Option<&Arc<rizzdb_core::MemoryManager>>,
        reqs: &[(&dyn rizzdb_log::VfsReadFile, u64, usize)],
        on_complete: F,
    ) -> Result<()>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        const MAX_BATCH_WORK_SLABS: usize = 4;
        let arb = mem.map(|m| m.arbitrator());
        let want = match arb {
            Some(a) => {
                let slab_len = a.slab_bytes().max(1);
                let eligible_bytes = reqs
                    .iter()
                    .map(|&(_, _, len)| len)
                    .filter(|&len| len <= slab_len)
                    .fold(0usize, usize::saturating_add);
                if eligible_bytes == 0 {
                    0
                } else {
                    eligible_bytes
                        .div_ceil(slab_len)
                        .clamp(1, MAX_BATCH_WORK_SLABS)
                }
            }
            None => 0,
        };
        if want == 0 {
            let _fallback_guard = Self::reserve_batch_fallback_guard(mem, reqs, 0)?;
            let _ = rizzdb_log::read_batch_into_slabs(reqs, &mut [], on_complete)?;
            return Ok(());
        }
        let arb = arb.expect("want > 0 implies arbitrator");
        if want == 1 {
            if let Ok(mut single) = arb.try_claim_work_slab() {
                let _fallback_guard = Self::reserve_batch_fallback_guard(mem, reqs, single.len())?;
                let _ = rizzdb_log::read_batch_into_slabs(
                    reqs,
                    std::slice::from_mut(&mut single),
                    on_complete,
                )?;
                return Ok(());
            }
            let _fallback_guard = Self::reserve_batch_fallback_guard(mem, reqs, 0)?;
            let _ = rizzdb_log::read_batch_into_slabs(reqs, &mut [], on_complete)?;
            return Ok(());
        }
        let mut slabs = Vec::with_capacity(want.min(MAX_BATCH_WORK_SLABS));
        for _ in 0..want {
            match arb.try_claim_work_slab() {
                Ok(slab) => slabs.push(slab),
                Err(_) => break,
            }
        }
        let max_slab = slabs
            .iter()
            .map(rizzdb_core::WorkSlab::len)
            .max()
            .unwrap_or(0);
        let _fallback_guard = Self::reserve_batch_fallback_guard(mem, reqs, max_slab)?;
        let _ = rizzdb_log::read_batch_into_slabs(reqs, &mut slabs, on_complete)?;
        Ok(())
    }

    /// Reads every `(offset, len)` range of the run's file through closure-scoped `IoBatch` over
    /// pre-reserved `WorkSlab`s (`ADR-0123`), delivering slices out of order to `on_complete`
    /// without per-read `Vec<u8>` allocations.
    pub(super) fn file_read_many_with<F>(
        &self,
        ranges: &[(u64, usize)],
        on_complete: F,
    ) -> Result<()>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        const STACK_REQ_CAP: usize = 64;
        if ranges.is_empty() {
            return Ok(());
        }
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, ranges.len() as u64);
        let total_bytes: usize = ranges
            .iter()
            .map(|&(_, len)| len)
            .fold(0usize, usize::saturating_add);
        profile::count(Counter::FileReadBytes, total_bytes as u64);

        let file = self.read_file()?;
        let file_ref: &dyn rizzdb_log::VfsReadFile = &*file;
        let mem = self.cache.as_ref().map(|c| c.memory());
        if ranges.len() <= STACK_REQ_CAP {
            let mut stack_reqs = [(file_ref, 0u64, 0usize); STACK_REQ_CAP];
            for (dst, &(off, len)) in stack_reqs.iter_mut().zip(ranges.iter()) {
                *dst = (file_ref, off, len);
            }
            Self::dispatch_batch_with_slabs(mem, &stack_reqs[..ranges.len()], on_complete)
        } else {
            let mut req_buf: Vec<(&dyn rizzdb_log::VfsReadFile, u64, usize)> =
                Vec::with_capacity(ranges.len());
            for &(off, len) in ranges {
                req_buf.push((file_ref, off, len));
            }
            Self::dispatch_batch_with_slabs(mem, &req_buf, on_complete)
        }
    }

    /// Reads every `(file, offset, len)` span across one or more run files through closure-scoped
    /// `IoBatch` over pre-reserved `WorkSlab`s (`ADR-0123`), delivering slices out of order to
    /// `on_complete` without per-read `Vec<u8>` allocations.
    pub(super) fn file_read_many_files_with<F>(
        mem: Option<&Arc<rizzdb_core::MemoryManager>>,
        requests: &[(Arc<dyn rizzdb_log::VfsReadFile>, u64, usize)],
        on_complete: F,
    ) -> Result<()>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        const STACK_REQ_CAP: usize = 64;
        if requests.is_empty() {
            return Ok(());
        }
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, requests.len() as u64);
        let total_bytes: usize = requests
            .iter()
            .map(|&(_, _, len)| len)
            .fold(0usize, usize::saturating_add);
        profile::count(Counter::FileReadBytes, total_bytes as u64);

        if requests.len() <= STACK_REQ_CAP {
            let first_ref: &dyn rizzdb_log::VfsReadFile = &*requests[0].0;
            let mut stack_reqs = [(first_ref, 0u64, 0usize); STACK_REQ_CAP];
            for (dst, (file, off, len)) in stack_reqs.iter_mut().zip(requests.iter()) {
                *dst = (&**file, *off, *len);
            }
            Self::dispatch_batch_with_slabs(mem, &stack_reqs[..requests.len()], on_complete)
        } else {
            let mut req_buf: Vec<(&dyn rizzdb_log::VfsReadFile, u64, usize)> =
                Vec::with_capacity(requests.len());
            for (file, off, len) in requests {
                req_buf.push((&**file, *off, *len));
            }
            Self::dispatch_batch_with_slabs(mem, &req_buf, on_complete)
        }
    }

    /// A read-ahead hint for `len` bytes at `offset` of the run's file
    /// ([`rizzdb_log::VfsReadFile::will_need`]); a file that cannot be opened is skipped.
    pub(super) fn file_will_need(&self, offset: u64, len: u64) {
        match &self.file {
            RunFile::Own(f) => f.will_need(offset, len),
            RunFile::Shared(files) => {
                if let Ok(f) = files.get(self.id(), self.run.file.len) {
                    f.will_need(offset, len);
                }
            }
        }
    }

    /// Reads into `buf` at `offset` of the run's file ([`rizzdb_log::VfsReadFile::read_into`]).
    pub(super) fn file_read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, 1);
        profile::count(Counter::FileReadBytes, buf.len() as u64);
        match &self.file {
            RunFile::Own(f) => f.read_into(offset, buf),
            RunFile::Shared(files) => files
                .get(self.id(), self.run.file.len)?
                .read_into(offset, buf),
        }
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

    /// Estimates how many entries of this run have a key in `[lower, upper]`, from its key
    /// bounds and (for partial overlap) its block index: the blocks whose key ranges meet the
    /// bounds times the run's mean entries per block. Over by at most a block at each end;
    /// versions and tombstones count as entries.
    pub fn estimate_entries(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> u64 {
        use std::ops::Bound;
        let n = self.meta.block_count;
        if n == 0 || self.props.entries == 0 {
            return 0;
        }
        let below_lower = |key: &[u8]| match lower {
            Bound::Included(l) => key < l,
            Bound::Excluded(l) => key <= l,
            Bound::Unbounded => false,
        };
        let above_upper = |key: &[u8]| match upper {
            Bound::Included(u) => key > u,
            Bound::Excluded(u) => key >= u,
            Bound::Unbounded => false,
        };
        if below_lower(&self.props.max_key) || above_upper(&self.props.min_key) {
            return 0;
        }
        if !below_lower(&self.props.min_key) && !above_upper(&self.props.max_key) {
            return self.props.entries;
        }
        let Ok(index) = self.load_index() else {
            return self.props.entries;
        };
        // Block `b` holds the keys after block `b - 1`'s last key, up to its own last key.
        let last = |b: usize| index.entry(b).last_key;
        let first_block = partition(n, |b| below_lower(last(b)));
        let end_block = partition(n, |b| !above_upper(last(b)));
        let blocks = (end_block.min(n - 1) + 1).saturating_sub(first_block) as u64;
        blocks.saturating_mul(self.props.entries).div_ceil(n as u64)
    }

    /// Loads this run's Bloom filter (from pinned metadata, [`BlockCache`], or disk).
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the filter must be reloaded and fails verification.
    pub fn filter(&self) -> Result<Arc<BloomFilter>> {
        self.load_filter_as(true)
    }

    /// Data blocks (O(1), no I/O).
    pub fn block_count(&self) -> usize {
        self.meta.block_count
    }

    /// The stored bytes of the run's data blocks (O(1), no I/O).
    pub fn data_bytes(&self) -> u64 {
        self.meta.data_bytes
    }

    /// Pinned run metadata in bytes (`LsmStats::metadata_bytes`). When attached to a
    /// [`BlockCache`], only the handle's constant-size descriptors and [`RunProps`] are pinned
    /// (O(1) per run); standalone cache-less handles include their pinned index, filter, and
    /// group directory.
    pub fn metadata_bytes(&self) -> usize {
        let base = std::mem::size_of::<Self>() + self.name.capacity() + self.props.heap_bytes();
        match &self.pinned {
            Some(p) => {
                base + p.index.bytes.len()
                    + p.filter.heap_bytes()
                    + p.dir.as_ref().map_or(0, |d| d.charge_bytes as usize)
            }
            None => base,
        }
    }

    /// The data block format.
    pub fn format(&self) -> &BlockFormat {
        &self.format
    }

    /// The zone maps of group `i` (column runs; one per zoned slot, Json excluded).
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the group directory must be reloaded and fails verification.
    pub fn zones(&self, i: usize) -> Result<Option<Vec<Zone>>> {
        if !self.meta.grouped {
            return Ok(None);
        }
        Ok(self.load_dir_as(true)?.zones(i).map(<[_]>::to_vec))
    }

    /// Loads the group directory (format 2 only; empty otherwise).
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the group directory must be reloaded and fails verification.
    pub fn groups(&self) -> Result<Arc<GroupDir>> {
        self.load_dir_as(true)
    }

    /// Whether the run is of row groups (format 2: a column-primary row tree; O(1), no I/O).
    #[must_use]
    pub fn is_grouped(&self) -> bool {
        self.meta.grouped
    }

    /// Number of row groups in this run (`0` for entries-format runs; O(1), no I/O).
    #[must_use]
    pub fn group_count(&self) -> usize {
        if self.meta.grouped {
            self.meta.block_count
        } else {
            0
        }
    }

    /// Counts `n` values decoded from this run's chunks in `CacheStats::column_values_decoded`
    /// (for the batched gather of `multi_point_read_columns`).
    pub(crate) fn count_column_values(&self, n: u64) {
        if let Some(cache) = &self.cache {
            cache.count_column_values(n);
        }
    }

    /// Whether the run is of row groups (format 2: a column-primary row tree).
    pub(crate) fn grouped(&self) -> bool {
        self.meta.grouped
    }
}

/// Decodes and validates a format-2 run's group directory and multi-group cluster map.
fn decode_group_dir(
    name: &str,
    index_offset: u64,
    dir_at: u64,
    zone_bytes: &[u8],
    run_specs: &[ColumnSpec],
    props: &RunProps,
    index: &Index,
) -> Result<GroupDir> {
    let corrupt = |offset: u64, reason: String| Error::StorageCorrupted {
        file: name.to_owned(),
        offset,
        reason,
    };
    let cap = index.count.min(1 << 16);
    let mut last_seqs = Vec::with_capacity(cap);
    let mut lens = Vec::with_capacity(cap);
    for g in 0..index.count {
        let e = index.entry(g);
        let seq = row_sequence(e.last_key).ok_or_else(|| {
            corrupt(
                index_offset,
                format!("G2: group {g}: a row key of {} bytes", e.last_key.len()),
            )
        })?;
        last_seqs.push(seq);
        lens.push(e.len);
    }
    // G2 and the open checks: Σ entries and the distinct sum rule.
    let groups = decode_directory(
        zone_bytes,
        run_specs,
        &last_seqs,
        &lens,
        props.entries,
        props.distinct_keys,
    )
    .map_err(|r| corrupt(dir_at, r.to_string()))?;
    for (g, m) in groups.iter().enumerate() {
        if m.min_ts < props.min_ts || m.max_ts > props.max_ts {
            return Err(corrupt(
                dir_at,
                format!(
                    "group {g}: G4: timestamps [{}, {}] outside properties [{}, {}]",
                    m.min_ts.get(),
                    m.max_ts.get(),
                    props.min_ts.get(),
                    props.max_ts.get()
                ),
            ));
        }
    }
    let clusters = Clusters::of(&groups, |g| index.entry(g).offset);
    let charge_bytes = GroupDir::compute_charge(&groups, clusters.as_ref(), zone_bytes.len());
    Ok(GroupDir {
        groups: groups.into_boxed_slice(),
        clusters,
        charge_bytes,
    })
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(cache) = &self.cache {
            cache.evict_all_of_file(self.id());
        }
        if let RunFile::Shared(files) = &self.file {
            files.forget(self.id());
        }
        if let Some(retire) = &self.retire {
            retire(self.run.file.id);
        }
    }
}

/// The clusters of a column run that hold several groups (ADR-0034, amendment of 2026-12-04):
/// such a cluster's chunks are written column by column. Pinned with the directory: one
/// offset per chunk index per cluster.
#[derive(Debug)]
pub(super) struct Clusters {
    /// Each cluster's first group, ascending (every cluster of the run, so a group's is found
    /// by a search), and the group after its last.
    bounds: Vec<(u32, u32)>,
    /// Per cluster of several groups, the file offset where each chunk index begins; empty
    /// for a cluster of one group.
    columns: Vec<Box<[u64]>>,
}

impl Clusters {
    /// The clusters of `groups` (a group with `clustered` joins the one before it), `None`
    /// when every group is alone. `offset(g)` is group `g`'s index offset: a cluster begins
    /// where its first group would.
    fn of(groups: &[GroupMeta], offset: impl Fn(usize) -> u64) -> Option<Self> {
        if !groups.iter().any(|m| m.clustered) {
            return None;
        }
        let mut out = Self {
            bounds: Vec::new(),
            columns: Vec::new(),
        };
        let mut first = 0;
        for end in 1..=groups.len() {
            if end < groups.len() && groups[end].clustered {
                continue;
            }
            let members = &groups[first..end];
            let mut columns = Vec::new();
            if members.len() > 1 {
                let chunks = members
                    .iter()
                    .map(|m| m.chunk_lens.len())
                    .max()
                    .unwrap_or(0);
                let mut at = offset(first);
                for c in 0..chunks {
                    columns.push(at);
                    at += members
                        .iter()
                        .map(|m| m.chunk_lens.get(c).map_or(0, |l| u64::from(*l)))
                        .sum::<u64>();
                }
            }
            out.bounds.push((
                u32::try_from(first).expect("groups fit a u32"),
                u32::try_from(end).expect("groups fit a u32"),
            ));
            out.columns.push(columns.into());
            first = end;
        }
        Some(out)
    }

    /// Group `g`'s cluster when it holds several groups: its first group and where each chunk
    /// index begins in the file.
    fn of_group(&self, g: usize) -> Option<(usize, &[u64])> {
        let k = self.bounds.partition_point(|b| b.1 as usize <= g);
        let (first, _) = *self.bounds.get(k)?;
        let columns = &self.columns[k];
        (!columns.is_empty()).then_some((first as usize, &**columns))
    }

    /// Group `g`'s multi-group cluster range `first..end` (`None` for single-group clusters).
    fn group_cluster(&self, g: usize) -> Option<std::ops::Range<usize>> {
        let k = self.bounds.partition_point(|b| b.1 as usize <= g);
        let (first, end) = *self.bounds.get(k)?;
        (!self.columns[k].is_empty()).then_some(first as usize..end as usize)
    }

    /// The bytes pinned.
    fn bytes(&self) -> usize {
        self.bounds.len() * 8 + self.columns.iter().map(|c| 24 + c.len() * 8).sum::<usize>()
    }
}

/// The first `i` in `0..n` with `!pred(i)`, for a `pred` true on a prefix.
fn partition(n: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}
