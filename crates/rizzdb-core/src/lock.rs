//! Row lock modes and wait policies (`ADR-0082`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

/// Lock mode for a row or table lock (`ADR-0082`).
///
/// The four SQL locking strengths map to two modes:
/// - `FOR UPDATE` and `FOR NO KEY UPDATE` -> [`LockMode::Exclusive`]
/// - `FOR SHARE` and `FOR KEY SHARE` -> [`LockMode::Shared`]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockMode {
    /// Compatible with other `Shared` holders; conflicts with `Exclusive`.
    Shared,
    /// Conflicts with all other holders (`Shared` and `Exclusive`).
    Exclusive,
}

impl LockMode {
    /// Whether `self` and `other` can be held concurrently by distinct transactions.
    #[inline]
    pub const fn compatible(self, other: Self) -> bool {
        matches!((self, other), (Self::Shared, Self::Shared))
    }

    /// The stronger of `self` and `other`.
    #[inline]
    pub const fn max_mode(self, other: Self) -> Self {
        match (self, other) {
            (Self::Exclusive, _) | (_, Self::Exclusive) => Self::Exclusive,
            (Self::Shared, Self::Shared) => Self::Shared,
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
