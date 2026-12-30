//! A decoded data block: the unit the block cache owns.

use std::cmp::Ordering;
use std::sync::Arc;

use rizzdb_core::{Column, Physical, Row, Timestamp, Value};
use rizzdb_log::codec::{Reader, skip_row_framing};

use super::{
    BLOCK_LZ4_FLAG, BlockDecodeError, MAX_BLOCK_ENTRIES, RESTART_INTERVAL, RunValue, TRAILER_LEN,
    Tree, count_row_materialized, decode_value, get_bytes, get_varint_u32, get_varint_u64, u32_at,
    u64_at, zigzag_decode_u64,
};
use crate::colblock::ColumnSpec;
use crate::group::{CheckedChunk, CheckedGroup, GroupMeta};
use crate::key::{entry_cmp, row_key};

/// A decoded data block: what the block cache holds (rows decoded to `Row` once).
#[derive(Debug)]
pub struct Block {
    pub(super) values: Values,
    pub(super) encoded_len: usize,
    /// Heap bytes of the block when decoded (the cache's charge at insert), see
    /// [`Block::charge`].
    pub(super) charge: u64,
    /// Heap bytes the lazy values decoded since (a lazy block is charged what it holds, so
    /// its charge grows with each first decode).
    pub(super) grown: std::sync::atomic::AtomicU64,
}

/// One lazily decoded put value of an entries-format block: the decode's result, kept.
type LazyCell = std::sync::OnceLock<std::result::Result<Option<RunValue>, BlockDecodeError>>;

/// The values of a block: validated in place on the kept raw bytes with one offset array per
/// entry (`RawKeys` for key/index trees, `LazyEntries` for row trees), eagerly decoded rows
/// (`Eager`), or materialized row by row from a checked column block or cached chunks.
#[derive(Debug)]
pub(super) enum Values {
    Eager {
        keys: Box<[u8]>,
        ts: Box<[u64]>,
        values: Box<[Option<RunValue>]>,
    },
    /// Ordered-index (`Tree::Index`, including the primary-key index) block kept in its encoded
    /// bytes with one `u32` entry offset per entry. Avoids copying keys, timestamps, and 32-byte
    /// `RunValue` slots on every uncached point read; `cells` is allocated only if a caller
    /// borrows `&RunValue` through [`Block::value`].
    RawKeys {
        raw: Box<[u8]>,
        offsets: Box<[u32]>,
        cells: std::sync::OnceLock<Box<[Option<RunValue>]>>,
    },
    /// Row-tree (`Tree::Rows`) entries block kept in its encoded bytes with one `u32` entry
    /// offset per entry; `cells` is allocated lazily only if [`Block::value`] is called (never
    /// for projected `value_columns` / `append_columns` / `raw_put_bytes` reads).
    LazyEntries {
        raw: Box<[u8]>,
        offsets: Box<[u32]>,
        cells: std::sync::OnceLock<Box<[LazyCell]>>,
        /// Counts the decodes ([`crate::cache::CacheStats::entry_values_decoded`]).
        decoded: Option<Arc<std::sync::atomic::AtomicU64>>,
    },
    Lazy {
        keys: Box<[u8]>,
        ts: Box<[u64]>,
        block: Box<CheckedGroup>,
        cells: Box<[std::sync::OnceLock<Option<RunValue>>]>,
    },
    /// A row group read by a row-read cursor through the chunk cache. Only the row keys are
    /// unpacked (8 bytes an entry, so the cursor's search and `key` work as for any block);
    /// the timestamps, kinds and slots are read in place from the cached checked chunks, and a
    /// row is built by the cursor when it is asked for ([`Block::build_row`]).
    Chunks {
        n: usize,
        keys: Box<[u8]>,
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
                        Physical::Bytes(b) => arc_str_bytes(b.len()),
                        Physical::Array(a) => arc_str_bytes(a.byte_len()),
                        Physical::Null
                        | Physical::Bool(_)
                        | Physical::I16(_)
                        | Physical::I32(_)
                        | Physical::I64(_)
                        | Physical::I128(_)
                        | Physical::Interval(_)
                        | Physical::F32(_)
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
    pub fn decode(bytes: &[u8], tree: Tree) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_owned(bytes.to_vec(), tree)
    }

    /// [`Block::decode_owned`] decoding every row-tree value at once (as key-tree values are),
    /// with every check, and charged in full: what a scan cursor loads, since it reads (almost)
    /// every value of its blocks. Point reads keep the lazy form.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_owned`]; a value's own check (UTF-8, JSON) as well.
    pub fn decode_eager(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_mode(bytes, tree, true)
    }

    /// Decodes a block of `tree` (trailer included), keeping `bytes`: checks the CRC, the
    /// framing, the entry count, the entry order and the row-key lengths. Key-tree values are
    /// validated at once and read in place from `bytes`; a row-tree value's framing is walked
    /// without allocating (type tags and lengths: no UTF-8 check, no JSON parse) and the value
    /// itself is decoded, with every check, on first access ([`Block::value`]). Total on any
    /// input.
    ///
    /// # Errors
    ///
    /// The rule that failed.
    pub fn decode_owned(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_mode(bytes, tree, false)
    }

    /// Decodes a Format-3 (key-prefix + optional LZ4 compressed) block lazily (as
    /// [`Block::decode_owned`]). Total on arbitrary corrupted input.
    ///
    /// # Errors
    ///
    /// The rule that failed (CRC, truncation, LZ4 framing, prefix/varint framing, ordering).
    pub fn decode_v3_owned(
        bytes: Vec<u8>,
        tree: Tree,
    ) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_v3_mode(&bytes, tree, false)
    }

    /// Decodes a Format-3 block directly from a borrowed slice (e.g. a [`rizzdb_core::WorkSlab`]
    /// slice from `IoBatch`; `ADR-0123`) without allocating an intermediate `Vec<u8>`.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_v3_owned`] / [`Block::decode_v3_eager`].
    pub fn decode_v3_slice(
        bytes: &[u8],
        tree: Tree,
        eager: bool,
    ) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_v3_mode(bytes, tree, eager)
    }

    /// Decodes a Format-3 block eagerly (as [`Block::decode_eager`]). Total on arbitrary
    /// corrupted input.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_v3_owned`], plus full row decoding checks.
    pub fn decode_v3_eager(
        bytes: Vec<u8>,
        tree: Tree,
    ) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_v3_mode(&bytes, tree, true)
    }

    /// Decodes a Format-4 (tuple-prefix + zigzag owner/ts delta + optional LZ4) key or ordered
    /// index block. Total on arbitrary corrupted input.
    ///
    /// # Errors
    ///
    /// The rule that failed (CRC, truncation, LZ4 framing, delta/prefix framing, ordering).
    pub fn decode_v4_owned(
        bytes: Vec<u8>,
        tree: Tree,
    ) -> std::result::Result<Self, BlockDecodeError> {
        Self::decode_v4_slice(&bytes, tree)
    }

    /// Decodes a Format-4 key or ordered-index block directly from a borrowed slice (e.g. a
    /// [`rizzdb_core::WorkSlab`] slice from `IoBatch`; `ADR-0123`) without copying `bytes`.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_v4_owned`].
    pub fn decode_v4_slice(
        bytes: &[u8],
        tree: Tree,
    ) -> std::result::Result<Self, BlockDecodeError> {
        if !tree.is_key_form() {
            return Err(BlockDecodeError::Static(
                "format 4 is only valid for key and ordered-index trees",
            ));
        }
        let disk_len = bytes.len();
        let mut lz4_buf = Vec::new();
        let (src, count) = unpack_v3_payload(bytes, &mut lz4_buf)?;
        let mut pos = 0usize;
        let mut prev_prefix: Vec<u8> = Vec::new();
        let mut cur_prefix: Vec<u8> = Vec::new();
        let mut prev_full_key: Vec<u8> = Vec::new();
        let mut cur_full_key: Vec<u8> = Vec::new();
        let mut prev_owner = 0u64;
        let mut prev_ts = 0u64;

        let mut raw = crate::decode_sink::BoundedByteSink::with_capacity_hint(
            src.len().saturating_add(count * 24),
            "expanded block",
        );
        let mut offsets = Vec::with_capacity(count.min(src.len() / 2));
        let is_index = matches!(tree, Tree::Index(_));

        for idx in 0..count {
            let shared = get_varint_u32(src, &mut pos)? as usize;
            let unshared = get_varint_u32(src, &mut pos)? as usize;
            if shared > prev_prefix.len() {
                return Err(BlockDecodeError::SharedPrefixExceedsPrev {
                    shared,
                    prev: prev_prefix.len(),
                });
            }
            let end = pos
                .checked_add(unshared)
                .ok_or(BlockDecodeError::Static("key suffix length overflow"))?;
            let suffix = src
                .get(pos..end)
                .ok_or(BlockDecodeError::Static("key suffix truncated"))?;
            pos = end;
            cur_prefix.clear();
            cur_prefix.extend_from_slice(&prev_prefix[..shared]);
            cur_prefix.extend_from_slice(suffix);

            let (owner_from_key, t) = if is_index {
                let d_owner = zigzag_decode_u64(get_varint_u64(src, &mut pos)?);
                let owner = prev_owner.wrapping_add(d_owner as u64);
                prev_owner = owner;
                let d_ts = zigzag_decode_u64(get_varint_u64(src, &mut pos)?);
                let ts_u64 = prev_ts.wrapping_add(d_ts as u64);
                cur_full_key.clear();
                cur_full_key.extend_from_slice(&cur_prefix);
                cur_full_key.extend_from_slice(&owner.to_be_bytes());
                (Some(owner), Timestamp::new(ts_u64))
            } else {
                let d_ts = zigzag_decode_u64(get_varint_u64(src, &mut pos)?);
                let ts_u64 = prev_ts.wrapping_add(d_ts as u64);
                cur_full_key.clear();
                cur_full_key.extend_from_slice(&cur_prefix);
                (None, Timestamp::new(ts_u64))
            };

            if idx > 0
                && entry_cmp(
                    (&prev_full_key, Timestamp::new(prev_ts)),
                    (&cur_full_key, t),
                ) != Ordering::Less
            {
                return Err(BlockDecodeError::Static("block entries out of order"));
            }

            let kind = *src
                .get(pos)
                .ok_or(BlockDecodeError::Static("entry kind truncated"))?;
            pos += 1;

            let entry_bytes = 4usize
                .saturating_add(cur_full_key.len())
                .saturating_add(8)
                .saturating_add(1)
                .saturating_add(if kind == 1 { 12 } else { 0 });
            raw.check_add(entry_bytes)?;
            let entry_start =
                u32::try_from(raw.len()).map_err(|_| BlockDecodeError::Static("block too long"))?;
            offsets.push(entry_start);
            let klen = u32::try_from(cur_full_key.len())
                .map_err(|_| BlockDecodeError::Static("key too long"))?;
            raw.extend_from_slice(&klen.to_le_bytes())?;
            raw.extend_from_slice(&cur_full_key)?;
            raw.extend_from_slice(&t.get().to_le_bytes())?;
            match kind {
                0 => raw.push(0)?,
                1 => {
                    raw.push(1)?;
                    let owner = if let Some(o) = owner_from_key {
                        o
                    } else {
                        let d_owner = zigzag_decode_u64(get_varint_u64(src, &mut pos)?);
                        let o = prev_owner.wrapping_add(d_owner as u64);
                        prev_owner = o;
                        o
                    };
                    raw.extend_from_slice(&8u32.to_le_bytes())?;
                    raw.extend_from_slice(&owner.to_le_bytes())?;
                }
                k => return Err(BlockDecodeError::EntryKind(k)),
            }

            std::mem::swap(&mut prev_prefix, &mut cur_prefix);
            std::mem::swap(&mut prev_full_key, &mut cur_full_key);
            prev_ts = t.get();
        }
        if pos != src.len() {
            return Err(BlockDecodeError::Static("trailing bytes in block"));
        }
        let raw = raw.into_boxed_slice();
        let offsets = offsets.into_boxed_slice();
        let charge = 16 + std::mem::size_of::<Self>() + offsets.len() * 4 + raw.len();
        Ok(Self {
            values: Values::RawKeys {
                raw,
                offsets,
                cells: std::sync::OnceLock::new(),
            },
            encoded_len: disk_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn decode_v3_mode(
        bytes: &[u8],
        tree: Tree,
        eager: bool,
    ) -> std::result::Result<Self, BlockDecodeError> {
        let disk_len = bytes.len();
        let mut lz4_buf = Vec::new();
        let (src, count) = unpack_v3_payload(bytes, &mut lz4_buf)?;
        let mut pos = 0usize;
        let mut prev_key = Vec::new();
        let mut cur_key = Vec::new();
        let mut prev_ts = Timestamp::ZERO;

        if tree == Tree::Rows && eager {
            let cap = count.min(src.len() / 2);
            let mut keys = Vec::with_capacity(cap * 8);
            let mut ts = Vec::with_capacity(cap);
            let mut values = Vec::with_capacity(cap);
            let mut value_heap = 0usize;
            for idx in 0..count {
                read_v3_key(src, &mut pos, idx, &prev_key, &mut cur_key)?;
                if cur_key.len() != 8 {
                    return Err(BlockDecodeError::RowKeyLen(cur_key.len()));
                }
                let t = Timestamp::new(get_varint_u64(src, &mut pos)?);
                if idx > 0 && entry_cmp((&prev_key, prev_ts), (&cur_key, t)) != Ordering::Less {
                    return Err(BlockDecodeError::Static("block entries out of order"));
                }
                let kind = *src
                    .get(pos)
                    .ok_or(BlockDecodeError::Static("entry kind truncated"))?;
                pos += 1;
                let v = match kind {
                    0 => None,
                    1 => {
                        let vlen = get_varint_u32(src, &mut pos)? as usize;
                        let vend = pos
                            .checked_add(vlen)
                            .ok_or(BlockDecodeError::Static("value length overflow"))?;
                        let vbytes = src
                            .get(pos..vend)
                            .ok_or(BlockDecodeError::Static("value truncated"))?;
                        pos = vend;
                        Some(decode_value(tree, &cur_key, vbytes)?)
                    }
                    k => return Err(BlockDecodeError::EntryKind(k)),
                };
                value_heap += v.as_ref().map_or(0, value_heap_bytes);
                keys.extend_from_slice(&cur_key);
                ts.push(t.get());
                values.push(v);
                std::mem::swap(&mut prev_key, &mut cur_key);
                prev_ts = t;
            }
            if pos != src.len() {
                return Err(BlockDecodeError::Static("trailing bytes in block"));
            }
            let charge = 16
                + std::mem::size_of::<Self>()
                + keys.len()
                + count * (8 + std::mem::size_of::<Option<RunValue>>())
                + value_heap;
            return Ok(Self {
                values: Values::Eager {
                    keys: keys.into(),
                    ts: ts.into(),
                    values: values.into(),
                },
                encoded_len: disk_len,
                charge: charge as u64,
                grown: std::sync::atomic::AtomicU64::new(0),
            });
        }

        // Reconstruct standard Format-0 entry layout (`key_len | key | ts | kind | [val_len | val]`)
        // into `raw` + `offsets` so every downstream zero-copy Block method works unchanged.
        let mut raw = crate::decode_sink::BoundedByteSink::with_capacity_hint(
            src.len().saturating_add(count * 16),
            "expanded block",
        );
        let mut offsets = Vec::with_capacity(count.min(src.len() / 2));
        for idx in 0..count {
            read_v3_key(src, &mut pos, idx, &prev_key, &mut cur_key)?;
            let t = Timestamp::new(get_varint_u64(src, &mut pos)?);
            if idx > 0 && entry_cmp((&prev_key, prev_ts), (&cur_key, t)) != Ordering::Less {
                return Err(BlockDecodeError::Static("block entries out of order"));
            }
            if tree == Tree::Rows && cur_key.len() != 8 {
                return Err(BlockDecodeError::RowKeyLen(cur_key.len()));
            }
            if matches!(tree, Tree::Index(_)) && cur_key.len() < 8 {
                return Err(BlockDecodeError::IndexEntryKeyLen(cur_key.len()));
            }
            let kind = *src
                .get(pos)
                .ok_or(BlockDecodeError::Static("entry kind truncated"))?;
            pos += 1;

            let base_bytes = 4usize
                .saturating_add(cur_key.len())
                .saturating_add(8)
                .saturating_add(1);
            raw.check_add(base_bytes)?;
            let entry_start =
                u32::try_from(raw.len()).map_err(|_| BlockDecodeError::Static("block too long"))?;
            offsets.push(entry_start);
            let klen = u32::try_from(cur_key.len())
                .map_err(|_| BlockDecodeError::Static("key too long"))?;
            raw.extend_from_slice(&klen.to_le_bytes())?;
            raw.extend_from_slice(&cur_key)?;
            raw.extend_from_slice(&t.get().to_le_bytes())?;
            match kind {
                0 => raw.push(0)?,
                1 => {
                    raw.push(1)?;
                    match tree {
                        Tree::Index(_) => {
                            let owner = u64::from_be_bytes(
                                cur_key[cur_key.len() - 8..].try_into().expect("8 bytes"),
                            );
                            raw.extend_from_slice(&8u32.to_le_bytes())?;
                            raw.extend_from_slice(&owner.to_le_bytes())?;
                        }
                        Tree::Rows => {
                            let vlen = get_varint_u32(src, &mut pos)? as usize;
                            let vend = pos
                                .checked_add(vlen)
                                .ok_or(BlockDecodeError::Static("value length overflow"))?;
                            let vbytes = src
                                .get(pos..vend)
                                .ok_or(BlockDecodeError::Static("value truncated"))?;
                            pos = vend;
                            raw.check_add(4usize.saturating_add(vlen))?;
                            let mut vr = Reader::new(vbytes);
                            skip_row_framing(&mut vr)?;
                            vr.finish()?;
                            raw.extend_from_slice(&(vlen as u32).to_le_bytes())?;
                            raw.extend_from_slice(vbytes)?;
                        }
                    }
                }
                k => return Err(BlockDecodeError::EntryKind(k)),
            }
            std::mem::swap(&mut prev_key, &mut cur_key);
            prev_ts = t;
        }
        if pos != src.len() {
            return Err(BlockDecodeError::Static("trailing bytes in block"));
        }
        let raw = raw.into_boxed_slice();
        let offsets = offsets.into_boxed_slice();
        let charge = 16 + std::mem::size_of::<Self>() + offsets.len() * 4 + raw.len();
        let values = if tree.is_key_form() {
            Values::RawKeys {
                raw,
                offsets,
                cells: std::sync::OnceLock::new(),
            }
        } else {
            Values::LazyEntries {
                raw,
                offsets,
                cells: std::sync::OnceLock::new(),
                decoded: None,
            }
        };
        Ok(Self {
            values,
            encoded_len: disk_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn decode_mode(
        bytes: Vec<u8>,
        tree: Tree,
        eager: bool,
    ) -> std::result::Result<Self, BlockDecodeError> {
        if bytes.len() < TRAILER_LEN {
            return Err(BlockDecodeError::Static("block truncated"));
        }
        let body = bytes.len() - 4;
        if crate::sum::crc32c(&bytes[..body]) != u32_at(&bytes, body) {
            return Err(BlockDecodeError::Static("block CRC"));
        }
        let count = u32_at(&bytes, body - 4) as usize;
        let payload_len = body - 4;
        // Each entry takes at least 13 bytes, so the count bounds the allocations.
        if count == 0 || count.saturating_mul(13) > payload_len {
            return Err(BlockDecodeError::BlockEntryCount(count));
        }
        if tree.is_key_form() {
            return Self::decode_raw_keys(bytes, tree, count, payload_len);
        }
        if !eager {
            return Self::decode_lazy_rows(bytes, count, payload_len);
        }
        let mut r = Reader::new(&bytes[..payload_len]);
        let cap = count.min(payload_len / 2);
        let mut keys = Vec::with_capacity(cap * 8);
        let mut ts = Vec::with_capacity(cap);
        let mut values = Vec::with_capacity(cap);
        let mut prev: Option<(&[u8], Timestamp)> = None;
        let mut value_heap = 0;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            let t = Timestamp::new(r.u64()?);
            let value = match r.u8()? {
                0 => None,
                1 => Some(get_bytes(&mut r)?),
                k => return Err(BlockDecodeError::EntryKind(k)),
            };
            let v = value.map(|v| decode_value(tree, key, v)).transpose()?;
            value_heap += v.as_ref().map_or(0, value_heap_bytes);
            values.push(v);
            if let Some((pk, pt)) = prev
                && entry_cmp((pk, pt), (key, t)) != Ordering::Less
            {
                return Err(BlockDecodeError::Static("block entries out of order"));
            }
            if key.len() != 8 {
                return Err(BlockDecodeError::RowKeyLen(key.len()));
            }
            prev = Some((key, t));
            keys.extend_from_slice(key);
            ts.push(t.get());
        }
        r.finish()?;
        let encoded_len = bytes.len();
        let charge = 16
            + std::mem::size_of::<Self>()
            + keys.len()
            + count * (8 + std::mem::size_of::<Option<RunValue>>())
            + value_heap;
        Ok(Self {
            values: Values::Eager {
                keys: keys.into(),
                ts: ts.into(),
                values: values.into(),
            },
            encoded_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Validates a `Tree::Index` block in place over `bytes` with a single `offsets` allocation
    /// (`count * 4` bytes).
    fn decode_raw_keys(
        bytes: Vec<u8>,
        tree: Tree,
        count: usize,
        payload_len: usize,
    ) -> std::result::Result<Self, BlockDecodeError> {
        let mut offsets = Vec::with_capacity(count.min(payload_len / 2));
        let mut prev: Option<(&[u8], Timestamp)> = None;
        {
            let mut r = Reader::new(&bytes[..payload_len]);
            for _ in 0..count {
                let entry_start = payload_len - r.remaining();
                offsets.push(
                    u32::try_from(entry_start)
                        .map_err(|_| BlockDecodeError::Static("block too long"))?,
                );
                let key = get_bytes(&mut r)?;
                let t = Timestamp::new(r.u64()?);
                match r.u8()? {
                    0 => {}
                    1 => {
                        let v = get_bytes(&mut r)?;
                        let _ = decode_value(tree, key, v)?;
                    }
                    k => return Err(BlockDecodeError::EntryKind(k)),
                }
                if let Some((pk, pt)) = prev
                    && entry_cmp((pk, pt), (key, t)) != Ordering::Less
                {
                    return Err(BlockDecodeError::Static("block entries out of order"));
                }
                if matches!(tree, Tree::Index(_)) && key.len() < 8 {
                    return Err(BlockDecodeError::IndexEntryKeyLen(key.len()));
                }
                prev = Some((key, t));
            }
            r.finish()?;
        }
        let encoded_len = bytes.len();
        let raw = bytes.into_boxed_slice();
        let offsets = offsets.into_boxed_slice();
        let charge = 16 + std::mem::size_of::<Self>() + offsets.len() * 4 + raw.len();
        Ok(Self {
            values: Values::RawKeys {
                raw,
                offsets,
                cells: std::sync::OnceLock::new(),
            },
            encoded_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Validates a `Tree::Rows` block lazily in place over `bytes` with a single `offsets`
    /// allocation (`count * 4` bytes); `cells` is allocated only if whole-row [`Block::value`]
    /// is called.
    fn decode_lazy_rows(
        bytes: Vec<u8>,
        count: usize,
        payload_len: usize,
    ) -> std::result::Result<Self, BlockDecodeError> {
        let mut offsets = Vec::with_capacity(count.min(payload_len / 2));
        let mut prev: Option<(&[u8], Timestamp)> = None;
        {
            let mut r = Reader::new(&bytes[..payload_len]);
            for _ in 0..count {
                let entry_start = payload_len - r.remaining();
                offsets.push(
                    u32::try_from(entry_start)
                        .map_err(|_| BlockDecodeError::Static("block too long"))?,
                );
                let key = get_bytes(&mut r)?;
                let t = Timestamp::new(r.u64()?);
                match r.u8()? {
                    0 => {}
                    1 => {
                        let v = get_bytes(&mut r)?;
                        if key.len() != 8 {
                            return Err(BlockDecodeError::RowKeyLen(key.len()));
                        }
                        let mut vr = Reader::new(v);
                        skip_row_framing(&mut vr)?;
                        vr.finish()?;
                    }
                    k => return Err(BlockDecodeError::EntryKind(k)),
                }
                if let Some((pk, pt)) = prev
                    && entry_cmp((pk, pt), (key, t)) != Ordering::Less
                {
                    return Err(BlockDecodeError::Static("block entries out of order"));
                }
                if key.len() != 8 {
                    return Err(BlockDecodeError::RowKeyLen(key.len()));
                }
                prev = Some((key, t));
            }
            r.finish()?;
        }
        let encoded_len = bytes.len();
        let raw = bytes.into_boxed_slice();
        let offsets = offsets.into_boxed_slice();
        let charge = 16 + std::mem::size_of::<Self>() + offsets.len() * 4 + raw.len();
        Ok(Self {
            values: Values::LazyEntries {
                raw,
                offsets,
                cells: std::sync::OnceLock::new(),
                decoded: None,
            },
            encoded_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Decodes a row group (run format 2) of a run of `specs` described by `meta`: checks it
    /// completely (keys and every slot, rules G1 and G3–G16 that need no run context), then
    /// keeps it with its keys and materializes rows on first access. The charge is fixed here
    /// as an upper bound of the group's heap at any time.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_group(
        bytes: Arc<[u8]>,
        specs: &[ColumnSpec],
        meta: &GroupMeta,
    ) -> std::result::Result<Self, rizzdb_core::DecodeError> {
        let group = CheckedGroup::check(bytes, specs, meta)?;
        let n = group.keys.sequences.len();
        let mut keys = Vec::with_capacity(8 * n);
        for seq in &group.keys.sequences {
            keys.extend_from_slice(&row_key(*seq));
        }
        let ts: Vec<u64> = group.keys.ts.iter().map(|t| t.get()).collect();
        let encoded_len = group.raw.encoded_len();
        let charge = 16
            + std::mem::size_of::<Self>()
            + std::mem::size_of::<CheckedGroup>()
            + encoded_len
            + keys.len()
            + n * (8
                + 8
                + 8
                + 1
                + 4
                + std::mem::size_of::<std::sync::OnceLock<Option<RunValue>>>())
            + group.heap_bytes()
            + materialized_heap(&group);
        let cells = (0..n).map(|_| std::sync::OnceLock::new()).collect();
        Ok(Self {
            encoded_len,
            values: Values::Lazy {
                keys: keys.into(),
                ts: ts.into(),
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
            Values::Eager { .. }
            | Values::RawKeys { .. }
            | Values::LazyEntries { .. }
            | Values::Chunks { .. } => None,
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
            Values::Eager { values, .. } => values[i].is_some(),
            Values::RawKeys { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                let klen = u32_at(raw, off) as usize;
                raw[off + 12 + klen] == 1
            }
            Values::LazyEntries { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                raw[off + 20] == 1
            }
            Values::Lazy { block, .. } => block.is_put(i),
            Values::Chunks { kinds, .. } => kinds.as_ref().is_none_or(|k| k.kinds().is_put(i)),
        }
    }

    /// Entries in the block (at least one).
    #[inline]
    pub fn len(&self) -> usize {
        match &self.values {
            Values::RawKeys { offsets, .. } | Values::LazyEntries { offsets, .. } => offsets.len(),
            Values::Chunks { n, .. } => *n,
            Values::Eager { ts, .. } | Values::Lazy { ts, .. } => ts.len(),
        }
    }

    /// Whether the block holds validated key/index or eager entries (no lazy decode check needed
    /// per entry).
    #[inline]
    pub(super) fn is_eager(&self) -> bool {
        matches!(self.values, Values::Eager { .. } | Values::RawKeys { .. })
    }

    /// Whether the block is a compact raw-bytes key/index block.
    #[inline]
    pub(super) fn is_raw_keys(&self) -> bool {
        matches!(self.values, Values::RawKeys { .. })
    }

    /// Whether the block is empty (never, for a decoded block).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key of entry `i`.
    #[inline]
    pub fn key(&self, i: usize) -> &[u8] {
        match &self.values {
            Values::RawKeys { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                let klen = u32_at(raw, off) as usize;
                &raw[off + 4..off + 4 + klen]
            }
            Values::LazyEntries { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                &raw[off + 4..off + 12]
            }
            Values::Eager { keys, .. }
            | Values::Lazy { keys, .. }
            | Values::Chunks { keys, .. } => &keys[8 * i..8 * i + 8],
        }
    }

    /// The commit timestamp of entry `i`.
    #[inline]
    pub fn ts(&self, i: usize) -> Timestamp {
        match &self.values {
            Values::RawKeys { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                let klen = u32_at(raw, off) as usize;
                Timestamp::new(u64_at(raw, off + 4 + klen))
            }
            Values::LazyEntries { raw, offsets, .. } => {
                let off = offsets[i] as usize;
                Timestamp::new(u64_at(raw, off + 12))
            }
            Values::Chunks { ts, .. } => {
                // A fully checked key chunk (G7: no `base + delta` overflows) reads every value.
                Timestamp::new(
                    ts.keys()
                        .get(i)
                        .expect("a fully checked timestamps chunk reads every value"),
                )
            }
            Values::Eager { ts, .. } | Values::Lazy { ts, .. } => Timestamp::new(ts[i]),
        }
    }

    #[inline]
    fn raw_key_owner(raw: &[u8], off: usize) -> Option<u64> {
        let klen = u32_at(raw, off) as usize;
        if raw[off + 12 + klen] == 1 {
            Some(u64_at(raw, off + 17 + klen))
        } else {
            None
        }
    }

    #[inline]
    fn lazy_row_bytes(raw: &[u8], off: usize) -> Option<&[u8]> {
        if raw[off + 20] == 1 {
            let vlen = u32_at(raw, off + 21) as usize;
            Some(&raw[off + 25..off + 25 + vlen])
        } else {
            None
        }
    }

    /// Entry `i`'s owned value (`None`: a tombstone). Reads `RawKeys` owners in place without
    /// allocating `cells`, builds chunked rows on demand, and delegates other blocks to
    /// [`Block::value`].
    ///
    /// # Errors
    ///
    /// A value rule a chunk or lazy row breaks, as [`Block::value`].
    pub fn build_row(
        &self,
        i: usize,
    ) -> std::result::Result<Option<RunValue>, rizzdb_core::DecodeError> {
        match &self.values {
            Values::RawKeys { raw, offsets, .. } => {
                Ok(Self::raw_key_owner(raw, offsets[i] as usize).map(RunValue::Owner))
            }
            Values::Chunks { kinds, slots, .. } => {
                let j = match kinds {
                    None => i,
                    Some(k) if k.kinds().is_put(i) => k.kinds().rank(i),
                    Some(_) => return Ok(None),
                };
                let mut values = Vec::with_capacity(slots.len());
                let mut blobs = Vec::new();
                for (c, chunk) in slots.iter().enumerate() {
                    let vc = chunk.slot();
                    if let Some((kind, bref)) = vc.blob_ref_at(j) {
                        values.push(Value::Null);
                        blobs.push((u16::try_from(c).expect("slot fits u16"), kind, bref));
                    } else {
                        values.push(vc.get(j)?);
                    }
                }
                let row = if blobs.is_empty() {
                    Row::new(values)
                } else {
                    Row::with_blobs(values, blobs)
                };
                Ok(Some(RunValue::Row(row)))
            }
            _ => Ok(self.value(i)?.cloned()),
        }
    }

    /// The stored bytes of put `i` of a row-tree entries block that keeps them (`None`: a
    /// tombstone, or a block decoded at once or of another form).
    pub fn put_bytes(&self, i: usize) -> Option<&[u8]> {
        match &self.values {
            Values::LazyEntries { raw, offsets, .. } => {
                Self::lazy_row_bytes(raw, offsets[i] as usize)
            }
            _ => None,
        }
    }

    /// Checks put `i`'s stored bytes ([`Block::put_bytes`]) as its decode checks them
    /// ([`Block::value`]), building no row: a copy of bytes that pass is the encoding of the
    /// row they decode to (`rizzdb_log::codec::check_row`).
    ///
    /// # Errors
    ///
    /// The decode rule the value broke.
    pub fn check_put_bytes(&self, i: usize) -> std::result::Result<(), BlockDecodeError> {
        let Some(bytes) = self.put_bytes(i) else {
            return Ok(());
        };
        if self.key(i).len() != 8 {
            return Err(BlockDecodeError::RowKeyLen(self.key(i).len()));
        }
        let mut r = rizzdb_log::codec::Reader::new(bytes);
        rizzdb_log::codec::check_row(&mut r)?;
        r.finish()?;
        Ok(())
    }

    /// The value of entry `i` (`None`: tombstone). A row-tree entries block decodes it on
    /// first access, with every check (UTF-8, JSON), and keeps the result; a column block
    /// materializes the row on first access.
    ///
    /// # Errors
    ///
    /// The decode rule a row-tree value broke (bytes under a valid CRC: a writer bug); the
    /// error is kept, so every access reports it.
    pub fn value(&self, i: usize) -> std::result::Result<Option<&RunValue>, BlockDecodeError> {
        match &self.values {
            Values::Eager { values, .. } => Ok(values[i].as_ref()),
            Values::RawKeys {
                raw,
                offsets,
                cells,
            } => {
                let table = cells.get_or_init(|| {
                    self.grown.fetch_add(
                        (offsets.len() * std::mem::size_of::<Option<RunValue>>()) as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    offsets
                        .iter()
                        .map(|&off| Self::raw_key_owner(raw, off as usize).map(RunValue::Owner))
                        .collect()
                });
                Ok(table[i].as_ref())
            }
            Values::LazyEntries {
                raw,
                offsets,
                cells,
                decoded,
            } => {
                let Some(put) = Self::lazy_row_bytes(raw, offsets[i] as usize) else {
                    return Ok(None);
                };
                let table = cells.get_or_init(|| {
                    self.grown.fetch_add(
                        (offsets.len() * std::mem::size_of::<LazyCell>()) as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    (0..offsets.len()).map(|_| LazyCell::new()).collect()
                });
                // Runs once per cell (the winner of a race), so each value's heap is added to
                // the block's charge exactly once.
                let cell = table[i].get_or_init(|| {
                    if let Some(c) = decoded {
                        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let v = decode_value(Tree::Rows, self.key(i), put);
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
                    Err(e) => Err(*e),
                }
            }
            Values::Lazy { block, cells, .. } => Ok(cells[i]
                .get_or_init(|| {
                    let row = block.row(i).map(RunValue::Row);
                    if row.is_some() {
                        count_row_materialized();
                    }
                    row
                })
                .as_ref()),
            // Built by its cursor (`Block::build_row`), which holds the current row.
            Values::Chunks { .. } => Err(BlockDecodeError::Static(
                "a value of cached chunks is built by its cursor",
            )),
        }
    }

    /// [`Block::value_columns`] into columns, for a put of a row-tree block whose row is
    /// not decoded yet: appends to `cols[c]` the value of stored slot `s` for every `(s, c)`
    /// of `wanted` (ascending by `s`) and to `missing` the columns of slots the row does not
    /// have. `false` (nothing appended) for any other entry: [`Block::value_columns`] reads it.
    ///
    /// # Errors
    ///
    /// As [`Block::value`]; the columns may then hold a part of the row.
    pub fn append_columns(
        &self,
        i: usize,
        wanted: &[(usize, usize)],
        cols: &mut [Column],
        missing: &mut Vec<usize>,
    ) -> std::result::Result<bool, rizzdb_core::DecodeError> {
        self.append_columns_with_blobs(i, wanted, cols, missing, None)
    }

    /// Appends `wanted` (`(stored_slot, out_col)` sorted by `stored_slot`) of lazy row `i` into
    /// `cols`, resolving any projected out-of-row blob via `blobs` (`ADR-0089`).
    pub fn append_columns_with_blobs(
        &self,
        i: usize,
        wanted: &[(usize, usize)],
        cols: &mut [Column],
        missing: &mut Vec<usize>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> std::result::Result<bool, rizzdb_core::DecodeError> {
        let Values::LazyEntries {
            raw,
            offsets,
            cells,
            decoded,
        } = &self.values
        else {
            return Ok(false);
        };
        let Some(put) = Self::lazy_row_bytes(raw, offsets[i] as usize) else {
            return Ok(false);
        };
        if cells.get().is_some_and(|t| t[i].get().is_some()) {
            return Ok(false);
        }
        if let Some(c) = decoded {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The block's decode walked the whole row (`skip_row_framing`).
        let mut r = Reader::new(put);
        rizzdb_log::codec::append_walked_row_slots_with_blobs(
            &mut r, wanted, cols, missing, blobs,
        )?;
        Ok(true)
    }

    /// The values of `slots` of entry `i`'s row (`None` overall: a tombstone; `None` per slot:
    /// a slot the stored row does not have), decoding only those slots of a row-tree value not
    /// decoded yet (projected decode; it does not fill the whole-row cell).
    ///
    /// # Errors
    ///
    /// As [`Block::value`]; a key-tree entry is not a row.
    pub fn value_columns(
        &self,
        i: usize,
        slots: &[usize],
    ) -> std::result::Result<Option<Vec<Option<Value>>>, rizzdb_core::DecodeError> {
        self.value_columns_with_blobs(i, slots, None)
    }

    /// Like [`Block::value_columns`], resolving projected out-of-row blobs through `blobs`
    /// (`ADR-0089`).
    pub fn value_columns_with_blobs(
        &self,
        i: usize,
        slots: &[usize],
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> std::result::Result<Option<Vec<Option<Value>>>, rizzdb_core::DecodeError> {
        let mut out = Vec::with_capacity(slots.len());
        if self.value_columns_into_with_blobs(i, slots, &mut out, blobs)? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Like [`Block::value_columns`], reusing `out` and returning `Ok(true)` for a put or
    /// `Ok(false)` for a tombstone.
    pub fn value_columns_into(
        &self,
        i: usize,
        slots: &[usize],
        out: &mut Vec<Option<Value>>,
    ) -> std::result::Result<bool, rizzdb_core::DecodeError> {
        self.value_columns_into_with_blobs(i, slots, out, None)
    }

    /// Like [`Block::value_columns_into`], resolving projected out-of-row blobs through `blobs`
    /// (`ADR-0089`).
    pub fn value_columns_into_with_blobs(
        &self,
        i: usize,
        slots: &[usize],
        out: &mut Vec<Option<Value>>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> std::result::Result<bool, rizzdb_core::DecodeError> {
        let project = |row: &Row,
                       out: &mut Vec<Option<Value>>|
         -> std::result::Result<(), rizzdb_core::DecodeError> {
            out.clear();
            for &s in slots {
                if let Some((kind, bref)) = row.blob_at(s) {
                    let reader = blobs.ok_or_else(|| {
                        rizzdb_core::DecodeError::Corrupt(format!(
                            "out-of-row blob ref (file {}, offset {}) read without BlobReader",
                            bref.file_id, bref.offset
                        ))
                    })?;
                    // blob-budget: storage leaf delegates to caller-supplied BudgetedBlobReader
                    let v = reader.read_blob(kind, bref)?;
                    out.push(Some(v));
                } else {
                    out.push(row.values().get(s).cloned());
                }
            }
            Ok(())
        };
        if let Values::LazyEntries {
            raw,
            offsets,
            cells,
            decoded,
        } = &self.values
        {
            let Some(put) = Self::lazy_row_bytes(raw, offsets[i] as usize) else {
                return Ok(false);
            };
            if let Some(cell) = cells.get().and_then(|t| t[i].get()) {
                match cell {
                    Ok(Some(RunValue::Row(row))) => {
                        project(row, out)?;
                        return Ok(true);
                    }
                    Ok(_) => {
                        return Err(rizzdb_core::DecodeError::Corrupt(
                            "a row-tree value that is not a row".to_owned(),
                        ));
                    }
                    Err(e) => return Err((*e).into()),
                }
            }
            if let Some(c) = decoded {
                c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let mut r = Reader::new(put);
            // The block's decode walked the whole row (`skip_row_framing`).
            rizzdb_log::codec::get_walked_row_slots_into_with_blobs(&mut r, slots, out, blobs)?;
            return Ok(true);
        }
        match self.value(i)? {
            None => Ok(false),
            Some(RunValue::Row(row)) => {
                project(row, out)?;
                Ok(true)
            }
            Some(RunValue::Owner(_)) => Err(rizzdb_core::DecodeError::Corrupt(
                "value_columns of a key-tree entry".to_owned(),
            )),
        }
    }

    /// The first entry that is not `before` (`len()` if every entry is).
    pub(super) fn search(&self, before: &impl Fn(&[u8], Timestamp) -> bool) -> usize {
        self.search_from(0, before)
    }

    /// Like [`Block::search`], searching `[start, len())` (O(1) fast path when the next sorted
    /// key sits at `start` or `start + 1`).
    pub(super) fn search_from(
        &self,
        start: usize,
        before: &impl Fn(&[u8], Timestamp) -> bool,
    ) -> usize {
        let len = self.len();
        if start >= len {
            return len;
        }
        if !before(self.key(start), self.ts(start)) {
            return start;
        }
        let next = start + 1;
        if next < len && !before(self.key(next), self.ts(next)) {
            return next;
        }
        let (mut lo, mut hi) = (next.min(len), len);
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
    /// timestamp and value arrays, each row's `Arc<[Value]>` and its text and JSON `Arc<str>`s;
    /// no allocator overhead — estimating from twice the encoded length underestimated wide,
    /// NULL, bool and short-text rows by ~4×).
    ///
    /// A lazy entries block holds its raw bytes and the values decoded so far, so its charge
    /// starts without values and grows by each value's heap at its first decode (a projected
    /// decode keeps nothing and adds nothing). It never shrinks. Eager and column blocks keep
    /// the charge fixed at decode.
    pub fn charge(&self) -> u64 {
        self.charge + self.grown.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Raw encoded row bytes for entry `i` of a lazy row-tree block whose value has not been
    /// materialized into a `Row` yet (`None` for tombstones, eager/column blocks, or already
    /// materialized cells).
    #[inline]
    pub fn raw_put_bytes(&self, i: usize) -> Option<&[u8]> {
        let Values::LazyEntries {
            raw,
            offsets,
            cells,
            decoded,
        } = &self.values
        else {
            return None;
        };
        let put = Self::lazy_row_bytes(raw, offsets[i] as usize)?;
        if cells.get().is_some_and(|t| t[i].get().is_some()) {
            return None;
        }
        if let Some(c) = decoded {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Some(put)
    }
}

/// Verifies a Format-3 block's CRC, extracts its entry count, and decompresses LZ4 if flagged.
fn unpack_v3_payload<'a>(
    bytes: &'a [u8],
    lz4_buf: &'a mut Vec<u8>,
) -> std::result::Result<(&'a [u8], usize), BlockDecodeError> {
    if bytes.len() < TRAILER_LEN {
        return Err(BlockDecodeError::Static("block truncated"));
    }
    let body = bytes.len() - 4;
    if crate::sum::crc32c(&bytes[..body]) != u32_at(bytes, body) {
        return Err(BlockDecodeError::Static("block CRC"));
    }
    let count_and_flag = u32_at(bytes, body - 4);
    let compressed = (count_and_flag & BLOCK_LZ4_FLAG) != 0;
    let count = (count_and_flag & !BLOCK_LZ4_FLAG) as usize;
    if count == 0 || count > MAX_BLOCK_ENTRIES {
        return Err(BlockDecodeError::BlockEntryCount(count));
    }
    if compressed {
        if body < 8 {
            return Err(BlockDecodeError::Static("compressed block truncated"));
        }
        let raw_len = u32_at(bytes, body - 8) as usize;
        crate::lz4::decompress_block(&bytes[..body - 8], raw_len, lz4_buf)?;
        Ok((lz4_buf.as_slice(), count))
    } else {
        Ok((&bytes[..body - 4], count))
    }
}

/// Reads one prefix-compressed Format-3 key into `cur_key`.
#[inline]
fn read_v3_key(
    src: &[u8],
    pos: &mut usize,
    idx: usize,
    prev_key: &[u8],
    cur_key: &mut Vec<u8>,
) -> std::result::Result<(), BlockDecodeError> {
    let shared = get_varint_u32(src, pos)? as usize;
    let unshared = get_varint_u32(src, pos)? as usize;
    if idx.is_multiple_of(RESTART_INTERVAL) && shared != 0 {
        return Err(BlockDecodeError::Static(
            "non-zero shared prefix at restart point",
        ));
    }
    if shared > prev_key.len() {
        return Err(BlockDecodeError::Static(
            "shared prefix exceeds previous key",
        ));
    }
    let end = pos
        .checked_add(unshared)
        .ok_or(BlockDecodeError::Static("key suffix length overflow"))?;
    let suffix = src
        .get(*pos..end)
        .ok_or(BlockDecodeError::Static("key suffix truncated"))?;
    *pos = end;
    cur_key.clear();
    cur_key.reserve(prev_key[..shared].len() + suffix.len());
    cur_key.extend_from_slice(&prev_key[..shared]);
    cur_key.extend_from_slice(suffix);
    Ok(())
}

/// Reusable decoded view of one uncached row-tree entries block: zero-copy over Format-0 spans
/// and reusing its internal buffers for Format-3 compressed blocks, while running the exact same
/// CRC-32C, ordering, key-length and row-framing checks as [`Block::decode_owned`].
#[derive(Default)]
pub struct RowBlockScratch {
    pub(crate) seqs: Vec<u64>,
    pub(crate) ts: Vec<u64>,
    /// Per entry, byte range `(start, end)` relative to the active slice (`None`: tombstone).
    pub(crate) values: Vec<Option<(u32, u32)>>,
    pub(crate) encoded_len: usize,
    /// Reusable buffer for Format-3 LZ4 decompression.
    lz4_buf: Vec<u8>,
    /// Reusable buffer holding Format-3 row value bytes (`use_decompressed == true`).
    decompressed: Vec<u8>,
    use_decompressed: bool,
}

impl RowBlockScratch {
    /// Decodes and validates a Format-0 row-tree entries block `bytes` into `self`, reusing its
    /// vectors.
    ///
    /// # Errors
    ///
    /// The check that failed (CRC, truncation, entry count, key length, entry order, row framing).
    pub fn decode_into(&mut self, bytes: &[u8]) -> std::result::Result<(), BlockDecodeError> {
        if bytes.len() < TRAILER_LEN {
            return Err(BlockDecodeError::Static("block truncated"));
        }
        let body = bytes.len() - 4;
        if crate::sum::crc32c(&bytes[..body]) != u32_at(bytes, body) {
            return Err(BlockDecodeError::Static("block CRC"));
        }
        let count = u32_at(bytes, body - 4) as usize;
        let mut r = Reader::new(&bytes[..body - 4]);
        if count == 0 || count.saturating_mul(13) > r.remaining() {
            return Err(BlockDecodeError::BlockEntryCount(count));
        }
        self.seqs.clear();
        self.ts.clear();
        self.values.clear();
        self.use_decompressed = false;
        let cap = count.min(bytes.len());
        self.seqs.reserve(cap);
        self.ts.reserve(cap);
        self.values.reserve(cap);
        let base = bytes.as_ptr() as usize;
        let mut prev: Option<(u64, u64)> = None;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            if key.len() != 8 {
                return Err(BlockDecodeError::RowKeyLen(key.len()));
            }
            let seq = u64::from_be_bytes(key.try_into().expect("8 bytes"));
            let t = r.u64()?;
            let range = match r.u8()? {
                0 => None,
                1 => {
                    let v = get_bytes(&mut r)?;
                    let mut vr = Reader::new(v);
                    rizzdb_log::codec::skip_row_framing(&mut vr)?;
                    vr.finish()?;
                    let start = v.as_ptr() as usize - base;
                    let end = start + v.len();
                    Some((
                        u32::try_from(start)
                            .map_err(|_| BlockDecodeError::Static("block too long"))?,
                        u32::try_from(end)
                            .map_err(|_| BlockDecodeError::Static("block too long"))?,
                    ))
                }
                k => return Err(BlockDecodeError::EntryKind(k)),
            };
            if let Some((ps, pt)) = prev
                && (ps > seq || (ps == seq && pt <= t))
            {
                return Err(BlockDecodeError::Static("block entries out of order"));
            }
            prev = Some((seq, t));
            self.seqs.push(seq);
            self.ts.push(t);
            self.values.push(range);
        }
        r.finish()?;
        self.encoded_len = bytes.len();
        Ok(())
    }

    /// Decodes and validates a Format-3 compressed row-tree entries block `bytes` into `self`,
    /// reusing its internal buffers.
    ///
    /// # Errors
    ///
    /// The check that failed (CRC, LZ4, prefix/varint framing, key length, entry order, row
    /// framing).
    pub fn decode_into_v3(&mut self, bytes: &[u8]) -> std::result::Result<(), BlockDecodeError> {
        let (src, count) = unpack_v3_payload(bytes, &mut self.lz4_buf)?;
        self.seqs.clear();
        self.ts.clear();
        self.values.clear();
        self.decompressed.clear();
        self.use_decompressed = true;
        let cap = count.min(src.len());
        self.seqs.reserve(cap);
        self.ts.reserve(cap);
        self.values.reserve(cap);

        let mut pos = 0usize;
        let mut prev_key = Vec::with_capacity(8);
        let mut cur_key = Vec::with_capacity(8);
        let mut prev: Option<(u64, u64)> = None;
        for idx in 0..count {
            read_v3_key(src, &mut pos, idx, &prev_key, &mut cur_key)?;
            if cur_key.len() != 8 {
                return Err(BlockDecodeError::RowKeyLen(cur_key.len()));
            }
            let seq = u64::from_be_bytes(cur_key.as_slice().try_into().expect("8 bytes"));
            let t = get_varint_u64(src, &mut pos)?;
            if let Some((ps, pt)) = prev
                && (ps > seq || (ps == seq && pt <= t))
            {
                return Err(BlockDecodeError::Static("block entries out of order"));
            }
            let kind = *src
                .get(pos)
                .ok_or(BlockDecodeError::Static("entry kind truncated"))?;
            pos += 1;
            let range = match kind {
                0 => None,
                1 => {
                    let vlen = get_varint_u32(src, &mut pos)? as usize;
                    let vend = pos
                        .checked_add(vlen)
                        .ok_or(BlockDecodeError::Static("value length overflow"))?;
                    let v = src
                        .get(pos..vend)
                        .ok_or(BlockDecodeError::Static("value truncated"))?;
                    pos = vend;
                    let mut vr = Reader::new(v);
                    rizzdb_log::codec::skip_row_framing(&mut vr)?;
                    vr.finish()?;
                    let start = u32::try_from(self.decompressed.len())
                        .map_err(|_| BlockDecodeError::Static("block too long"))?;
                    self.decompressed.extend_from_slice(v);
                    let end = u32::try_from(self.decompressed.len())
                        .map_err(|_| BlockDecodeError::Static("block too long"))?;
                    Some((start, end))
                }
                k => return Err(BlockDecodeError::EntryKind(k)),
            };
            prev = Some((seq, t));
            self.seqs.push(seq);
            self.ts.push(t);
            self.values.push(range);
            std::mem::swap(&mut prev_key, &mut cur_key);
        }
        if pos != src.len() {
            return Err(BlockDecodeError::Static("trailing bytes in block"));
        }
        if self.lz4_buf.capacity() > 64 << 10 {
            self.lz4_buf = Vec::new();
        }
        self.encoded_len = bytes.len();
        Ok(())
    }

    /// Drops internal heap allocations when an uncached scan source finishes a run.
    pub fn release_buffers(&mut self) {
        self.seqs = Vec::new();
        self.ts = Vec::new();
        self.values = Vec::new();
        self.lz4_buf = Vec::new();
        self.decompressed = Vec::new();
        self.use_decompressed = false;
        self.encoded_len = 0;
    }

    /// Number of entries in the decoded block.
    #[inline]
    pub fn len(&self) -> usize {
        self.seqs.len()
    }

    /// Whether the decoded block is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }

    /// Sequence slice of all entries in the decoded block.
    #[inline]
    pub fn seqs(&self) -> &[u64] {
        &self.seqs
    }

    /// Commit timestamp of entry `i`.
    #[inline]
    pub fn ts(&self, i: usize) -> Timestamp {
        Timestamp::new(self.ts[i])
    }

    /// Whether entry `i` is a put (vs tombstone).
    #[inline]
    pub fn is_put(&self, i: usize) -> bool {
        self.values[i].is_some()
    }

    /// Encoded row bytes of entry `i` (`None` for a tombstone).
    #[inline]
    pub fn put_bytes<'a>(&'a self, block_bytes: &'a [u8], i: usize) -> Option<&'a [u8]> {
        let (start, end) = self.values[i]?;
        let base = if self.use_decompressed {
            self.decompressed.as_slice()
        } else {
            block_bytes
        };
        Some(&base[start as usize..end as usize])
    }

    /// Encoded block length on disk, trailer included.
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.encoded_len
    }
}

#[cfg(test)]
mod round3_bounds_tests {
    use super::*;

    fn push_varint_u32(out: &mut Vec<u8>, mut v: u32) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    #[test]
    fn decode_v4_rejects_prefix_expansion_bomb() {
        // 1 MiB base key reused 70 times -> > 70 MiB expanded (> 64 MiB MAX_DECOMPRESSED_BYTES)
        // while LZ4 payload is only a few kilobytes.
        let key_len = 1024 * 1024;
        let count = 70u32;
        let mut src = Vec::with_capacity(key_len + 1024);
        // Entry 0: shared=0, unshared=key_len, zeros, d_owner=0, d_ts=0, kind=0
        push_varint_u32(&mut src, 0);
        push_varint_u32(&mut src, key_len as u32);
        src.resize(src.len() + key_len, 0u8);
        src.push(0); // d_owner = 0
        src.push(0); // d_ts = 0
        src.push(0); // kind = tombstone
        for idx in 1..count {
            push_varint_u32(&mut src, (key_len - 1) as u32);
            push_varint_u32(&mut src, 1);
            src.push(idx as u8); // strictly ascending
            src.push(0); // d_owner = 0
            src.push(0); // d_ts = 0
            src.push(0); // kind = tombstone
        }
        let mut compressed = Vec::new();
        crate::lz4::compress_block(&src, &mut compressed);
        let raw_len = src.len() as u32;
        compressed.extend_from_slice(&raw_len.to_le_bytes());
        compressed.extend_from_slice(&(count | BLOCK_LZ4_FLAG).to_le_bytes());
        let crc = rizzdb_log::crc32c(&compressed);
        compressed.extend_from_slice(&crc.to_le_bytes());

        let err = Block::decode_v4_owned(compressed, Tree::Index(rizzdb_core::IndexId::ZERO))
            .unwrap_err();
        assert!(
            err.to_string().contains("expanded block exceeds"),
            "unexpected error: {err}"
        );
    }
}
