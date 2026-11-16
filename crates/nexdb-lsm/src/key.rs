//! Key encodings of the two trees (Phase 13b spec, "Entries and key encoding").
//!
//! An entry is `(key bytes, commit_ts) → value`; entries sort by key bytes ascending, then
//! `commit_ts` descending. The row tree's key is a `RowId.sequence` as 8 bytes
//! big-endian; the key tree's key is the table's encoded primary key, `nexdb_core::Key`'s bytes
//! (ADR 0025), whose byte order is the key tuples' order. Both are persisted formats.

use std::cmp::Ordering;

use nexdb_core::Timestamp;

/// The row tree's key of `RowId.sequence`: 8 bytes big-endian.
pub fn row_key(sequence: u64) -> [u8; 8] {
    sequence.to_be_bytes()
}

/// The sequence of a row-tree key; `None` if it is not 8 bytes.
pub fn row_sequence(key: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(key.try_into().ok()?))
}

/// Entry order: key ascending, then `commit_ts` descending (newest first), so "the newest
/// entry of `k` at or below `T`" is the first entry at or after the position `(k, T)`.
pub fn entry_cmp(a: (&[u8], Timestamp), b: (&[u8], Timestamp)) -> Ordering {
    a.0.cmp(b.0).then(b.1.cmp(&a.1))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..nexdb_model::seed::proptest_config() })]

        /// Row keys sort like sequences and round-trip.
        #[test]
        fn row_keys_preserve_order(a in any::<u64>(), b in any::<u64>()) {
            prop_assert_eq!(row_key(a).cmp(&row_key(b)), a.cmp(&b));
            prop_assert_eq!(row_sequence(&row_key(a)), Some(a));
        }
    }

    #[test]
    fn fixed_encodings() {
        assert_eq!(row_key(1), [0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(row_sequence(b"short"), None);
        let t = Timestamp::new;
        assert_eq!(entry_cmp((b"a", t(5)), (b"a", t(3))), Ordering::Less);
        assert_eq!(entry_cmp((b"a", t(1)), (b"b", t(9))), Ordering::Less);
        assert_eq!(entry_cmp((b"a", t(1)), (b"a", t(1))), Ordering::Equal);
    }
}
