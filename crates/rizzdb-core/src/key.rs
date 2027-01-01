//! Encoded keys (docs/internals/storage-and-wal.md): the memcomparable encoding of one value per key column.
//!
//! A component is encoded by its physical type (docs/internals/sql-and-types.md), with no type tag (the
//! table's definition fixes each column's type) and no NULL marker (key columns are NOT NULL):
//!
//! - `I64` (`Int64`, decimal units, days, microseconds): 8 bytes big-endian of
//!   `(v as u64) ^ (1 << 63)`;
//! - `Bool`: one byte, `0x00` or `0x01`;
//! - `Text`: the UTF-8 bytes with every `0x00` written as `0x00 0xFF`, then the terminator
//!   `0x00 0x00` (every text component is terminated, the last one too).
//!
//! Every component's encoding is prefix-free, so byte order of two keys over one list of types
//! equals the lexicographic order of their value tuples under `Value`'s order, and the encoding
//! of a tuple prefix is a byte prefix of the encoding of every tuple extending it.
//!
//! Ordered-index entries (ADR-0029 decision 2, docs/internals/storage-and-wal.md's reserved forms) add two component
//! forms, [`Key::encode_index`]: a nullable column's component is `0x00` (NULL, nothing
//! follows) or `0x01` and the NOT NULL form, and a `Float64` is its IEEE bits big-endian with the
//! sign bit flipped for a non-negative value and every bit flipped for a negative one (the
//! order of `F64`, `f64::total_cmp`). An entry is the tuple's encoding followed by the row's
//! `RowId.sequence`, 8 bytes big-endian.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;
use core::fmt;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, IndexId, RowId};
use crate::schema::{Row, TableDef};
use crate::types::{DataType, Physical, PhysicalType};
use crate::value::Value;

/// One write's change to one ordered index (ADR-0029 decision 5): the entry key the
/// superseded version held (`None` for an insert) and the one the after-image holds (`None`
/// for a delete). Never both equal: an unchanged tuple has no delta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDelta {
    /// The index.
    pub index: IndexId,
    /// The superseded entry (a tombstone is written for it).
    pub old: Option<Key>,
    /// The new entry (a put is written for it).
    pub new: Option<Key>,
}

/// The escape of a `0x00` byte inside a text component is `0x00 ESCAPE`.
const ESCAPE: u8 = 0xFF;
/// The second byte of a text component's terminator `0x00 TERMINATOR`.
const TERMINATOR: u8 = 0x00;
/// The sign-bit flip of the `I64` encoding.
const SIGN: u64 = 1 << 63;
/// The sign-bit flip of the `I128` encoding.
const SIGN128: u128 = 1 << 127;
/// The component of a NULL in a nullable index column.
const NULL_MARK: u8 = 0x00;
/// The prefix of a present value in a nullable index column.
const PRESENT: u8 = 0x01;
/// Bytes of the `RowId.sequence` suffix of an index entry.
pub const ROW_SUFFIX: usize = 8;

/// Maximum encoded byte length of a stored primary key or ordered-index entry (`docs/internals/storage-and-wal.md`).
///
/// Keeps `RunRef::{min_key, max_key}` bounded so valid committed keys can never overflow
/// `MAX_MANIFEST_LEN` (64 MiB) during flushing, checkpointing, or recovery. Lookup probes are
/// not restricted by this limit so queries with oversized literals cleanly return no match.
pub const MAX_ENCODED_KEY_BYTES: usize = 16 * 1024;

/// Rejects an encoded primary-key or ordered-index key exceeding [`MAX_ENCODED_KEY_BYTES`].
#[inline]
pub fn check_encoded_key_len(len: usize) -> Result<()> {
    if len > MAX_ENCODED_KEY_BYTES {
        return Err(Error::InvalidValue {
            message: format!(
                "encoded key size {len} bytes exceeds maximum {MAX_ENCODED_KEY_BYTES} bytes"
            ),
        });
    }
    Ok(())
}

/// One column of an ordered index as its entries encode it (ADR-0029 decision 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IndexColumn {
    /// The column's type ([`DataType::is_ordered_index_type`]).
    pub data_type: DataType,
    /// Whether the column admits NULL (its components carry a NULL marker).
    pub nullable: bool,
    /// Whether this column is stored in descending key order (bitwise-inverted component bytes).
    pub desc: bool,
}

impl IndexColumn {
    /// Column `c` of `def` in ascending order.
    ///
    /// # Panics
    ///
    /// Panics if `c` is out of range.
    pub fn of(def: &TableDef, c: ColumnId) -> Self {
        Self::of_ordered(def, c, false)
    }

    /// Column `c` of `def` with explicit `desc` ordering (`true` for descending).
    ///
    /// # Panics
    ///
    /// Panics if `c` is out of range.
    pub fn of_ordered(def: &TableDef, c: ColumnId, desc: bool) -> Self {
        let col = &def.columns[c.index()];
        Self {
            data_type: col.data_type,
            nullable: col.nullable,
            desc,
        }
    }

    /// Whether entries of an index containing this column carry a post-tuple, pre-`RowId`
    /// lossless `(months, days)` trailer (`INTERVAL` and `INTERVAL[]`; `docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn has_lossless_trailer(self) -> bool {
        matches!(
            self.data_type,
            DataType::Interval | DataType::Array(crate::types::ArrayElemType::Interval)
        )
    }
}

/// An encoded key: the memcomparable encoding of one value per key column (docs/internals/storage-and-wal.md).
/// Byte order equals tuple order under `Value`'s order for keys of one table.
///
/// A key of at most [`Key::INLINE`] bytes is held inline, without an allocation; a longer one
/// is one shared allocation that clones share. Equality, hashing and order are those of the
/// bytes, whichever form holds them.
#[derive(Clone)]
pub struct Key(Repr);

#[derive(Clone)]
enum Repr {
    Inline { len: u8, bytes: [u8; Key::INLINE] },
    Shared(Arc<[u8]>),
}

impl PartialEq for Key {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for Key {}

impl core::hash::Hash for Key {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.bytes().hash(state);
    }
}

impl Ord for Key {
    /// Byte order (docs/internals/storage-and-wal.md). Keys of eight bytes or more compare their first eight as one
    /// big-endian integer first (an `Int64` key in one comparison, since ordered maps of keys
    /// compare many times per lookup), then the rest.
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        let (a, b) = (self.bytes(), other.bytes());
        if let (Some(x), Some(y)) = (a.first_chunk::<8>(), b.first_chunk::<8>()) {
            let o = u64::from_be_bytes(*x).cmp(&u64::from_be_bytes(*y));
            if o.is_ne() {
                return o;
            }
            return a[8..].cmp(&b[8..]);
        }
        a.cmp(b)
    }
}

impl PartialOrd for Key {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Key {
    /// The longest key held inline (a `Key` is then 24 bytes, as the shared form's fat
    /// pointer plus its tag; an `Int64`, `Date` or `Timestamp` key, a composite of two, and an
    /// index entry of one fixed-width column fit).
    pub const INLINE: usize = 22;

    #[inline]
    fn new(bytes: &[u8]) -> Key {
        if bytes.len() <= Self::INLINE {
            let mut inline = [0; Self::INLINE];
            inline[..bytes.len()].copy_from_slice(bytes);
            Key(Repr::Inline {
                len: u8::try_from(bytes.len()).expect("an inline length"),
                bytes: inline,
            })
        } else {
            Key(Repr::Shared(Arc::from(bytes)))
        }
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Repr::Shared(b) => b,
        }
    }

    /// The key of `values`, one per entry of `types` (the key columns' types, in key order).
    ///
    /// # Errors
    ///
    /// `ArityMismatch` unless `values.len() == types.len()`; `NullViolation` for NULL and
    /// `TypeMismatch` for a value its type does not admit (or a type that is no key type,
    /// [`DataType::is_key_type`]). Both name the component's **position** as the column
    /// (`ColumnId::new(i)` for component `i`); the `TableDef` form names the key column.
    pub fn encode_typed(types: &[DataType], values: &[Value]) -> Result<Key> {
        if values.len() != types.len() {
            return Err(Error::ArityMismatch {
                expected: types.len(),
                actual: values.len(),
            });
        }
        Key::encode_checked(types.iter().copied(), values)
    }

    /// [`Key::encode_typed`] over the key columns' types as an iterator (no vector of them),
    /// encoded through a stack buffer into one allocation (avoiding separate allocations for the
    /// type vector, byte vector, and `Arc` on point reads).
    fn encode_checked(types: impl Iterator<Item = DataType>, values: &[Value]) -> Result<Key> {
        let mut out = KeyBuf::new();
        for (i, (t, v)) in types.zip(values).enumerate() {
            let column = ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX));
            if matches!(v, Value::Null) {
                return Err(Error::NullViolation { column });
            }
            if !t.is_key_type() || !t.admits(v) {
                return Err(Error::TypeMismatch { column });
            }
            push_component(&mut out, t, v);
        }
        Ok(out.into_key())
    }

    /// The key's values for the key columns' `types`; `None` if the bytes are not exactly the
    /// encoding of one value of each type (corruption reporting). Total: never panics.
    pub fn decode_typed(&self, types: &[DataType]) -> Option<Vec<Value>> {
        let mut rest: &[u8] = self.bytes();
        let mut out = Vec::with_capacity(types.len());
        for &t in types {
            let (v, tail) = decode_component(rest, t)?;
            out.push(v);
            rest = tail;
        }
        rest.is_empty().then_some(out)
    }

    /// The key of `values`, one per key column of `def` (in key order).
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `def` has no primary key; `ArityMismatch` unless
    /// `values.len() == def.primary_key.len()`; `TypeMismatch` (naming the key column) for a value
    /// its column's type does not admit; `NullViolation` (naming it) for NULL.
    pub fn encode(def: &TableDef, values: &[Value]) -> Result<Key> {
        if def.primary_key.is_empty() {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!("table {:?} has no primary key", def.name),
            });
        }
        if values.len() != def.primary_key.len() {
            return Err(Error::ArityMismatch {
                expected: def.primary_key.len(),
                actual: values.len(),
            });
        }
        let types = def
            .primary_key
            .iter()
            .map(|c| def.columns[c.index()].data_type);
        Key::encode_checked(types, values).map_err(|e| key_column_error(def, e))
    }

    /// The key of a row that passed `TableDef::check_row` (no checks beyond `debug_assert`s), or
    /// `None` if `def` has no primary key.
    ///
    /// # Panics
    ///
    /// Panics if the row is shorter than a key column's slot, or for a key slot that holds no
    /// key value (`NULL`, `Float64`, `Json`).
    pub fn of_row(def: &TableDef, row: &Row) -> Option<Key> {
        if def.primary_key.is_empty() {
            return None;
        }
        let values = row.values();
        let mut out = KeyBuf::new();
        for c in &def.primary_key {
            let t = def.columns[c.index()].data_type;
            let v = &values[c.index()];
            debug_assert!(t.admits(v), "key column {c} holds {v:?}");
            push_component(&mut out, t, v);
        }
        Some(out.into_key())
    }

    /// Exact encoded byte length of `Key::of_row(def, row)` without allocating (`0` if `def` has
    /// no primary key).
    pub fn encoded_row_key_len(def: &TableDef, row: &Row) -> usize {
        if def.primary_key.is_empty() {
            return 0;
        }
        let values = row.values();
        let mut total = 0usize;
        for c in &def.primary_key {
            let t = def.columns[c.index()].data_type;
            total = total.saturating_add(encoded_component_len(t, &values[c.index()]));
        }
        total
    }

    /// Checks that the encoded ordered-index entry for `(cols, tuple)` (including any post-tuple
    /// lossless trailer and the 8-byte `RowId` suffix) does not exceed [`MAX_ENCODED_KEY_BYTES`],
    /// without allocating.
    pub fn check_index_entry_len(cols: &[IndexColumn], tuple: &[Value]) -> Result<()> {
        let mut total = ROW_SUFFIX;
        for (c, v) in cols.iter().zip(tuple) {
            if matches!(v, Value::Null) {
                total = total.saturating_add(1);
                continue;
            }
            if c.nullable {
                total = total.saturating_add(1);
            }
            total = total.saturating_add(encoded_component_len(c.data_type, v));
            total = total.saturating_add(lossless_trailer_len(c.data_type, v));
        }
        check_encoded_key_len(total)
    }

    /// Whether entries over `cols` append a post-tuple, pre-`RowId` lossless trailer
    /// (`INTERVAL` or `INTERVAL[]`; `docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub fn cols_have_lossless_trailer(cols: &[IndexColumn]) -> bool {
        cols.iter().any(|c| c.has_lossless_trailer())
    }

    /// The key's values, one per key column of `def`; `None` if `def` has no primary key or the
    /// bytes are not a key of `def` (corruption reporting).
    pub fn decode(&self, def: &TableDef) -> Option<Vec<Value>> {
        if def.primary_key.is_empty() {
            return None;
        }
        self.decode_typed(&def.key_types())
    }

    /// The ordered-index entry of `tuple` (one value per entry of `cols`) for row `row`:
    /// the sort-key tuple's encoding, an optional lossless `(months, days)` trailer when
    /// [`Self::cols_have_lossless_trailer`] is true, then `row.sequence` big-endian
    /// (ADR-0029 decision 2, `docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// `ArityMismatch` unless `tuple.len() == cols.len()`; `NullViolation` for NULL in a NOT
    /// NULL column and `TypeMismatch` for a value its column does not admit (or a column type
    /// that is no ordered-index type), naming the component's position as the column.
    pub fn encode_index(cols: &[IndexColumn], tuple: &[Value], row: RowId) -> Result<Key> {
        if tuple.len() != cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: tuple.len(),
            });
        }
        let mut out = KeyBuf::new();
        push_index_tuple(&mut out, cols, tuple)?;
        if Self::cols_have_lossless_trailer(cols) {
            push_index_lossless_trailer(&mut out, cols, tuple);
        }
        out.extend_from_slice(&row.sequence.to_be_bytes());
        Ok(out.into_key())
    }

    /// Appends the encoded ordered-index entry of `(tuple, row)` directly into `dst`, avoiding a
    /// per-row heap allocation during bulk index backfills.
    pub fn encode_index_into(
        cols: &[IndexColumn],
        tuple: &[Value],
        row: RowId,
        dst: &mut Vec<u8>,
    ) -> Result<()> {
        if tuple.len() != cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: tuple.len(),
            });
        }
        let mut out = KeyBuf::new();
        push_index_tuple(&mut out, cols, tuple)?;
        if Self::cols_have_lossless_trailer(cols) {
            push_index_lossless_trailer(&mut out, cols, tuple);
        }
        out.extend_from_slice(&row.sequence.to_be_bytes());
        match &out.heap {
            Some(h) => dst.extend_from_slice(h),
            None => dst.extend_from_slice(&out.stack[..out.len]),
        }
        Ok(())
    }

    /// Bulk-encodes a batch of all-`Int64` ordered-index rows directly from typed column slices
    /// into a contiguous byte arena `dst` and `(offset, len, owner_seq)` `entries` vector with
    /// zero per-row `Value` or heap allocations. Returns the total encoded bytes appended.
    pub fn encode_int64_index_batch(
        cols: &[IndexColumn],
        slices: &[(&[i64], &[bool])],
        row_ids: &[RowId],
        dst: &mut Vec<u8>,
        entries: &mut Vec<(u32, u32, u64)>,
    ) -> Result<usize> {
        if slices.len() != cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: slices.len(),
            });
        }
        debug_assert!(cols.iter().all(|c| c.data_type == DataType::Int64));
        let start_bytes = dst.len();
        entries.reserve(row_ids.len());
        let per_row_est = cols.len() * 9 + 8;
        dst.reserve(row_ids.len().saturating_mul(per_row_est));
        for (j, id) in row_ids.iter().enumerate() {
            let off = u32::try_from(dst.len()).map_err(|_| Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: "backfill key arena exceeds 4 GiB".to_owned(),
            })?;
            for (c_idx, (c, &(vals, valid))) in cols.iter().zip(slices).enumerate() {
                let comp_start = dst.len();
                if !valid[j] {
                    if !c.nullable {
                        return Err(Error::NullViolation {
                            column: ColumnId::new(u16::try_from(c_idx).unwrap_or(u16::MAX)),
                        });
                    }
                    dst.push(if c.desc { !NULL_MARK } else { NULL_MARK });
                    continue;
                }
                if c.nullable {
                    dst.push(PRESENT);
                }
                let enc = (u64::from_ne_bytes(vals[j].to_ne_bytes()) ^ SIGN).to_be_bytes();
                dst.extend_from_slice(&enc);
                if c.desc {
                    for b in &mut dst[comp_start..] {
                        *b = !*b;
                    }
                }
            }
            dst.extend_from_slice(&id.sequence.to_be_bytes());
            let len = dst.len() - off as usize;
            check_encoded_key_len(len)?;
            entries.push((off, len as u32, id.sequence));
        }
        Ok(dst.len() - start_bytes)
    }

    /// The encoding of a tuple prefix of an ordered index (`tuple.len() <= cols.len()`; the
    /// empty prefix is the empty key): a probe's or a range bound's bytes. Every entry whose
    /// tuple extends `tuple` starts with them.
    ///
    /// # Errors
    ///
    /// As [`Key::encode_index`], and `ArityMismatch` for a prefix longer than `cols`.
    pub fn encode_index_prefix(cols: &[IndexColumn], tuple: &[Value]) -> Result<Key> {
        if tuple.len() > cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: tuple.len(),
            });
        }
        let mut out = KeyBuf::new();
        push_index_tuple(&mut out, cols, tuple)?;
        Ok(out.into_key())
    }

    /// The tuple and the row of an ordered-index entry of `cols`; `None` unless the bytes are
    /// exactly one entry (corruption reporting). Total: never panics.
    pub fn decode_index(&self, cols: &[IndexColumn]) -> Option<(Vec<Value>, RowId)> {
        if !Self::cols_have_lossless_trailer(cols) {
            let mut rest: &[u8] = self.bytes();
            let mut out = Vec::with_capacity(cols.len());
            for c in cols {
                let (v, tail) = decode_index_component(rest, *c)?;
                out.push(v);
                rest = tail;
            }
            let suffix: [u8; ROW_SUFFIX] = rest.try_into().ok()?;
            return Some((out, RowId::new(u64::from_be_bytes(suffix))));
        }

        let mut rest: &[u8] = self.bytes();
        let mut slots = Vec::with_capacity(cols.len());
        for c in cols {
            let (slot, tail) = decode_index_sort_slot(rest, *c)?;
            slots.push(slot);
            rest = tail;
        }
        let mut out = Vec::with_capacity(cols.len());
        for slot in slots {
            let v = match slot {
                DecodedSortSlot::Ready(v) => v,
                DecodedSortSlot::IntervalSpan(span) => {
                    let (m_bytes, tail) = rest.split_first_chunk::<4>()?;
                    let (d_bytes, tail) = tail.split_first_chunk::<4>()?;
                    rest = tail;
                    let months = i32::from_be_bytes(*m_bytes);
                    let days = i32::from_be_bytes(*d_bytes);
                    let iv = crate::types::Interval::from_span_and_months_days(span, months, days)?;
                    Value::Interval(iv)
                }
                DecodedSortSlot::IntervalArray(parts) => {
                    let arr = parts.finish_with_trailer(&mut rest)?;
                    Value::Array(arr)
                }
            };
            out.push(v);
        }
        let suffix: [u8; ROW_SUFFIX] = rest.try_into().ok()?;
        Some((out, RowId::new(u64::from_be_bytes(suffix))))
    }

    /// The tuple prefix of an ordered index of `cols` that the bytes encode exactly (a range
    /// bound's, as [`Key::encode_index_prefix`] writes it); `None` when they do not.
    pub fn decode_index_prefix(&self, cols: &[IndexColumn]) -> Option<Vec<Value>> {
        let mut rest: &[u8] = self.bytes();
        let mut out = Vec::new();
        for c in cols {
            if rest.is_empty() {
                break;
            }
            let (v, tail) = decode_index_component(rest, *c)?;
            out.push(v);
            rest = tail;
        }
        rest.is_empty().then_some(out)
    }

    /// The bytes of an ordered-index entry without its `RowId` suffix (the Bloom filter key,
    /// ADR-0029 decision 3). The whole key if it is shorter than the suffix.
    ///
    /// For indexes with a lossless trailer ([`Self::cols_have_lossless_trailer`]), this slice
    /// includes the trailer; callers comparing logical sort-key equality (such as uniqueness
    /// validation) must use [`Self::index_sort_prefix`].
    pub fn index_prefix(&self) -> &[u8] {
        let b = self.bytes();
        &b[..b.len().saturating_sub(ROW_SUFFIX)]
    }

    /// The sort-key tuple prefix of an ordered-index entry of `cols` (excluding any post-tuple
    /// lossless trailer and the trailing 8-byte `RowId` suffix; `docs/internals/sql-and-types.md`).
    ///
    /// O(1) when `!Self::cols_have_lossless_trailer(cols)`. Returns `None` if the bytes do not
    /// begin with a valid sort-key tuple for `cols` followed by at least `ROW_SUFFIX` bytes.
    pub fn index_sort_prefix(&self, cols: &[IndexColumn]) -> Option<&[u8]> {
        let b = self.bytes();
        if !Self::cols_have_lossless_trailer(cols) {
            return b.len().checked_sub(ROW_SUFFIX).map(|n| &b[..n]);
        }
        let mut rest = b;
        for c in cols {
            let (_, tail) = decode_index_sort_slot(rest, *c)?;
            rest = tail;
        }
        let sort_len = b.len() - rest.len();
        (rest.len() >= ROW_SUFFIX).then_some(&b[..sort_len])
    }

    /// For messages: [`Key::display_typed`] with `def`'s key types.
    pub fn display(&self, def: &TableDef) -> String {
        self.display_typed(&def.key_types())
    }

    /// The encoded bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes()
    }

    /// A key from stored bytes (key-tree entries); validity is checked by
    /// [`Key::decode_typed`] where needed.
    pub fn from_bytes(bytes: &[u8]) -> Key {
        Key::new(bytes)
    }

    /// The shortest byte string above every string that starts with this key's bytes: the
    /// bytes without their trailing `0xFF`s, with the last remaining byte incremented. `None`
    /// if the bytes are all `0xFF` (or empty): no string is above all their extensions.
    pub fn succ(&self) -> Option<Key> {
        let b = self.bytes();
        let keep = b.iter().rposition(|&b| b != 0xFF)?;
        if keep < Self::INLINE {
            let mut inline = [0u8; Self::INLINE];
            let len = succ_bytes_into(b, &mut inline)?;
            return Some(Key(Repr::Inline {
                len: u8::try_from(len).expect("an inline length"),
                bytes: inline,
            }));
        }
        let mut out = b[..=keep].to_vec();
        out[keep] += 1;
        Some(Key::new(&out))
    }

    /// For messages: the decoded tuple for `types` (one value bare, several in parentheses,
    /// each as [`Value::literal_text`]), or the hex bytes if the key does not decode.
    pub fn display_typed(&self, types: &[DataType]) -> String {
        match self.decode_typed(types) {
            Some(values) if values.len() == 1 => values[0].literal_text(),
            Some(values) => {
                let parts: Vec<String> = values.iter().map(Value::literal_text).collect();
                format!("({})", parts.join(", "))
            }
            None => format!("key {}", hex(self.bytes())),
        }
    }
}

/// An error of [`Key::encode_typed`] (naming a component's position) naming `def`'s key column
/// at that position instead.
pub(crate) fn key_column_error(def: &TableDef, e: Error) -> Error {
    let column = |c: ColumnId| def.primary_key.get(c.index()).copied().unwrap_or(c);
    match e {
        Error::TypeMismatch { column: c } => Error::TypeMismatch { column: column(c) },
        Error::NullViolation { column: c } => Error::NullViolation { column: column(c) },
        e => e,
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({})", hex(self.bytes()))
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Key bytes being encoded: on the stack up to [`KeyBuf::STACK`] bytes (every key of
/// fixed-width components up to eight of them, and short texts), so that the key costs at
/// most one allocation (its `Arc`, none for an inline key); longer keys spill to a vector.
struct KeyBuf {
    stack: [u8; KeyBuf::STACK],
    len: usize,
    heap: Option<Vec<u8>>,
}

impl KeyBuf {
    const STACK: usize = 64;

    fn new() -> Self {
        Self {
            stack: [0; Self::STACK],
            len: 0,
            heap: None,
        }
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if let Some(heap) = &mut self.heap {
            heap.extend_from_slice(bytes);
        } else if self.len + bytes.len() <= Self::STACK {
            self.stack[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            let mut heap = Vec::with_capacity(2 * (self.len + bytes.len()));
            heap.extend_from_slice(&self.stack[..self.len]);
            heap.extend_from_slice(bytes);
            self.heap = Some(heap);
        }
    }

    fn len(&self) -> usize {
        match &self.heap {
            Some(heap) => heap.len(),
            None => self.len,
        }
    }

    fn invert_from(&mut self, start: usize) {
        let slice = match &mut self.heap {
            Some(heap) => &mut heap[start..],
            None => &mut self.stack[start..self.len],
        };
        for b in slice {
            *b = !*b;
        }
    }

    fn push(&mut self, b: u8) {
        self.extend_from_slice(&[b]);
    }

    fn into_key(self) -> Key {
        match self.heap {
            Some(heap) => Key::new(&heap),
            None => Key::new(&self.stack[..self.len]),
        }
    }
}

/// Exact encoded byte length of one non-NULL key component (`docs/internals/storage-and-wal.md`).
#[inline]
fn encoded_component_len(t: DataType, v: &Value) -> usize {
    match v.physical_for(t) {
        Physical::I16(_) => 2,
        Physical::I32(_) | Physical::F32(_) => 4,
        Physical::I64(_) | Physical::F64(_) => 8,
        Physical::I128(_) | Physical::Interval(_) => 16,
        Physical::Bool(_) => 1,
        Physical::Text(s) => {
            let bytes = s.as_bytes();
            let nuls = bytes.iter().filter(|&&b| b == 0).count();
            bytes.len().saturating_add(nuls).saturating_add(2)
        }
        Physical::Array(arr) => {
            let mut tmp = Vec::with_capacity(arr.byte_len().saturating_add(16));
            crate::array_val::encode_array_key(&mut tmp, arr);
            tmp.len()
        }
        Physical::Null | Physical::Json(_) | Physical::Bytes(_) => 0,
    }
}

/// Exact byte length of the post-tuple lossless trailer contributed by one non-NULL ordered-index
/// component (`8` bytes for `Interval`, `8 * non_null_elems` for `Interval[]`, `0` otherwise;
/// `docs/internals/sql-and-types.md`).
#[inline]
fn lossless_trailer_len(t: DataType, v: &Value) -> usize {
    match v.physical_for(t) {
        Physical::Interval(_) => 8,
        Physical::Array(arr) => crate::array_val::array_interval_trailer_len(arr),
        _ => 0,
    }
}

/// Appends the unflipped post-tuple lossless `(months: i32 BE, days: i32 BE)` trailer for every
/// non-NULL `Interval` or `Interval[]` element in `tuple` (`docs/internals/sql-and-types.md`).
fn push_index_lossless_trailer(out: &mut KeyBuf, cols: &[IndexColumn], tuple: &[Value]) {
    for (c, v) in cols.iter().zip(tuple) {
        if !c.has_lossless_trailer() || matches!(v, Value::Null) {
            continue;
        }
        match v.physical_for(c.data_type) {
            Physical::Interval(iv) => {
                out.extend_from_slice(&iv.months().to_be_bytes());
                out.extend_from_slice(&iv.days().to_be_bytes());
            }
            Physical::Array(arr) => {
                crate::array_val::push_array_interval_trailer(arr, |chunk| {
                    out.extend_from_slice(chunk);
                });
            }
            _ => {}
        }
    }
}

/// The sign-bit flip of the `I16` encoding.
const SIGN16: u16 = 1 << 15;
/// The sign-bit flip of the `I32` / `F32` encoding.
const SIGN32: u32 = 1 << 31;

/// Writes the shortest byte successor of `b` into `out` (`out.len() >= b.len()`) and returns its
/// length, or `None` if `b` is empty or all `0xFF`.
pub(crate) fn succ_bytes_into(b: &[u8], out: &mut [u8]) -> Option<usize> {
    let keep = b.iter().rposition(|&x| x != 0xFF)?;
    out[..=keep].copy_from_slice(&b[..=keep]);
    out[keep] += 1;
    Some(keep + 1)
}

/// Appends the prefix-free, order-preserving NUL-escaped encoding of raw `bytes` (each `0x00`
/// becomes `0x00 0xFF`, terminated by `0x00 0x00`; `docs/internals/storage-and-wal.md`) into `out` (`out.len() >= 2*bytes.len() + 2`),
/// returning the written byte count.
#[cfg(kani)]
pub(crate) fn encode_text_bytes_into(bytes: &[u8], out: &mut [u8]) -> usize {
    let mut len = 0usize;
    push_text_bytes_with(bytes, |chunk| {
        let mut i = 0;
        while i < chunk.len() {
            out[len] = chunk[i];
            len += 1;
            i += 1;
        }
    });
    len
}

#[inline]
fn find_nul(bytes: &[u8]) -> Option<usize> {
    #[cfg(kani)]
    {
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0 {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(kani))]
    {
        bytes.iter().position(|&b| b == 0)
    }
}

fn push_text_bytes_with(mut rest: &[u8], mut push_slice: impl FnMut(&[u8])) {
    // Runs between NULs whole, each NUL followed by its escape.
    while let Some(at) = find_nul(rest) {
        push_slice(&rest[..=at]);
        push_slice(&[ESCAPE]);
        rest = &rest[at + 1..];
    }
    push_slice(rest);
    push_slice(&[0, TERMINATOR]);
}

fn push_text_bytes(out: &mut KeyBuf, rest: &[u8]) {
    push_text_bytes_with(rest, |chunk| out.extend_from_slice(chunk));
}

/// Appends the encoding of one key component of type `t`.
///
/// # Panics
///
/// Panics for a value that cannot be a key component (`NULL`, `Float32`, `Float64`, `Json`).
fn push_component(out: &mut KeyBuf, t: DataType, v: &Value) {
    match v.physical_for(t) {
        Physical::I16(n) => {
            out.extend_from_slice(&(u16::from_ne_bytes(n.to_ne_bytes()) ^ SIGN16).to_be_bytes());
        }
        Physical::I32(n) => {
            out.extend_from_slice(&(u32::from_ne_bytes(n.to_ne_bytes()) ^ SIGN32).to_be_bytes());
        }
        Physical::I64(n) => {
            out.extend_from_slice(&(u64::from_ne_bytes(n.to_ne_bytes()) ^ SIGN).to_be_bytes());
        }
        Physical::I128(n) => {
            out.extend_from_slice(&(u128::from_ne_bytes(n.to_ne_bytes()) ^ SIGN128).to_be_bytes());
        }
        Physical::Bool(b) => out.push(u8::from(b)),
        Physical::Text(s) => push_text_bytes(out, s.as_bytes()),
        Physical::Null
        | Physical::Interval(_)
        | Physical::F32(_)
        | Physical::F64(_)
        | Physical::Json(_)
        | Physical::Bytes(_)
        | Physical::Array(_) => {
            panic!("{v:?} cannot be a key component (docs/internals/storage-and-wal.md)")
        }
    }
}

/// Appends the encoding of an ordered-index tuple (prefix) over `cols`, checking each value.
fn push_index_tuple(out: &mut KeyBuf, cols: &[IndexColumn], tuple: &[Value]) -> Result<()> {
    for (i, (c, v)) in cols.iter().zip(tuple).enumerate() {
        let column = ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX));
        let start = out.len();
        if matches!(v, Value::Null) {
            if !c.nullable {
                return Err(Error::NullViolation { column });
            }
            out.push(NULL_MARK);
            if c.desc {
                out.invert_from(start);
            }
            continue;
        }
        if !c.data_type.is_ordered_index_type() || !c.data_type.admits(v) {
            return Err(Error::TypeMismatch { column });
        }
        if c.nullable {
            out.push(PRESENT);
        }
        match v.physical_for(c.data_type) {
            Physical::F32(f) => out.extend_from_slice(&float32_bits(f.get()).to_be_bytes()),
            Physical::F64(f) => out.extend_from_slice(&float_bits(f.get()).to_be_bytes()),
            Physical::Interval(iv) => {
                let raw = u128::from_ne_bytes(iv.span_micros().to_ne_bytes()) ^ SIGN128;
                out.extend_from_slice(&raw.to_be_bytes());
            }
            Physical::Array(arr) => {
                let mut tmp = Vec::with_capacity(arr.byte_len().saturating_add(16));
                crate::array_val::encode_array_key(&mut tmp, arr);
                out.extend_from_slice(&tmp);
            }
            _ => push_component(out, c.data_type, v),
        }
        if c.desc {
            out.invert_from(start);
        }
    }
    Ok(())
}

/// The order-preserving bits of a canonical `f32`: the sign bit flipped for a non-negative
/// value, every bit flipped for a negative one.
pub(crate) fn float32_bits(f: f32) -> u32 {
    let bits = f.to_bits();
    if bits & SIGN32 == 0 {
        bits ^ SIGN32
    } else {
        !bits
    }
}

/// Inverse of [`float32_bits`], rejecting non-canonical encodings (`-0.0`, non-canonical NaN).
pub(crate) fn unfloat32_bits(enc: u32) -> Option<crate::value::F32> {
    let bits = if enc & SIGN32 == 0 {
        !enc
    } else {
        enc ^ SIGN32
    };
    let f = crate::value::F32::new(f32::from_bits(bits));
    (f.get().to_bits() == bits).then_some(f)
}

/// The order-preserving bits of a canonical float: the sign bit flipped for a non-negative
/// value, every bit flipped for a negative one.
pub(crate) fn float_bits(f: f64) -> u64 {
    let bits = f.to_bits();
    if bits & SIGN == 0 { bits ^ SIGN } else { !bits }
}

/// Inverse of [`float_bits`], rejecting non-canonical encodings (`-0.0`, non-canonical NaN).
pub(crate) fn unfloat_bits(enc: u64) -> Option<crate::value::F64> {
    let bits = if enc & SIGN == 0 { !enc } else { enc ^ SIGN };
    let f = crate::value::F64::new(f64::from_bits(bits));
    // Canonical only (one NaN, no -0.0): a round trip must give the same bytes.
    (f.get().to_bits() == bits).then_some(f)
}

/// Partially decoded sort-key slot before applying the post-tuple lossless trailer.
enum DecodedSortSlot {
    Ready(Value),
    IntervalSpan(i128),
    IntervalArray(crate::array_val::IntervalArraySortParts),
}

/// Decodes the sort-key portion of one ordered-index column `c` from the front of `bytes`.
///
/// For `INTERVAL` and `INTERVAL[]`, preserves the raw comparison `span`s so [`Key::decode_index`]
/// can apply the post-tuple `(months, days)` lossless trailer (`docs/internals/sql-and-types.md`).
fn decode_index_sort_slot(bytes: &[u8], c: IndexColumn) -> Option<(DecodedSortSlot, &[u8])> {
    let flip = if c.desc { 0xFF } else { 0x00 };
    let bytes = if c.nullable {
        let (&first, rest) = bytes.split_first()?;
        match first ^ flip {
            NULL_MARK => return Some((DecodedSortSlot::Ready(Value::Null), rest)),
            PRESENT => rest,
            _ => return None,
        }
    } else {
        bytes
    };
    if c.data_type == DataType::Interval {
        let (head, rest) = bytes.split_first_chunk::<16>()?;
        let mask = if c.desc { u128::MAX } else { 0 };
        let raw = (u128::from_be_bytes(*head) ^ mask) ^ SIGN128;
        let span = i128::from_ne_bytes(raw.to_ne_bytes());
        return Some((DecodedSortSlot::IntervalSpan(span), rest));
    }
    if c.data_type == DataType::Array(crate::types::ArrayElemType::Interval) {
        let (parts, rest) = crate::array_val::decode_interval_array_sort_xor(bytes, flip)?;
        return Some((DecodedSortSlot::IntervalArray(parts), rest));
    }
    let (v, rest) = decode_non_null_index_component(bytes, c, flip)?;
    Some((DecodedSortSlot::Ready(v), rest))
}

/// Decodes one component of ordered-index column `c` from the front of `bytes`.
///
/// For `INTERVAL` and `INTERVAL[]` prefixes without a lossless trailer, reconstructs canonical
/// intervals preserving `span_micros` (`docs/internals/sql-and-types.md`).
fn decode_index_component(bytes: &[u8], c: IndexColumn) -> Option<(Value, &[u8])> {
    let flip = if c.desc { 0xFF } else { 0x00 };
    let bytes = if c.nullable {
        let (&first, rest) = bytes.split_first()?;
        match first ^ flip {
            NULL_MARK => return Some((Value::Null, rest)),
            PRESENT => rest,
            _ => return None,
        }
    } else {
        bytes
    };
    decode_non_null_index_component(bytes, c, flip)
}

fn decode_non_null_index_component(
    bytes: &[u8],
    c: IndexColumn,
    flip: u8,
) -> Option<(Value, &[u8])> {
    if c.data_type.physical() == PhysicalType::F32 {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        let raw_enc = u32::from_be_bytes(*head);
        let enc = if c.desc { !raw_enc } else { raw_enc };
        let f = unfloat32_bits(enc)?;
        return Some((Value::from_physical(c.data_type, Physical::F32(f)), rest));
    }
    if c.data_type.physical() == PhysicalType::F64 {
        let (head, rest) = bytes.split_first_chunk::<8>()?;
        let raw_enc = u64::from_be_bytes(*head);
        let enc = if c.desc { !raw_enc } else { raw_enc };
        let f = unfloat_bits(enc)?;
        return Some((Value::from_physical(c.data_type, Physical::F64(f)), rest));
    }
    if c.data_type == DataType::Interval {
        let (head, rest) = bytes.split_first_chunk::<16>()?;
        let mask = if c.desc { u128::MAX } else { 0 };
        let raw = (u128::from_be_bytes(*head) ^ mask) ^ SIGN128;
        let span = i128::from_ne_bytes(raw.to_ne_bytes());
        let iv = crate::types::Interval::from_span_micros_canonical(span)?;
        return Some((Value::Interval(iv), rest));
    }
    if let DataType::Array(elem) = c.data_type {
        let (arr, rest) = crate::array_val::decode_array_key_xor(bytes, elem, flip)?;
        return Some((Value::Array(arr), rest));
    }
    if !c.data_type.is_key_type() {
        return None;
    }
    decode_component_xor(bytes, c.data_type, flip)
}

/// Decodes one component of type `t` from the front of `bytes`: the value and the rest.
fn decode_component(bytes: &[u8], t: DataType) -> Option<(Value, &[u8])> {
    decode_component_xor(bytes, t, 0)
}

/// Decodes one component of type `t` with each encoded byte XORed by `flip` (`0x00` for ASC,
/// `0xFF` for DESC).
fn decode_component_xor(bytes: &[u8], t: DataType, flip: u8) -> Option<(Value, &[u8])> {
    match t.physical() {
        PhysicalType::I16 => {
            let (head, rest) = bytes.split_first_chunk::<2>()?;
            let mask = if flip != 0 { u16::MAX } else { 0 };
            let raw = (u16::from_be_bytes(*head) ^ mask) ^ SIGN16;
            let v =
                Value::try_from_physical(t, Physical::I16(i16::from_ne_bytes(raw.to_ne_bytes())))?;
            Some((v, rest))
        }
        PhysicalType::I32 => {
            let (head, rest) = bytes.split_first_chunk::<4>()?;
            let mask = if flip != 0 { u32::MAX } else { 0 };
            let raw = (u32::from_be_bytes(*head) ^ mask) ^ SIGN32;
            let v =
                Value::try_from_physical(t, Physical::I32(i32::from_ne_bytes(raw.to_ne_bytes())))?;
            Some((v, rest))
        }
        PhysicalType::I64 => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let mask = if flip != 0 { u64::MAX } else { 0 };
            let raw = (u64::from_be_bytes(*head) ^ mask) ^ SIGN;
            let v =
                Value::try_from_physical(t, Physical::I64(i64::from_ne_bytes(raw.to_ne_bytes())))?;
            Some((v, rest))
        }
        PhysicalType::I128 => {
            let (head, rest) = bytes.split_first_chunk::<16>()?;
            let mask = if flip != 0 { u128::MAX } else { 0 };
            let raw = (u128::from_be_bytes(*head) ^ mask) ^ SIGN128;
            let v = Value::try_from_physical(
                t,
                Physical::I128(i128::from_ne_bytes(raw.to_ne_bytes())),
            )?;
            Some((v, rest))
        }
        PhysicalType::Bool => match *bytes.first()? ^ flip {
            0 => Some((Value::Bool(false), &bytes[1..])),
            1 => Some((Value::Bool(true), &bytes[1..])),
            _ => None,
        },
        PhysicalType::Text => {
            let mut text = Vec::new();
            let mut i = 0;
            loop {
                match *bytes.get(i)? ^ flip {
                    0 => match *bytes.get(i + 1)? ^ flip {
                        TERMINATOR => break,
                        ESCAPE => text.push(0),
                        _ => return None,
                    },
                    b => {
                        text.push(b);
                        i += 1;
                        continue;
                    }
                }
                i += 2;
            }
            let s = core::str::from_utf8(&text).ok()?;
            Some((Value::text(s), &bytes[i + 2..]))
        }
        PhysicalType::Interval
        | PhysicalType::F32
        | PhysicalType::F64
        | PhysicalType::Json
        | PhysicalType::Bytes
        | PhysicalType::Array => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::cmp::Ordering;

    use proptest::prelude::*;

    use super::*;
    use crate::types::{Date, TimestampMicros};

    /// Every primary-key [`DataType`] from the exhaustive [`DataType::all_sample_data_types`]
    /// registry (zero manual type lists).
    pub(crate) fn key_type() -> impl Strategy<Value = DataType> {
        let key_types: Vec<DataType> = DataType::all_sample_data_types()
            .into_iter()
            .filter(|dt| dt.is_key_type())
            .collect();
        proptest::sample::select(key_types)
    }

    /// A value admitted by `t` (exhaustive over all [`DataType`] variants, zero `_ =>` fallback):
    /// boundaries, colliding `Interval` spans, embedded NULs, and arbitrary seeded samples.
    pub(crate) fn key_value(t: DataType) -> BoxedStrategy<Value> {
        match t {
            DataType::Int16 => prop_oneof![Just(i16::MIN), Just(i16::MAX), -2i16..=2, any::<i16>()]
                .prop_map(Value::Int16)
                .boxed(),
            DataType::Int32 => prop_oneof![Just(i32::MIN), Just(i32::MAX), -2i32..=2, any::<i32>()]
                .prop_map(Value::Int32)
                .boxed(),
            DataType::Int64 => prop_oneof![Just(i64::MIN), Just(i64::MAX), -2i64..=2, any::<i64>()]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Float32 => prop_oneof![
                Just(0.0f32),
                Just(-0.0),
                Just(f32::INFINITY),
                Just(f32::NEG_INFINITY),
                Just(f32::NAN),
                Just(f32::MIN_POSITIVE / 2.0),
                Just(-f32::MIN_POSITIVE / 2.0),
                Just(f32::MAX),
                Just(f32::MIN),
                (-3i16..=3).prop_map(f32::from),
                any::<f32>(),
            ]
            .prop_map(Value::float32)
            .boxed(),
            DataType::Float64 => prop_oneof![
                Just(0.0f64),
                Just(-0.0),
                Just(f64::INFINITY),
                Just(f64::NEG_INFINITY),
                Just(f64::NAN),
                Just(f64::MIN_POSITIVE / 2.0),
                Just(-f64::MIN_POSITIVE / 2.0),
                Just(f64::MAX),
                Just(f64::MIN),
                (-3i32..=3).prop_map(f64::from),
                any::<f64>(),
            ]
            .prop_map(Value::float)
            .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Decimal { precision, scale } => {
                let max = 10i128.pow(u32::from(precision)) - 1;
                prop_oneof![Just(-max), Just(max), -150i128..=150, -max..=max]
                    .prop_map(move |u| Value::decimal(u, scale).unwrap())
                    .boxed()
            }
            DataType::Date => prop_oneof![
                Just(Date::MIN.days()),
                Just(Date::MAX.days()),
                -2i32..=2,
                Date::MIN.days()..=Date::MAX.days()
            ]
            .prop_map(|d| Value::date_days(d).unwrap())
            .boxed(),
            DataType::Timestamp => prop_oneof![
                Just(TimestampMicros::MIN.micros()),
                Just(TimestampMicros::MAX.micros()),
                -2i64..=2,
                TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros()
            ]
            .prop_map(|us| Value::timestamp_micros(us).unwrap())
            .boxed(),
            DataType::Timestamptz => prop_oneof![
                Just(TimestampMicros::MIN.micros()),
                Just(TimestampMicros::MAX.micros()),
                -2i64..=2,
                TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros()
            ]
            .prop_map(|us| Value::timestamptz_micros(us).unwrap())
            .boxed(),
            DataType::Time => prop_oneof![
                Just(crate::types::TimeMicros::MIN.micros()),
                Just(crate::types::TimeMicros::MAX.micros()),
                0i64..=2,
                crate::types::TimeMicros::MIN.micros()..=crate::types::TimeMicros::MAX.micros()
            ]
            .prop_map(|us| Value::time_micros(us).unwrap())
            .boxed(),
            DataType::Interval => prop_oneof![
                Just(Value::interval(0, 0, 0)),
                Just(Value::interval(1, 0, 0)),
                Just(Value::interval(0, 30, 0)),
                Just(Value::interval(0, 0, 720 * 3_600_000_000)),
                Just(Value::interval(1, -30, 0)),
                Just(Value::interval(i32::MIN, i32::MIN, i64::MIN)),
                Just(Value::interval(i32::MAX, i32::MAX, i64::MAX)),
                (any::<i32>(), any::<i32>(), any::<i64>())
                    .prop_map(|(m, d, u)| Value::interval(m, d, u)),
            ]
            .boxed(),
            DataType::Uuid => any::<[u8; 16]>().prop_map(Value::Uuid).boxed(),
            DataType::Enum(id) => {
                prop_oneof![Just(i64::MIN), Just(i64::MAX), -2i64..=2, any::<i64>()]
                    .prop_map(move |ord| Value::enum_val(id, ord))
                    .boxed()
            }
            DataType::Text => prop_oneof![
                Just(String::new()),
                "[a\u{0}]{0,4}",
                "[ab\u{0}\u{1}\u{ff}\u{7ff}\u{ffff}\u{10ffff}]{0,5}",
                ".{0,6}",
            ]
            .prop_map(|s| Value::text(&s))
            .boxed(),
            DataType::Bytes | DataType::Json | DataType::Array(_) => any::<u64>()
                .prop_map(move |seed| t.sample_admitted_value_from_seed(seed))
                .boxed(),
        }
    }

    /// Key types of arity 1–4 with two tuples of each.
    fn typed_pair() -> impl Strategy<Value = (Vec<DataType>, Vec<Value>, Vec<Value>)> {
        prop::collection::vec(key_type(), 1..=4).prop_flat_map(|types| {
            let tuple = types.iter().map(|t| key_value(*t)).collect::<Vec<_>>();
            (Just(types), tuple.clone(), tuple)
        })
    }

    fn enc(types: &[DataType], values: &[Value]) -> Key {
        Key::encode_typed(types, values).unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 1024, ..rizzdb_seed::proptest_config() })]

        /// `Key`'s `Ord` (eight-byte head first) is the byte order of its bytes.
        #[test]
        fn key_order_is_byte_order(
            a in proptest::collection::vec(prop_oneof![Just(0u8), Just(0xFF), any::<u8>()], 0..20),
            b in proptest::collection::vec(prop_oneof![Just(0u8), Just(0xFF), any::<u8>()], 0..20),
        ) {
            let (ka, kb) = (Key::from_bytes(&a), Key::from_bytes(&b));
            prop_assert_eq!(ka.cmp(&kb), a.cmp(&b));
            prop_assert_eq!(ka.cmp(&ka), core::cmp::Ordering::Equal);
        }

        /// Exit 1: byte order equals tuple order; prefix encodings are byte prefixes; the
        /// encoding round-trips.
        #[test]
        fn key_order_prefix_and_round_trip((types, a, b) in typed_pair()) {
            let (ka, kb) = (enc(&types, &a), enc(&types, &b));
            prop_assert_eq!(ka.cmp(&kb), a.cmp(&b), "{:?} vs {:?}", a, b);
            prop_assert_eq!(ka == kb, a == b);
            prop_assert_eq!(ka.decode_typed(&types), Some(a.clone()));
            for k in 1..types.len() {
                let p = enc(&types[..k], &a[..k]);
                prop_assert!(ka.as_bytes().starts_with(p.as_bytes()));
                // A prefix compares with a full key as the tuple prefix does: below every
                // extension of itself, otherwise as the first `k` components.
                let expect = a[..k].cmp(&b[..k]).then(Ordering::Less);
                prop_assert_eq!(p.cmp(&kb), expect, "{:?} vs {:?}", &a[..k], b);
            }
            // The successor is above every extension and below every larger prefix.
            if let Some(s) = ka.succ() {
                prop_assert!(s > ka);
                prop_assert_eq!(s.cmp(&kb) == Ordering::Greater, b <= a);
            }
        }

        /// Decoding arbitrary bytes never panics, and whatever decodes re-encodes to the same
        /// bytes (the encoding is canonical).
        #[test]
        fn decoding_arbitrary_bytes(
            types in prop::collection::vec(key_type(), 1..=4),
            bytes in prop::collection::vec(
                prop_oneof![Just(0u8), Just(0xFF), Just(1), Just(0x80), any::<u8>()],
                0..40,
            ),
        ) {
            let key = Key::from_bytes(&bytes);
            if let Some(values) = key.decode_typed(&types) {
                prop_assert_eq!(&enc(&types, &values), &key);
            }
            let _ = key.display_typed(&types);
        }

        /// A key decoded with the wrong arity does not decode.
        #[test]
        fn decoding_needs_the_whole_key((types, a, _b) in typed_pair()) {
            let key = enc(&types, &a);
            prop_assert_eq!(key.decode_typed(&types[..types.len() - 1]), None);
            let mut longer = types.clone();
            longer.push(DataType::Bool);
            prop_assert_eq!(key.decode_typed(&longer), None);
        }
    }

    #[test]
    fn fixed_encodings() {
        let k = |types: &[DataType], values: &[Value]| enc(types, values).as_bytes().to_vec();
        assert_eq!(
            k(&[DataType::Int64], &[Value::Int64(0)]),
            [0x80, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(k(&[DataType::Int64], &[Value::Int64(i64::MAX)]), [0xFF; 8]);
        assert_eq!(k(&[DataType::Int64], &[Value::Int64(i64::MIN)]), [0; 8]);
        assert_eq!(k(&[DataType::Bool], &[Value::Bool(true)]), [1]);
        assert_eq!(k(&[DataType::Text], &[Value::text("")]), [0, 0]);
        assert_eq!(
            k(&[DataType::Text], &[Value::text("a\0b")]),
            [b'a', 0, 0xFF, b'b', 0, 0]
        );
        // `("a", n)` sorts before `("a\0", m)` for every `n`, `m` (the ADR's example).
        let t = [DataType::Text, DataType::Int64];
        let a = enc(&t, &[Value::text("a"), Value::Int64(i64::MAX)]);
        let b = enc(&t, &[Value::text("a\0"), Value::Int64(i64::MIN)]);
        assert!(a < b);
        // Negative decimals and dates order below positive ones.
        let d = DataType::decimal(12, 2).unwrap();
        assert!(
            enc(&[d], &[Value::decimal(-1, 2).unwrap()])
                < enc(&[d], &[Value::decimal(0, 2).unwrap()])
        );
        assert!(
            enc(&[DataType::Date], &[Value::date_days(-1).unwrap()])
                < enc(&[DataType::Date], &[Value::date_days(0).unwrap()])
        );
    }

    #[test]
    fn encode_errors_name_the_component() {
        let t = [DataType::Int64, DataType::Text];
        assert_eq!(
            Key::encode_typed(&t, &[Value::Int64(1)]),
            Err(Error::ArityMismatch {
                expected: 2,
                actual: 1
            })
        );
        assert_eq!(
            Key::encode_typed(&t, &[Value::Int64(1), Value::Null]),
            Err(Error::NullViolation {
                column: ColumnId::new(1)
            })
        );
        assert_eq!(
            Key::encode_typed(&t, &[Value::text("x"), Value::text("x")]),
            Err(Error::TypeMismatch {
                column: ColumnId::ZERO
            })
        );
        // Another decimal scale, a decimal beyond its precision, a non-key type.
        let d = DataType::decimal(3, 1).unwrap();
        for bad in [
            Value::decimal(1, 2).unwrap(),
            Value::decimal(1000, 1).unwrap(),
        ] {
            assert!(matches!(
                Key::encode_typed(&[d], &[bad]),
                Err(Error::TypeMismatch { .. })
            ));
        }
        assert!(matches!(
            Key::encode_typed(&[DataType::Float64], &[Value::float(1.0)]),
            Err(Error::TypeMismatch { .. })
        ));
    }

    #[test]
    fn decode_rejects_non_canonical_bytes() {
        let text = [DataType::Text];
        for bad in [&b""[..], b"a", b"a\0", b"a\0\x01", b"\xff\0\0", b"a\0\0x"] {
            assert_eq!(Key::from_bytes(bad).decode_typed(&text), None, "{bad:?}");
        }
        assert_eq!(Key::from_bytes(&[2]).decode_typed(&[DataType::Bool]), None);
        assert_eq!(
            Key::from_bytes(&[1; 7]).decode_typed(&[DataType::Int64]),
            None
        );
        // An integer out of a decimal's precision or a date's range.
        let big = enc(&[DataType::Int64], &[Value::Int64(1000)]);
        assert_eq!(big.decode_typed(&[DataType::decimal(3, 0).unwrap()]), None);
        assert_eq!(
            big.decode_typed(&[DataType::Date]),
            Some(vec![Value::date_days(1000).unwrap()])
        );
        let max = enc(&[DataType::Int64], &[Value::Int64(i64::MAX)]);
        assert_eq!(max.decode_typed(&[DataType::Date]), None);
        assert_eq!(max.decode_typed(&[DataType::Timestamp]), None);
        assert_eq!(max.decode_typed(&[DataType::Float64]), None);
    }

    #[test]
    fn successor_and_display() {
        let s = |b: &[u8]| Key::from_bytes(b).succ().map(|k| k.as_bytes().to_vec());
        assert_eq!(s(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(s(&[1, 0xFF, 0xFF]), Some(vec![2]));
        assert_eq!(s(&[0xFF; 8]), None);
        assert_eq!(s(&[]), None);
        let t = [DataType::Int64, DataType::Text];
        let k = enc(&t, &[Value::Int64(7), Value::text("a")]);
        assert_eq!(k.display_typed(&t), "(7, 'a')");
        assert_eq!(
            k.display_typed(&t[..1]),
            format!("key {}", hex(k.as_bytes()))
        );
        let d = [DataType::Date];
        assert_eq!(
            enc(&d, &[Value::date_ymd(2024, 10, 4).unwrap()]).display_typed(&d),
            "date'2024-10-04'"
        );
        assert_eq!(format!("{:?}", Key::from_bytes(&[0, 0xab])), "Key(00ab)");
        // Item 13b: inline and shared keys compare, hash and order by their bytes alone.
        let hash = |k: &Key| {
            use core::hash::{BuildHasher, BuildHasherDefault};
            BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default().hash_one(k)
        };
        for n in [0, 1, 8, Key::INLINE - 1, Key::INLINE, Key::INLINE + 1, 64] {
            let bytes: Vec<u8> = (0..n).map(|i| u8::try_from(i * 7 % 251).unwrap()).collect();
            let k = Key::from_bytes(&bytes);
            assert_eq!(k.as_bytes(), &bytes[..]);
            assert_eq!(k.clone(), k);
            assert_eq!(hash(&k), hash(&k.clone()));
            let mut longer = bytes.clone();
            longer.push(0);
            let l = Key::from_bytes(&longer);
            assert!(k < l && l > k && k != l, "{n}");
            assert_eq!(k.cmp(&l), bytes.cmp(&longer));
        }
        assert!(
            core::mem::size_of::<Key>() <= 24,
            "{}",
            core::mem::size_of::<Key>()
        );
        // A write conflict names the encoded key in hex, a row by its id.
        let conflict = |target| {
            crate::Error::WriteConflict {
                table: crate::TableId::ZERO,
                target,
            }
            .to_string()
        };
        assert_eq!(
            conflict(crate::ConflictTarget::Key(Key::from_bytes(&[0x80, 1]))),
            "write conflict in table 0 on key 8001"
        );
        assert_eq!(
            conflict(crate::ConflictTarget::Row(crate::RowId::new(5))),
            "write conflict in table 0 on row RowId(5)"
        );
    }

    #[test]
    fn encode_int64_index_batch_matches_encode_index() {
        let vals = [i64::MIN, -1, 0, 1, i64::MAX, 42];
        let row_ids: Vec<RowId> = (0..vals.len() as u64).map(RowId::new).collect();
        for nullable in [false, true] {
            for desc in [false, true] {
                let cols = [
                    IndexColumn {
                        data_type: DataType::Int64,
                        nullable,
                        desc,
                    },
                    IndexColumn {
                        data_type: DataType::Int64,
                        nullable: false,
                        desc: !desc,
                    },
                ];
                let valid0: Vec<bool> = (0..vals.len()).map(|i| !(nullable && i == 5)).collect();
                let valid1 = vec![true; vals.len()];
                let mut bytes = Vec::new();
                let mut entries = Vec::new();
                Key::encode_int64_index_batch(
                    &cols,
                    &[(&vals, &valid0), (&vals, &valid1)],
                    &row_ids,
                    &mut bytes,
                    &mut entries,
                )
                .unwrap();
                assert_eq!(entries.len(), vals.len());
                for (i, &(off, len, seq)) in entries.iter().enumerate() {
                    let v0 = if valid0[i] {
                        Value::Int64(vals[i])
                    } else {
                        Value::Null
                    };
                    let expected =
                        Key::encode_index(&cols, &[v0, Value::Int64(vals[i])], row_ids[i]).unwrap();
                    let actual = &bytes[off as usize..off as usize + len as usize];
                    assert_eq!(
                        actual,
                        expected.as_bytes(),
                        "nullable={nullable} desc={desc} i={i}"
                    );
                    assert_eq!(seq, row_ids[i].sequence);
                }
            }
        }
    }

    /// Every ordered-index [`DataType`] from [`DataType::all_sample_data_types`], nullable or not,
    /// ASC or DESC (zero manual type lists).
    pub(crate) fn index_column() -> impl Strategy<Value = IndexColumn> {
        let index_types: Vec<DataType> = DataType::all_sample_data_types()
            .into_iter()
            .filter(|dt| dt.is_ordered_index_type())
            .collect();
        (
            proptest::sample::select(index_types),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(data_type, nullable, desc)| IndexColumn {
                data_type,
                nullable,
                desc,
            })
    }

    /// A value of index column `c`: its type's values, and NULL for a nullable column.
    pub(crate) fn index_value(c: IndexColumn) -> BoxedStrategy<Value> {
        let v = key_value(c.data_type);
        if c.nullable {
            prop_oneof![1 => Just(Value::Null), 3 => v].boxed()
        } else {
            v
        }
    }

    /// Index columns of arity 1–4 with two tuples and two row sequences.
    fn index_pair() -> impl Strategy<Value = (Vec<IndexColumn>, Vec<Value>, Vec<Value>, u64, u64)> {
        prop::collection::vec(index_column(), 1..=4).prop_flat_map(|cols| {
            let tuple = cols.iter().map(|c| index_value(*c)).collect::<Vec<_>>();
            let seq = prop_oneof![Just(0u64), Just(u64::MAX), 0u64..4, any::<u64>()];
            (Just(cols), tuple.clone(), tuple, seq.clone(), seq)
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 1024, ..rizzdb_seed::proptest_config() })]

        /// Entry byte order equals the per-column ASC/DESC order of `(tuple, RowId)` under
        /// `Value`'s order (with lossless trailer tie-breaking only among sort-equal `Interval`
        /// tuples); a tuple prefix's encoding is a byte prefix of the entry; the entry round-trips
        /// with exact representation (`Value::identical_index_repr`); `index_sort_prefix` equals
        /// the full sort-key tuple encoding.
        #[test]
        fn index_entry_order_prefix_and_round_trip((cols, a, b, sa, sb) in index_pair()) {
            let ea = Key::encode_index(&cols, &a, RowId::new(sa)).unwrap();
            let eb = Key::encode_index(&cols, &b, RowId::new(sb)).unwrap();
            let mut tuple_ord = Ordering::Equal;
            for ((c, va), vb) in cols.iter().zip(&a).zip(&b) {
                let o = if c.desc { va.cmp(vb).reverse() } else { va.cmp(vb) };
                if o != Ordering::Equal {
                    tuple_ord = o;
                    break;
                }
            }
            if tuple_ord != Ordering::Equal
                || !Key::cols_have_lossless_trailer(&cols)
                || a.iter().zip(&b).all(|(x, y)| x.identical_index_repr(y))
            {
                let expected = tuple_ord.then_with(|| sa.cmp(&sb));
                prop_assert_eq!(
                    ea.cmp(&eb),
                    expected,
                    "cols={:?}: {:?} {} vs {:?} {}", cols, a, sa, b, sb
                );
            }
            let (decoded, decoded_row) = ea.decode_index(&cols).expect("entry must decode");
            prop_assert_eq!(decoded_row, RowId::new(sa));
            prop_assert_eq!(decoded.len(), a.len());
            for (got, want) in decoded.iter().zip(&a) {
                prop_assert!(
                    got.identical_index_repr(want),
                    "exact representation mismatch for cols={:?}: got {:?} vs want {:?}",
                    cols, got, want
                );
            }
            let whole = Key::encode_index_prefix(&cols, &a).unwrap();
            prop_assert_eq!(ea.index_sort_prefix(&cols), Some(whole.as_bytes()));
            if !Key::cols_have_lossless_trailer(&cols) {
                prop_assert_eq!(ea.index_prefix(), whole.as_bytes());
            }
            // Trailing 8 bytes are always `RowId.sequence` (`.run` v4 invariant).
            prop_assert_eq!(
                &ea.as_bytes()[ea.as_bytes().len() - ROW_SUFFIX..],
                &sa.to_be_bytes()
            );
            for k in 0..=a.len() {
                let p = Key::encode_index_prefix(&cols, &a[..k]).unwrap();
                prop_assert!(ea.as_bytes().starts_with(p.as_bytes()), "prefix {}", k);
                let dec_p = p.decode_index_prefix(&cols).expect("prefix must decode");
                prop_assert_eq!(dec_p.len(), k);
                for (got, want) in dec_p.iter().zip(&a[..k]) {
                    prop_assert_eq!(got, want, "prefix decode order/value mismatch");
                }
            }
        }

        /// Decoding arbitrary bytes as an entry never panics, and whatever decodes re-encodes
        /// to the same bytes (canonical: one NaN, no `-0.0`, markers 0 or 1 / 0xFF or 0xFE,
        /// canonical `Interval` trailer reconstruction, canonical `Decimal[]` digits).
        #[test]
        fn decoding_arbitrary_index_bytes(
            cols in prop::collection::vec(index_column(), 1..=3),
            bytes in prop::collection::vec(
                prop_oneof![Just(0u8), Just(0xFF), Just(0xFE), Just(1), Just(0x80), Just(0x7F), any::<u8>()],
                0..64,
            ),
        ) {
            let key = Key::from_bytes(&bytes);
            if let Some((tuple, row)) = key.decode_index(&cols) {
                prop_assert_eq!(&Key::encode_index(&cols, &tuple, row).unwrap(), &key);
            }
            let _ = key.decode_index_prefix(&cols);
            let _ = key.index_sort_prefix(&cols);
            let _ = key.index_prefix();
        }
    }

    /// Every ordered-index `DataType` in the exhaustive registry round-trips with exact
    /// representation (`identical_index_repr`) for both `ASC`/`DESC` and nullable/non-null, and
    /// colliding `INTERVAL` / `INTERVAL[]` values preserve composite sort order and exact fields.
    #[test]
    fn exhaustive_ordered_index_types_and_lossless_interval_trailer() {
        for dt in DataType::all_sample_data_types() {
            if !dt.is_ordered_index_type() {
                continue;
            }
            for nullable in [false, true] {
                for desc in [false, true] {
                    let cols = [IndexColumn {
                        data_type: dt,
                        nullable,
                        desc,
                    }];
                    for seed in 0..16u64 {
                        let v = dt.sample_admitted_value_from_seed(seed);
                        let row = RowId::new(seed + 1);
                        let key = Key::encode_index(&cols, core::slice::from_ref(&v), row).unwrap();
                        let (dec, dec_row) = key.decode_index(&cols).unwrap_or_else(|| {
                            panic!("decode_index failed for {dt:?} seed={seed}")
                        });
                        assert_eq!(dec_row, row);
                        assert!(
                            dec[0].identical_index_repr(&v),
                            "lossless round-trip failed for {dt:?} seed={seed}: got {:?}, want {:?}",
                            dec[0],
                            v
                        );
                        let prefix =
                            Key::encode_index_prefix(&cols, core::slice::from_ref(&v)).unwrap();
                        assert_eq!(key.index_sort_prefix(&cols), Some(prefix.as_bytes()));
                        let dec_p = prefix
                            .decode_index_prefix(&cols)
                            .unwrap_or_else(|| panic!("decode_index_prefix failed for {dt:?}"));
                        assert_eq!(dec_p[0], v);
                    }
                }
            }
        }

        // Composite `(INTERVAL, INT64)` must sort strictly by `(span_micros, b)` even for
        // colliding `'1 mon'`, `'30 days'`, and `'720:00:00'`, while preserving exact fields.
        let one_mon = Value::interval(1, 0, 0);
        let thirty_days = Value::interval(0, 30, 0);
        let hours_720 = Value::interval(0, 0, 720 * 3_600_000_000);
        for desc in [false, true] {
            let cols = [
                IndexColumn {
                    data_type: DataType::Interval,
                    nullable: true,
                    desc,
                },
                IndexColumn {
                    data_type: DataType::Int64,
                    nullable: false,
                    desc: false,
                },
            ];
            let k1 = Key::encode_index(&cols, &[one_mon.clone(), Value::Int64(1)], RowId::new(10))
                .unwrap();
            let k2 = Key::encode_index(
                &cols,
                &[thirty_days.clone(), Value::Int64(2)],
                RowId::new(5),
            )
            .unwrap();
            let k3 = Key::encode_index(&cols, &[hours_720.clone(), Value::Int64(3)], RowId::new(1))
                .unwrap();
            assert!(
                k1 < k2 && k2 < k3,
                "composite (iv, b) order broken (desc={desc})"
            );
            assert!(k1.decode_index(&cols).unwrap().0[0].identical_index_repr(&one_mon));
            assert!(k2.decode_index(&cols).unwrap().0[0].identical_index_repr(&thirty_days));
            assert!(k3.decode_index(&cols).unwrap().0[0].identical_index_repr(&hours_720));
            // All three share the exact same single-column sort prefix!
            let p1 = Key::encode_index_prefix(&cols[..1], core::slice::from_ref(&one_mon)).unwrap();
            let p2 =
                Key::encode_index_prefix(&cols[..1], core::slice::from_ref(&thirty_days)).unwrap();
            let p3 =
                Key::encode_index_prefix(&cols[..1], core::slice::from_ref(&hours_720)).unwrap();
            assert_eq!(p1, p2);
            assert_eq!(p2, p3);
            assert!(k1.as_bytes().starts_with(p1.as_bytes()));
            assert!(k2.as_bytes().starts_with(p1.as_bytes()));
            assert!(k3.as_bytes().starts_with(p1.as_bytes()));
        }

        // `INTERVAL[]` with NULL elements and colliding intervals preserves exact elements.
        let arr_col = [IndexColumn {
            data_type: DataType::Array(crate::types::ArrayElemType::Interval),
            nullable: true,
            desc: true,
        }];
        let arr = Value::Array(
            crate::ArrayVal::from_1d(
                crate::types::ArrayElemType::Interval,
                &[
                    one_mon.clone(),
                    Value::Null,
                    thirty_days.clone(),
                    hours_720.clone(),
                ],
            )
            .unwrap(),
        );
        let k_arr =
            Key::encode_index(&arr_col, core::slice::from_ref(&arr), RowId::new(77)).unwrap();
        let (dec_arr, dec_row) = k_arr.decode_index(&arr_col).unwrap();
        assert_eq!(dec_row, RowId::new(77));
        assert!(dec_arr[0].identical_index_repr(&arr));
        assert_eq!(
            k_arr.index_sort_prefix(&arr_col),
            Some(
                Key::encode_index_prefix(&arr_col, core::slice::from_ref(&arr))
                    .unwrap()
                    .as_bytes()
            )
        );
    }

    /// The index encoding's errors and fixed bytes.
    #[test]
    fn index_encoding_errors_and_fixed_bytes() {
        let int = IndexColumn {
            data_type: DataType::Int64,
            nullable: false,
            desc: false,
        };
        let opt = IndexColumn {
            data_type: DataType::Float64,
            nullable: true,
            desc: false,
        };
        let json = IndexColumn {
            data_type: DataType::Json,
            nullable: false,
            desc: false,
        };
        let row = RowId::new(0x0102);
        assert!(matches!(
            Key::encode_index(&[int], &[], row),
            Err(Error::ArityMismatch {
                expected: 1,
                actual: 0
            })
        ));
        assert!(matches!(
            Key::encode_index_prefix(&[int], &[Value::Int64(1), Value::Int64(2)]),
            Err(Error::ArityMismatch {
                expected: 1,
                actual: 2
            })
        ));
        assert_eq!(
            Key::encode_index(&[int, opt], &[Value::Null, Value::Null], row).unwrap_err(),
            Error::NullViolation {
                column: ColumnId::ZERO
            }
        );
        assert_eq!(
            Key::encode_index(&[opt], &[Value::Int64(1)], row).unwrap_err(),
            Error::TypeMismatch {
                column: ColumnId::ZERO
            }
        );
        assert!(matches!(
            Key::encode_index(
                &[json],
                &[Value::Json(crate::Json::parse("1").unwrap())],
                row
            ),
            Err(Error::TypeMismatch { .. })
        ));
        // NULL: one marker byte; a present float: 0x01 and the flipped bits; then the row.
        let null = Key::encode_index(&[opt], &[Value::Null], row).unwrap();
        assert_eq!(null.as_bytes(), [0, 0, 0, 0, 0, 0, 0, 1, 2]);
        let one = Key::encode_index(&[opt], &[Value::float(1.0)], row).unwrap();
        let mut expected = vec![1];
        expected.extend_from_slice(&(1.0f64.to_bits() ^ SIGN).to_be_bytes());
        expected.extend_from_slice(&0x0102u64.to_be_bytes());
        assert_eq!(one.as_bytes(), expected);
        let neg = Key::encode_index(&[opt], &[Value::float(-1.0)], row).unwrap();
        assert!(null < neg && neg < one);
        // -0.0 is stored as 0.0 (F64 is canonical); NaN sorts above +inf.
        let zero = |f: f64| Key::encode_index(&[opt], &[Value::float(f)], row).unwrap();
        assert_eq!(zero(-0.0), zero(0.0));
        assert!(zero(f64::INFINITY) < zero(f64::NAN));
        // A non-canonical NaN or -0.0 in stored bytes does not decode.
        for bits in [(-0.0f64).to_bits(), 0x7ff8_0000_0000_0001] {
            let mut bytes = vec![1];
            bytes.extend_from_slice(&float_bits(f64::from_bits(bits)).to_be_bytes());
            bytes.extend_from_slice(&[0; 8]);
            assert_eq!(
                Key::from_bytes(&bytes).decode_index(&[opt]),
                None,
                "{bits:x}"
            );
        }
        // A marker other than 0 or 1, and a short row suffix, do not decode.
        assert_eq!(Key::from_bytes(&[2; 9]).decode_index(&[opt]), None);
        assert_eq!(Key::from_bytes(&[0; 8]).decode_index(&[opt]), None);
    }
}
