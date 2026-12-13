//! The open run: the index, opening and checking a file, its properties, and retire on
//! drop.

use std::cmp::Ordering;
use std::sync::Arc;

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
use crate::colblock::{BlockFormat, Zone};
use crate::files::RunFiles;
use crate::group::{ChunkId, GroupMeta, decode_directory};
use crate::key::{entry_cmp, row_sequence};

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
    /// Parses entry `i` (bounds and framing were checked at open).
    pub(super) fn entry(&self, i: usize) -> IndexEntry<'_> {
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
    fn decode(
        bytes: &[u8],
        block_count: u32,
        data_end: u64,
        min_block_len: usize,
    ) -> std::result::Result<Self, String> {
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
            if (e.len as usize) < min_block_len {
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
            .field("blocks", &self.index.count)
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
    /// run's zone block is read and checked (C11 layout, C12) and pinned.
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
        // G0: a legacy format-1 column run is refused by name.
        if header[17] == 1 && want == 2 {
            return Err(corrupt(0, "G0: format 1 column run".into()));
        }
        let entries_format = if want == 0 { header[17] } else { 0 };
        let valid_entries = want == 0
            && (header[17] == 0
                || header[17] == ENTRIES_COMPRESSED_FORMAT
                || (header[17] == ENTRIES_DELTA_FORMAT && tree.is_key_form()));
        if header[17] != want && !valid_entries {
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
        if header[17] == ENTRIES_DELTA_FORMAT {
            if header[28..32] != super::format::format4_header_crc(&header[..28]) {
                return Err(corrupt(0, "header CRC".into()));
            }
        } else if header[28..32] != [0; 4] {
            return Err(corrupt(0, "header padding".into()));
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
        let meta = file.read_at(f.index_offset, meta_len)?;
        if meta.len() != meta_len {
            return Err(corrupt(f.index_offset, "meta region truncated".into()));
        }
        if crate::sum::crc32c(&meta) != f.meta_crc {
            return Err(corrupt(f.index_offset, "meta CRC".into()));
        }
        let (index_bytes, rest) = meta.split_at(f.index_len as usize);
        let (filter_bytes, rest) = rest.split_at(f.filter_len as usize);
        let (props_bytes, zone_bytes) = rest.split_at(f.props_len as usize);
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
            // G2 and the open checks: Σ entries and the distinct sum rule.
            groups = decode_directory(
                zone_bytes,
                run_specs,
                &last_seqs,
                &lens,
                props.entries,
                props.distinct_keys,
            )
            .map_err(|r| corrupt(dir_at, r))?;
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
        }
        let schema_columns = props.schema_columns as usize;
        let clusters = Clusters::of(&groups, |g| index.entry(g).offset);
        let parallel_reads = file.supports_parallel_reads();
        Ok(Self {
            file: RunFile::Own(Arc::from(file)),
            name,
            run: run.clone(),
            tree,
            table,
            index,
            filter,
            props,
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
            clusters,
            groups,
            dir_bytes: zone_bytes.len(),
            parallel_reads,
        })
    }

    /// The file offset of chunk `c` of group `g` (a column run). In a cluster of several
    /// groups (ADR-0034, amendment of 2026-12-04) the chunks lie column by column: after the
    /// cluster's chunks of the columns before `c` and the chunks `c` of its groups before `g`.
    pub(super) fn chunk_at(&self, g: usize, c: ChunkId) -> u64 {
        let i = c.index();
        match self.clusters.as_ref().and_then(|cl| cl.of_group(g)) {
            None => self.index.entry(g).offset + self.groups[g].chunk_range(c).start as u64,
            Some((first, columns)) => {
                let Some(&col_start) = columns.get(i) else {
                    return self.index.entry(g).offset + self.groups[g].encoded_len() as u64;
                };
                let before: u64 = self.groups[first..g]
                    .iter()
                    .map(|m| m.chunk_lens.get(i).map_or(0, |l| u64::from(*l)))
                    .sum();
                col_start + before
            }
        }
    }

    /// Whether group `g` lies in the file as one range (not in a cluster of several groups).
    pub(super) fn group_is_contiguous(&self, g: usize) -> bool {
        self.clusters
            .as_ref()
            .and_then(|cl| cl.of_group(g))
            .is_none()
    }

    /// If group `g` belongs to a multi-group cluster (ADR-0034, column-by-column layout),
    /// returns that cluster's group index range `first..end`.
    pub fn cluster_bounds(&self, g: usize) -> Option<std::ops::Range<usize>> {
        self.clusters.as_ref().and_then(|cl| cl.group_cluster(g))
    }

    /// Reads data blocks through `cache` (lookup by `(file id, offset)`, insert on a miss) and
    /// evicts the run's blocks from it when the handle drops.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<BlockCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Reads the run's file through `files` (ADR-0043), the environment's bounded cache of open
    /// run files, which takes the file this open checked (and may close it, and reopen it by
    /// name on a later read).
    #[must_use]
    pub fn with_files(mut self, files: Arc<RunFiles>) -> Self {
        if let RunFile::Own(file) =
            std::mem::replace(&mut self.file, RunFile::Shared(files.clone()))
        {
            files.insert(self.id(), file);
        }
        self
    }

    /// Whether this run's VFS handle executes [`rizzdb_log::VfsReadFile::read_many`] concurrently.
    pub(crate) fn supports_parallel_reads(&self) -> bool {
        self.parallel_reads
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

    /// Reads every `(offset, len)` range of the run's file
    /// ([`rizzdb_log::VfsReadFile::read_many`]), recording wall-clock `Phase::FileRead` and
    /// exact read/byte counters on the calling thread.
    pub(super) fn file_read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, ranges.len() as u64);
        let bytes: u64 = ranges.iter().map(|&(_, len)| len as u64).sum();
        profile::count(Counter::FileReadBytes, bytes);
        match &self.file {
            RunFile::Own(f) => f.read_many(ranges),
            RunFile::Shared(files) => files.get(self.id(), self.run.file.len)?.read_many(ranges),
        }
    }

    /// Reads every `(file, offset, len)` span across one or more run files
    /// ([`rizzdb_log::VfsReadFile::read_many_files`]), recording wall-clock `Phase::FileRead` and
    /// exact read/byte counters on the calling thread.
    pub(super) fn file_read_many_files(
        requests: &[(Arc<dyn rizzdb_log::VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        use rizzdb_core::profile::{self, Counter, Phase};
        let _t = profile::timer(Phase::FileRead);
        profile::count(Counter::FileReads, requests.len() as u64);
        let bytes: u64 = requests.iter().map(|&(_, _, len)| len as u64).sum();
        profile::count(Counter::FileReadBytes, bytes);
        requests[0].0.read_many_files(requests)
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

    /// Estimates how many entries of this run have a key in `[lower, upper]`, from its index
    /// alone (no I/O): the blocks whose key ranges meet the bounds times the run's mean entries
    /// per block. Over by at most a block at each end; versions and tombstones count as entries.
    pub fn estimate_entries(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> u64 {
        use std::ops::Bound;
        let n = self.index.count;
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
        // Block `b` holds the keys after block `b - 1`'s last key, up to its own last key.
        let last = |b: usize| self.index.entry(b).last_key;
        let first_block = partition(n, |b| below_lower(last(b)));
        let end_block = partition(n, |b| !above_upper(last(b)));
        let blocks = (end_block.min(n - 1) + 1).saturating_sub(first_block) as u64;
        blocks.saturating_mul(self.props.entries).div_ceil(n as u64)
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
            + self.clusters.as_ref().map_or(0, Clusters::bytes)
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
    /// (for the batched gather of `multi_point_read_columns`).
    pub(crate) fn count_column_values(&self, n: u64) {
        if let Some(cache) = &self.cache {
            cache.count_column_values(n);
        }
    }

    /// Whether the run is of row groups (format 2: a column-primary row tree).
    pub(crate) fn grouped(&self) -> bool {
        !self.groups.is_empty()
    }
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
                // Evict each group's chunks (parts 1 through 3 + slots).
                let keys = self.groups.iter().enumerate().flat_map(|(g, m)| {
                    let offset = index.entry(g).offset;
                    (1..=3 + u32::from(m.slots)).map(move |part| (offset, part))
                });
                cache.evict_file(self.id(), keys);
            }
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
