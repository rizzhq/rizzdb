//! Row lock modes and wait policies (`ADR-0082`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

/// Row lock mode ordered by ascending strength (`ADR-0082`).
///
/// Maps 1:1 to PostgreSQL's four row-level locking clauses:
/// - `FOR KEY SHARE` -> [`LockMode::KeyShare`]
/// - `FOR SHARE` -> [`LockMode::Share`]
/// - `FOR NO KEY UPDATE` -> [`LockMode::NoKeyUpdate`]
/// - `FOR UPDATE` -> [`LockMode::Update`]
///
/// Conflict sets form a strict inclusion chain along the variant order, so
/// `a >= b` means `a` covers `b` and `max(a, b)` is the lattice join.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockMode {
    /// Weakest mode (`FOR KEY SHARE`): blocks `Update` (key-modifying updates and deletes),
    /// compatible with `KeyShare`, `Share`, and `NoKeyUpdate`.
    KeyShare,
    /// Shared row lock (`FOR SHARE`): compatible with `KeyShare` and `Share`; blocks
    /// `NoKeyUpdate` and `Update`.
    Share,
    /// Non-key update lock (`FOR NO KEY UPDATE`, non-key `UPDATE`): compatible only with
    /// `KeyShare`; blocks `Share`, `NoKeyUpdate`, and `Update`.
    NoKeyUpdate,
    /// Strongest exclusive row lock (`FOR UPDATE`, key-modifying `UPDATE`, `DELETE`):
    /// conflicts with every other lock mode.
    Update,
}

impl LockMode {
    /// All four row lock modes in ascending strength order.
    pub const ALL: [Self; 4] = [Self::KeyShare, Self::Share, Self::NoKeyUpdate, Self::Update];

    /// Dense index in `0..4` ordered by ascending strength.
    #[inline]
    pub const fn index(self) -> usize {
        match self {
            Self::KeyShare => 0,
            Self::Share => 1,
            Self::NoKeyUpdate => 2,
            Self::Update => 3,
        }
    }

    /// Whether `self` and `other` can be held concurrently by distinct transactions.
    #[inline]
    pub const fn compatible(self, other: Self) -> bool {
        matches!(
            (self, other),
            (
                Self::KeyShare,
                Self::KeyShare | Self::Share | Self::NoKeyUpdate
            ) | (Self::Share, Self::KeyShare | Self::Share)
                | (Self::NoKeyUpdate, Self::KeyShare)
        )
    }

    /// The stronger of `self` and `other`.
    #[inline]
    pub const fn max_mode(self, other: Self) -> Self {
        if self.index() >= other.index() {
            self
        } else {
            other
        }
    }
}

/// Wait policy when acquiring a row lock (`ADR-0082`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LockWait {
    /// Block until granted, deadlocked (`40P01`), cancelled, or `lock_timeout` (`55P03`).
    #[default]
    Wait,
    /// Fail immediately with `Error::LockNotAvailable` (`55P03`) if held by another transaction.
    NoWait,
    /// Skip rows that are locked by another transaction or have a committed version newer than
    /// the transaction's snapshot.
    SkipLocked,
}

/// Result of attempting to acquire a row lock (`ADR-0082`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockOutcome {
    /// Lock acquired (immediately or after waiting) and the row has no newer committed version.
    Acquired,
    /// Only returned for [`LockWait::SkipLocked`]: the row is locked by another transaction or
    /// was modified after the transaction's snapshot and should be skipped.
    Skipped,
}
