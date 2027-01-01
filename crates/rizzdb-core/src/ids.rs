//! Identifier newtypes (docs/internals/mvcc-and-transactions.md).
//!
//! Every identifier is a distinct type so that, for example, a [`TxnId`] can never be compared
//! with or used as a [`Timestamp`]. Raw integers appear only as fields inside these types.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt;

macro_rules! id_newtype {
    ($(#[$doc:meta])* $name:ident($inner:ty)) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name($inner);

        impl $name {
            /// The zero value.
            pub const ZERO: Self = Self(0);

            /// Creates the identifier from its raw value.
            pub const fn new(raw: $inner) -> Self {
                Self(raw)
            }

            /// Returns the raw value.
            pub const fn get(self) -> $inner {
                self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

id_newtype! {
    /// Logical commit timestamp. [`Timestamp::ZERO`] means "before any commit"; the first
    /// commit has timestamp 1. Commit timestamps are dense (ADR-0003).
    Timestamp(u64)
}

id_newtype! {
    /// Transaction identifier. Never used or compared as a timestamp.
    TxnId(u64)
}

id_newtype! {
    /// Version of the catalog. [`CatalogVersion::ZERO`] is the empty catalog; each DDL
    /// statement increments it.
    CatalogVersion(u64)
}

id_newtype! {
    /// Table identifier, assigned sequentially from 0.
    TableId(u32)
}

id_newtype! {
    /// Index identifier, assigned sequentially from 0.
    IndexId(u32)
}

id_newtype! {
    /// Sequence identifier, assigned sequentially from 0 and never reused after `DROP SEQUENCE`.
    SequenceId(u32)
}

id_newtype! {
    /// Column identifier: a permanent index into the table's append-only column slot list
    /// (ADR-0020). Slots are never removed or reordered (a dropped column keeps its slot), so
    /// a `ColumnId` is never reused.
    ColumnId(u16)
}

/// User-defined ENUM type identifier, assigned monotonically from 0 and never reused
/// after `DROP TYPE` (`docs/internals/sql-and-types.md`).
///
/// Raw values are bounded by [`Self::MAX_RAW`] so both scalar (`ENUM_OID_BASE + id * 2`)
/// and array (`ENUM_OID_BASE + id * 2 + 1`) PostgreSQL wire OIDs stay strictly within
/// `ENUM_OID_BASE..=i32::MAX` without overflow or collision with built-in OIDs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct EnumTypeId(u32);

impl EnumTypeId {
    /// The zero value.
    pub const ZERO: Self = Self(0);

    /// Largest valid raw enum type ID whose scalar and array PostgreSQL wire OIDs fit
    /// within `i32::MAX` (`ENUM_OID_BASE + MAX_RAW * 2 + 1 <= i32::MAX`).
    pub const MAX_RAW: u32 = ((i32::MAX - crate::types::ENUM_OID_BASE - 1) / 2) as u32;

    /// Creates an [`EnumTypeId`] if `raw <= Self::MAX_RAW`, returning `None` otherwise.
    #[inline]
    #[must_use]
    pub const fn try_new(raw: u32) -> Option<Self> {
        if raw <= Self::MAX_RAW {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Creates the identifier from its raw value.
    ///
    /// # Panics
    ///
    /// Panics if `raw > Self::MAX_RAW`.
    #[inline]
    #[must_use]
    pub const fn new(raw: u32) -> Self {
        assert!(raw <= Self::MAX_RAW, "EnumTypeId exceeds MAX_RAW");
        Self(raw)
    }

    /// Returns the raw value.
    #[inline]
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Returns the PostgreSQL scalar wire OID (`ENUM_OID_BASE + id * 2`) using checked
    /// `i32` arithmetic.
    #[inline]
    #[must_use]
    pub const fn checked_pg_oid(self) -> Option<i32> {
        if self.0 > Self::MAX_RAW {
            return None;
        }
        let Some(offset) = (self.0 as i32).checked_mul(2) else {
            return None;
        };
        crate::types::ENUM_OID_BASE.checked_add(offset)
    }

    /// Returns the PostgreSQL array wire OID (`ENUM_OID_BASE + id * 2 + 1`) using checked
    /// `i32` arithmetic.
    #[inline]
    #[must_use]
    pub const fn checked_pg_array_oid(self) -> Option<i32> {
        match self.checked_pg_oid() {
            Some(base) => base.checked_add(1),
            None => None,
        }
    }
}

impl fmt::Debug for EnumTypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EnumTypeId({})", self.0)
    }
}

impl fmt::Display for EnumTypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Timestamp {
    /// Returns the next timestamp.
    ///
    /// # Panics
    ///
    /// Panics if the timestamp space is exhausted.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("timestamp overflow"))
    }

    /// Returns the next timestamp, or `None` if `self` is `u64::MAX`.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

impl CatalogVersion {
    /// Returns the next catalog version.
    ///
    /// # Panics
    ///
    /// Panics if the version space is exhausted.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("catalog version overflow"))
    }
}

impl ColumnId {
    /// Returns the column's index into its table's column list.
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

impl TableId {
    /// High-bit tag partitioning uncommitted transaction-local staged `TableId`s from committed
    /// dense `0..N` `TableId`s (`ADR-0060`).
    ///
    /// - Committed IDs occupy `0 ..= 0x7FFF_FFFE` (`bit 31 == 0`).
    /// - Staged IDs occupy `0x8000_0000 ..= 0xFFFE_FFFF` (`STAGED_ID_BIT | local_offset`).
    /// - `u32::MAX` (`0xFFFF_FFFF`) remains reserved for
    ///   [`crate::ForeignKeyConstraint::SELF_TABLE_SENTINEL`].
    pub const STAGED_ID_BIT: u32 = 1 << 31;

    /// Largest local offset permitted in a staged `TableId` (keeps `u32::MAX` reserved).
    pub const MAX_STAGED_OFFSET: u32 = 0x7FFE_FFFF;

    /// Whether this `TableId` belongs to the uncommitted staged-DDL namespace (excludes
    /// `SELF_TABLE_SENTINEL = u32::MAX`).
    #[inline]
    #[must_use]
    pub const fn is_staged(self) -> bool {
        (self.0 & Self::STAGED_ID_BIT) != 0 && self.0 != u32::MAX
    }

    /// Returns the 0-based transaction-local offset if `self` is a staged `TableId`.
    #[inline]
    #[must_use]
    pub const fn staged_offset(self) -> Option<u32> {
        if self.is_staged() {
            Some(self.0 & !Self::STAGED_ID_BIT)
        } else {
            None
        }
    }

    /// Constructs a staged `TableId` from a 0-based transaction-local offset, or `None` if it
    /// would collide with `SELF_TABLE_SENTINEL`.
    #[inline]
    #[must_use]
    pub const fn from_staged_offset(offset: u32) -> Option<Self> {
        if offset <= Self::MAX_STAGED_OFFSET {
            Some(Self(Self::STAGED_ID_BIT | offset))
        } else {
            None
        }
    }

    /// Remaps a staged `TableId` (`STAGED_ID_BIT | k`) to its dense committed `TableId`
    /// (`base_table_count + k`), returning `self` unchanged for committed IDs or `None` on
    /// committed-namespace overflow.
    #[inline]
    #[must_use]
    pub const fn remap_staged(self, base_table_count: u32) -> Option<Self> {
        match self.staged_offset() {
            Some(k) => match base_table_count.checked_add(k) {
                Some(committed) if committed < Self::STAGED_ID_BIT => Some(Self(committed)),
                _ => None,
            },
            None => Some(self),
        }
    }
}

impl IndexId {
    /// High-bit tag partitioning uncommitted transaction-local staged `IndexId`s from committed
    /// dense `0..N` `IndexId`s (`ADR-0060`).
    pub const STAGED_ID_BIT: u32 = 1 << 31;

    /// Largest local offset permitted in a staged `IndexId`.
    pub const MAX_STAGED_OFFSET: u32 = 0x7FFE_FFFF;

    /// Whether this `IndexId` belongs to the uncommitted staged-DDL namespace.
    #[inline]
    #[must_use]
    pub const fn is_staged(self) -> bool {
        (self.0 & Self::STAGED_ID_BIT) != 0 && self.0 != u32::MAX
    }

    /// Returns the 0-based transaction-local offset if `self` is a staged `IndexId`.
    #[inline]
    #[must_use]
    pub const fn staged_offset(self) -> Option<u32> {
        if self.is_staged() {
            Some(self.0 & !Self::STAGED_ID_BIT)
        } else {
            None
        }
    }

    /// Constructs a staged `IndexId` from a 0-based transaction-local offset.
    #[inline]
    #[must_use]
    pub const fn from_staged_offset(offset: u32) -> Option<Self> {
        if offset <= Self::MAX_STAGED_OFFSET {
            Some(Self(Self::STAGED_ID_BIT | offset))
        } else {
            None
        }
    }

    /// Remaps a staged `IndexId` (`STAGED_ID_BIT | k`) to its dense committed `IndexId`
    /// (`base_index_count + k`), returning `self` unchanged for committed IDs or `None` on
    /// committed-namespace overflow.
    #[inline]
    #[must_use]
    pub const fn remap_staged(self, base_index_count: u32) -> Option<Self> {
        match self.staged_offset() {
            Some(k) => match base_index_count.checked_add(k) {
                Some(committed) if committed < Self::STAGED_ID_BIT => Some(Self(committed)),
                _ => None,
            },
            None => Some(self),
        }
    }
}

impl SequenceId {
    /// High-bit tag partitioning uncommitted transaction-local staged `SequenceId`s from committed
    /// dense `0..N` `SequenceId`s (`ADR-0060`).
    pub const STAGED_ID_BIT: u32 = 1 << 31;

    /// Largest local offset permitted in a staged `SequenceId`.
    pub const MAX_STAGED_OFFSET: u32 = 0x7FFE_FFFF;

    /// Whether this `SequenceId` belongs to the uncommitted staged-DDL namespace.
    #[inline]
    #[must_use]
    pub const fn is_staged(self) -> bool {
        (self.0 & Self::STAGED_ID_BIT) != 0 && self.0 != u32::MAX
    }

    /// Returns the 0-based transaction-local offset if `self` is a staged `SequenceId`.
    #[inline]
    #[must_use]
    pub const fn staged_offset(self) -> Option<u32> {
        if self.is_staged() {
            Some(self.0 & !Self::STAGED_ID_BIT)
        } else {
            None
        }
    }

    /// Constructs a staged `SequenceId` from a 0-based transaction-local offset.
    #[inline]
    #[must_use]
    pub const fn from_staged_offset(offset: u32) -> Option<Self> {
        if offset <= Self::MAX_STAGED_OFFSET {
            Some(Self(Self::STAGED_ID_BIT | offset))
        } else {
            None
        }
    }

    /// Remaps a staged `SequenceId` (`STAGED_ID_BIT | k`) to its dense committed `SequenceId`
    /// (`base_sequence_count + k`), returning `self` unchanged for committed IDs or `None` on
    /// committed-namespace overflow.
    #[inline]
    #[must_use]
    pub const fn remap_staged(self, base_sequence_count: u32) -> Option<Self> {
        match self.staged_offset() {
            Some(k) => match base_sequence_count.checked_add(k) {
                Some(committed) if committed < Self::STAGED_ID_BIT => Some(Self(committed)),
                _ => None,
            },
            None => Some(self),
        }
    }
}

/// Stable logical identity of a row (README invariant 4).
///
/// Independent of physical location. `sequence` is allocated per table at insert time,
/// starting at 0, and a sequence that appears in any durable record is never reused. A row id
/// has no partition (docs/internals/storage-and-wal.md): it is encoded in 8 bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId {
    /// Sequence number within the table.
    pub sequence: u64,
}

impl RowId {
    /// Creates a row identifier.
    pub const fn new(sequence: u64) -> Self {
        Self { sequence }
    }
}

impl fmt::Debug for RowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RowId({})", self.sequence)
    }
}

/// A consistent read point: everything committed at or before `read_ts`, with the catalog as of
/// that timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Snapshot {
    /// Versions with `commit_ts <= read_ts` are visible.
    pub read_ts: Timestamp,
    /// Catalog version current at `read_ts`.
    pub catalog_version: CatalogVersion,
}

/// Inclusive interval of snapshots a representation can answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SnapshotInterval {
    /// Lowest answerable read timestamp.
    pub lower: Timestamp,
    /// Highest answerable read timestamp (the last applied commit).
    pub upper: Timestamp,
}

impl SnapshotInterval {
    /// Whether `ts` is inside the interval.
    pub fn contains(&self, ts: Timestamp) -> bool {
        self.lower <= ts && ts <= self.upper
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_next_and_order() {
        let t = Timestamp::ZERO;
        assert_eq!(t.next(), Timestamp::new(1));
        assert!(t < t.next());
        assert_eq!(Timestamp::new(41).next().get(), 42);
    }

    #[test]
    #[should_panic(expected = "timestamp overflow")]
    fn timestamp_overflow_panics() {
        let _ = Timestamp::new(u64::MAX).next();
    }

    #[test]
    fn row_id_orders_by_sequence() {
        let a = RowId::new(5);
        let b = RowId::new(6);
        let c = RowId::new(u64::MAX);
        assert!(a < b && b < c);
        assert_eq!(format!("{a:?}"), "RowId(5)");
    }

    #[test]
    fn debug_names_the_type() {
        assert_eq!(format!("{:?}", TxnId::new(3)), "TxnId(3)");
        assert_eq!(ColumnId::new(2).index(), 2);
    }
}
