//! The run file's on-disk vocabulary: constants, trees, origins, values, properties and the
//! footer.

use rizzdb_core::{Row, Timestamp};
use rizzdb_log::codec::{Reader, Writer, get_row, put_row};
use rizzdb_log::files::HEADER_LEN;
#[cfg(doc)]
use rizzdb_log::manifest::RunRef;

/// Length of the run header: the envelope plus `tree`, `format`, padding, `table`, `index`
/// and padding (32 bytes).
pub const RUN_HEADER_LEN: usize = HEADER_LEN + 16;
/// Length of the run footer.
pub const FOOTER_LEN: usize = 64;
/// Magic of the run footer (ADR-0053).
pub const FOOTER_MAGIC: [u8; 4] = *b"RZRF";
/// Format byte of a key-prefix + LZ4 compressed entries run (ADR-0014 amendment).
pub const ENTRIES_COMPRESSED_FORMAT: u8 = 3;
/// Format byte of a delta-encoded (tuple-prefix + zigzag owner/ts delta + LZ4) key/index run
/// (ADR-0014 amendment).
pub const ENTRIES_DELTA_FORMAT: u8 = 4;
/// Non-zero CRC32C stored in bytes 28..32 of a Format-4 run header so single-bit flips between
/// Format-4 (`0b100`) and legacy Format-0 (`0b000`) are always rejected at open.
pub fn format4_header_crc(prefix: &[u8]) -> [u8; 4] {
    let crc = crate::sum::crc32c(prefix);
    (if crc == 0 { 1 } else { crc }).to_le_bytes()
}
/// Entries between full-key restart points inside a compressed entries block.
pub const RESTART_INTERVAL: usize = 16;
/// High bit of the Format-3 block count word marking an LZ4-compressed payload.
pub(super) const BLOCK_LZ4_FLAG: u32 = 1 << 31;
/// Length of a block trailer (`entry_count`, `crc`).
pub const TRAILER_LEN: usize = 8;
/// Most entries in one block (a step bound of flushes and compactions).
pub const MAX_BLOCK_ENTRIES: usize = 1_024;
/// The default target uncompressed size of a data block (16 KiB; compresses to ~3–4 KiB on disk).
pub const DEFAULT_BLOCK_BYTES: usize = 16_384;
/// The default Bloom filter density.
pub const DEFAULT_BLOOM_BITS_PER_KEY: u32 = 10;

/// Compression policy for entries-format (row, key, and ordered-index) run blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockCompression {
    /// Legacy uncompressed Format-0 blocks.
    None,
    /// Key-prefix compressed + LZ4 block compressed Format-3 blocks (default).
    #[default]
    Lz4,
}

/// Which tree of a table a run belongs to. Ordered as a table lists its trees: the row tree
/// first, then the ordered indexes by id (including the primary key index, ADR-0090).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tree {
    /// `RowId.sequence → row image` (tag 1).
    Rows,
    /// Ordered index `id` (ADR-0029, ADR-0090): `tuple ‖ seq → RowId.sequence` (tag 3).
    Index(rizzdb_core::IndexId),
}

impl Tree {
    /// The persisted tag (tag 2 was the retired primary-key tree, ADR-0090).
    pub const fn tag(self) -> u8 {
        match self {
            Tree::Rows => 1,
            Tree::Index(_) => 3,
        }
    }

    /// The persisted index id (0 unless an index tree).
    pub const fn index_id(self) -> u32 {
        match self {
            Tree::Index(i) => i.get(),
            Tree::Rows => 0,
        }
    }

    /// The tree of a persisted tag and index id; `None` for an unknown tag or an index id
    /// on a tree other than an index tree.
    pub const fn from_tag(tag: u8, index: u32) -> Option<Self> {
        match (tag, index) {
            (1, 0) => Some(Tree::Rows),
            (3, i) => Some(Tree::Index(rizzdb_core::IndexId::new(i))),
            _ => None,
        }
    }

    /// The bytes the Bloom filter holds for `key`: the key itself, or for an index tree the
    /// key without its 8-byte `RowId` suffix (the tuple prefix).
    pub fn filter_key(self, key: &[u8]) -> &[u8] {
        match self {
            Tree::Index(_) => &key[..key.len().saturating_sub(8)],
            Tree::Rows => key,
        }
    }

    /// The trees every table has, in list order: the row tree.
    pub const PRIMARY: [Tree; 1] = [Tree::Rows];

    /// The manifest's name of the tree (`LsmEntry::tree`).
    pub const fn kind(self) -> rizzdb_log::manifest::LsmTreeKind {
        match self {
            Tree::Rows => rizzdb_log::manifest::LsmTreeKind::Rows,
            Tree::Index(i) => rizzdb_log::manifest::LsmTreeKind::Index(i),
        }
    }

    /// The tree a manifest tree names.
    pub const fn of_kind(kind: rizzdb_log::manifest::LsmTreeKind) -> Self {
        match kind {
            rizzdb_log::manifest::LsmTreeKind::Rows => Tree::Rows,
            rizzdb_log::manifest::LsmTreeKind::Index(i) => Tree::Index(i),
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
    /// An index backfill's run, temporary or installed (tag 4; ADR-0030 decision 3).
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
    /// The owner `RowId.sequence` of an index entry.
    Owner(u64),
}

/// The encoded value of a row-tree put (`put_row`).
pub fn encode_row_value(row: &Row) -> Vec<u8> {
    let mut w = Writer::with_capacity(rizzdb_log::codec::row_len(row));
    put_row(&mut w, row);
    w.into_bytes()
}

/// The encoded value of an index-tree put.
pub fn encode_owner_value(sequence: u64) -> [u8; 8] {
    sequence.to_le_bytes()
}

/// Decodes a put value of `tree`; the error names the rule.
pub(super) fn decode_value(
    tree: Tree,
    key: &[u8],
    value: &[u8],
) -> std::result::Result<RunValue, String> {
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
        Tree::Index(_) => {
            let raw: [u8; 8] = value
                .try_into()
                .map_err(|_| format!("owner value of {} bytes", value.len()))?;
            let owner = u64::from_le_bytes(raw);
            // ADR-0029 decision 2: the value is the entry's own `RowId` suffix.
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
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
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
    /// Column slots of the `TableDef` the rows were encoded with (ADR-0020).
    pub schema_columns: u32,
    /// What wrote the run.
    pub origin: Origin,
    /// Sorted, deduplicated out-of-row `.blb` file ids referenced by this run (`ADR-0089`).
    /// Omitted on disk when empty.
    pub blob_ids: Vec<u64>,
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
        if !self.blob_ids.is_empty() {
            w.len(self.blob_ids.len());
            for &id in &self.blob_ids {
                w.u64(id);
            }
        }
        out.extend_from_slice(&w.into_bytes());
    }

    /// Decodes a properties block and checks its internal rules; total on any input.
    pub fn decode(bytes: &[u8]) -> std::result::Result<Self, String> {
        let mut r = Reader::new(bytes);
        let entries = r.u64()?;
        let distinct_keys = r.u64()?;
        let tombstones = r.u64()?;
        let shadowed = r.u64()?;
        let max_shadow_ts = Timestamp::new(r.u64()?);
        let min_ts = Timestamp::new(r.u64()?);
        let max_ts = Timestamp::new(r.u64()?);
        let min_key: Box<[u8]> = get_bytes(&mut r)?.into();
        let max_key: Box<[u8]> = get_bytes(&mut r)?.into();
        let data_bytes = r.u64()?;
        let schema_columns = r.u32()?;
        let origin = {
            let tag = r.u8()?;
            Origin::from_tag(tag).ok_or_else(|| format!("origin {tag}"))?
        };
        let mut blob_ids = Vec::new();
        if r.remaining() > 0 {
            let n = r.count(8)?;
            if n == 0 {
                return Err("blob_ids section must be omitted when empty".to_owned());
            }
            blob_ids.reserve(n);
            let mut prev = 0u64;
            for _ in 0..n {
                let id = r.u64()?;
                if id == 0 || id <= prev {
                    return Err(format!("blob_ids not strictly ascending positive at {id}"));
                }
                prev = id;
                blob_ids.push(id);
            }
        }
        r.finish()?;
        let props = RunProps {
            entries,
            distinct_keys,
            tombstones,
            shadowed,
            max_shadow_ts,
            min_ts,
            max_ts,
            min_key,
            max_key,
            data_bytes,
            schema_columns,
            origin,
            blob_ids,
        };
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

    pub(super) fn heap_bytes(&self) -> usize {
        self.min_key.len() + self.max_key.len() + self.blob_ids.len() * 8
    }
}

pub(super) fn put_bytes(w: &mut Writer, bytes: &[u8]) {
    w.len(bytes.len());
    w.raw(bytes);
}

pub(super) fn get_bytes<'a>(r: &mut Reader<'a>) -> std::result::Result<&'a [u8], String> {
    let n = r.count(1)?;
    r.bytes(n)
}

/// Zero-copy, panic-free `.run` header and footer wire layouts (`ADR-0053`).
#[deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]
pub mod wire {
    use std::mem::size_of;

    use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    use super::{FOOTER_LEN, FOOTER_MAGIC, RUN_HEADER_LEN};

    /// Exact 32-byte `.run` file header (including Format-4 `header_crc` at bytes `28..32`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct RunHeaderWire {
        /// 8-byte envelope magic (`RZRUN\0\0\x01`).
        pub magic: [u8; 8],
        /// Persisted file ID.
        pub file_id: LeU64,
        /// Tree tag (`1` = rows, `3` = ordered index).
        pub tree: u8,
        /// Block format byte (`0`, `2`, `3`, `4`).
        pub format: u8,
        /// Reserved zero padding bytes.
        pub pad0: [u8; 2],
        /// Table ID.
        pub table_id: LeU32,
        /// Index ID (`0` for row tree).
        pub index_id: LeU32,
        /// Format-4 CRC32C over bytes `0..28`, or `[0; 4]` for earlier formats.
        pub header_crc: LeU32,
    }
    const _: () = assert!(size_of::<RunHeaderWire>() == RUN_HEADER_LEN);

    /// Exact 64-byte `.run` file footer (`len - 64`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    pub struct RunFooterWire {
        /// Offset of the block index section.
        pub index_offset: LeU64,
        /// Byte length of the block index section.
        pub index_len: LeU32,
        /// Offset of the Bloom filter section.
        pub filter_offset: LeU64,
        /// Byte length of the Bloom filter section.
        pub filter_len: LeU32,
        /// Byte length of the column group directory / zones block (`0` for entries runs).
        pub zones_len: LeU32,
        /// Offset of the run properties section.
        pub props_offset: LeU64,
        /// Byte length of the run properties section.
        pub props_len: LeU32,
        /// CRC32C over the contiguous metadata region `[index | filter | props | zones]`.
        pub meta_crc: LeU32,
        /// Number of data blocks / row groups in the run.
        pub block_count: LeU32,
        /// File ID echoed from the header.
        pub file_id: LeU64,
        /// 4-byte footer magic (`RZRF`).
        pub magic: [u8; 4],
        /// CRC32C over bytes `0..60`.
        pub footer_crc: LeU32,
    }
    const _: () = assert!(size_of::<RunFooterWire>() == FOOTER_LEN);

    /// Zero-copy, panic-free view over a 32-byte `.run` header.
    #[inline]
    pub fn decode_run_header(bytes: &[u8]) -> Result<&RunHeaderWire, &'static str> {
        let (hdr, _) = RunHeaderWire::ref_from_prefix(bytes).map_err(|_| "header truncated")?;
        Ok(hdr)
    }

    /// Zero-copy, panic-free view and CRC verification over a 64-byte `.run` footer.
    #[inline]
    pub fn decode_run_footer(bytes: &[u8]) -> Result<(&RunFooterWire, u32), &'static str> {
        let footer = RunFooterWire::ref_from_bytes(bytes).map_err(|_| "footer truncated")?;
        if footer.magic != FOOTER_MAGIC {
            return Err("footer magic");
        }
        let body = bytes.get(..60).ok_or("footer truncated")?;
        let crc = footer.footer_crc.get();
        if crate::sum::crc32c(body) != crc {
            return Err("footer CRC");
        }
        Ok((footer, crc))
    }
}

/// The footer (64 bytes at `len − 64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Footer {
    pub(super) index_offset: u64,
    pub(super) index_len: u32,
    pub(super) filter_offset: u64,
    pub(super) filter_len: u32,
    pub(super) props_offset: u64,
    pub(super) props_len: u32,
    /// The directory block's length (bytes 24–28; 0 for an entries run).
    pub(super) zones_len: u32,
    pub(super) meta_crc: u32,
    pub(super) block_count: u32,
    pub(super) file_id: u64,
}

impl Footer {
    pub(super) fn encode(&self) -> [u8; FOOTER_LEN] {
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
        let crc = crate::sum::crc32c(&out[..60]);
        out[60..64].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes a footer, returning it with its `footer_crc`.
    pub(super) fn decode(bytes: &[u8]) -> std::result::Result<(Footer, u32), String> {
        let (raw, crc) = wire::decode_run_footer(bytes).map_err(str::to_owned)?;
        let footer = Footer {
            index_offset: raw.index_offset.get(),
            index_len: raw.index_len.get(),
            filter_offset: raw.filter_offset.get(),
            filter_len: raw.filter_len.get(),
            props_offset: raw.props_offset.get(),
            props_len: raw.props_len.get(),
            zones_len: raw.zones_len.get(),
            meta_crc: raw.meta_crc.get(),
            block_count: raw.block_count.get(),
            file_id: raw.file_id.get(),
        };
        Ok((footer, crc))
    }
}

pub(super) fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at.saturating_add(4))
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes)
}

pub(super) fn u64_at(b: &[u8], at: usize) -> u64 {
    b.get(at..at.saturating_add(8))
        .and_then(|s| <[u8; 8]>::try_from(s).ok())
        .map_or(0, u64::from_le_bytes)
}

#[inline]
pub(super) fn put_varint_u64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(super) fn put_varint_u32(v: u32, out: &mut Vec<u8>) {
    put_varint_u64(u64::from(v), out);
}

#[inline]
pub(super) fn get_varint_u64(src: &[u8], pos: &mut usize) -> std::result::Result<u64, String> {
    let mut out = 0u64;
    let mut shift = 0u32;
    loop {
        let Some(&b) = src.get(*pos) else {
            return Err("varint truncated".to_owned());
        };
        *pos += 1;
        if shift == 63 && b > 1 {
            return Err("varint overflow".to_owned());
        }
        out |= u64::from(b & 0x7F) << shift;
        if b < 0x80 {
            return Ok(out);
        }
        shift += 7;
        if shift > 63 {
            return Err("varint overflow".to_owned());
        }
    }
}

#[inline]
pub(super) fn get_varint_u32(src: &[u8], pos: &mut usize) -> std::result::Result<u32, String> {
    let v = get_varint_u64(src, pos)?;
    u32::try_from(v).map_err(|_| "varint u32 overflow".to_owned())
}

#[inline]
pub(super) fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n {
        let aw = u64::from_le_bytes(a[i..i + 8].try_into().expect("8"));
        let bw = u64::from_le_bytes(b[i..i + 8].try_into().expect("8"));
        let diff = aw ^ bw;
        if diff != 0 {
            return i + (diff.trailing_zeros() as usize / 8);
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

#[inline]
pub(super) const fn zigzag_encode_i64(x: i64) -> u64 {
    ((x << 1) ^ (x >> 63)) as u64
}

#[inline]
pub(super) const fn zigzag_decode_u64(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}
