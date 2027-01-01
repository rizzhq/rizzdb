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
    /// Column identifier: a permanent index into the table's append-only column slot list
    /// (ADR-0020). Slots are never removed or reordered (a dropped column keeps its slot), so
    /// a `ColumnId` is never reused.
    ColumnId(u16)
}

id_newtype! {
    /// User-defined ENUM type identifier, assigned monotonically from 0 and never reused
    /// after `DROP TYPE` (`docs/internals/sql-and-types.md`).
    EnumTypeId(u32)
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
