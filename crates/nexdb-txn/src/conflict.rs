//! The recent-change table (ADR 0017; Phase 8 spec, "Recent-change table", single horizon):
//! the last commit timestamp per row and per primary key, written and read inside the commit
//! section only, so commit validation does not depend on any authority.

use std::collections::{HashMap, VecDeque};

use nexdb_core::{RowId, TableId, Timestamp, Value};

/// Items a commit prunes at most per call (ADR 0019).
pub(crate) const PRUNE_BATCH: usize = 1_024;

/// One recorded change, kept in `by_ts` for pruning.
#[derive(Debug)]
enum Entry {
    Row(TableId, RowId),
    Key(TableId, Value),
}

/// Last commit timestamp per row and per key since the conflict horizon. Owned by the commit
/// section (inside the commit mutex), so it has no lock of its own.
#[derive(Debug, Default)]
pub(crate) struct ConflictTable {
    /// Last `commit_ts` per row.
    rows: HashMap<(TableId, RowId), Timestamp>,
    /// Last `commit_ts` per primary key.
    keys: HashMap<(TableId, Value), Timestamp>,
    /// Recorded entries in commit order, for pruning.
    by_ts: VecDeque<(Timestamp, Vec<Entry>)>,
}

impl ConflictTable {
    /// Records one commit: for each write, the row and the key it held (for a put the new
    /// row's key, for a delete the key of the row deleted). Commits are recorded in order.
    pub fn record<'a>(
        &mut self,
        commit_ts: Timestamp,
        writes: impl IntoIterator<Item = (TableId, RowId, &'a Value)>,
    ) {
        debug_assert!(
            self.by_ts.back().is_none_or(|(ts, _)| *ts < commit_ts),
            "commits are recorded in order"
        );
        let mut entries = Vec::new();
        for (table, row, key) in writes {
            self.rows.insert((table, row), commit_ts);
            self.keys.insert((table, key.clone()), commit_ts);
            entries.push(Entry::Row(table, row));
            entries.push(Entry::Key(table, key.clone()));
        }
        if !entries.is_empty() {
            self.by_ts.push_back((commit_ts, entries));
        }
    }

    /// Whether row `row` changed after `read_ts` (an update or delete of it conflicts). A
    /// missing entry means no change after the horizon, and every transaction that can still
    /// commit has `read_ts` at or above it.
    pub fn row_changed_after(&self, table: TableId, row: RowId, read_ts: Timestamp) -> bool {
        self.rows.get(&(table, row)).is_some_and(|ts| *ts > read_ts)
    }

    /// Whether any row holding `key` changed after `read_ts` (an insert of it conflicts).
    pub fn key_changed_after(&self, table: TableId, key: &Value, read_ts: Timestamp) -> bool {
        self.keys
            .get(&(table, key.clone()))
            .is_some_and(|ts| *ts > read_ts)
    }

    /// Removes at most `max` entries recorded at or below `horizon`, oldest first; a row or key
    /// entry is removed only if it still holds that timestamp (a newer write stays). Returns the
    /// number of entries popped.
    pub fn prune(&mut self, horizon: Timestamp, max: usize) -> usize {
        let mut popped = 0;
        while popped < max {
            let Some((ts, entries)) = self.by_ts.front_mut() else {
                break;
            };
            let ts = *ts;
            if ts > horizon {
                break;
            }
            while popped < max {
                let Some(entry) = entries.pop() else {
                    break;
                };
                popped += 1;
                match entry {
                    Entry::Row(t, r) => {
                        if self.rows.get(&(t, r)) == Some(&ts) {
                            self.rows.remove(&(t, r));
                        }
                    }
                    Entry::Key(t, k) => {
                        let key = (t, k);
                        if self.keys.get(&key) == Some(&ts) {
                            self.keys.remove(&key);
                        }
                    }
                }
            }
            if entries.is_empty() {
                self.by_ts.pop_front();
            }
        }
        popped
    }

    /// Number of rows and keys recorded (tests).
    #[cfg(all(test, not(loom)))]
    pub fn len(&self) -> (usize, usize) {
        (self.rows.len(), self.keys.len())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_core::PartitionId;

    const T: TableId = TableId::ZERO;

    fn r(i: u64) -> RowId {
        RowId::new(PartitionId::ZERO, i)
    }

    fn ts(t: u64) -> Timestamp {
        Timestamp::new(t)
    }

    #[test]
    fn rows_and_keys_conflict_only_after_read_ts() {
        let mut c = ConflictTable::default();
        let k = Value::Int64(7);
        c.record(ts(3), [(T, r(0), &k)]);
        assert!(c.row_changed_after(T, r(0), ts(2)));
        assert!(!c.row_changed_after(T, r(0), ts(3)));
        assert!(c.key_changed_after(T, &k, ts(2)));
        assert!(!c.key_changed_after(T, &k, ts(3)));
        assert!(!c.key_changed_after(TableId::new(1), &k, ts(0)));
        assert!(!c.row_changed_after(T, r(1), ts(0)));
    }

    /// Pruning removes an entry only if no newer write replaced it (spec review B2).
    #[test]
    fn prune_keeps_newer_writes() {
        let mut c = ConflictTable::default();
        let k = Value::Int64(1);
        c.record(ts(2), [(T, r(0), &k)]);
        c.record(ts(4), [(T, r(0), &k)]);
        assert_eq!(c.prune(ts(3), PRUNE_BATCH), 2);
        assert!(c.row_changed_after(T, r(0), ts(3)), "the write at 4 stays");
        assert!(c.key_changed_after(T, &k, ts(3)));
        assert_eq!(c.prune(ts(4), PRUNE_BATCH), 2);
        assert_eq!(c.len(), (0, 0));
    }

    /// At most `max` entries per call, resuming inside a commit's entries.
    #[test]
    fn prune_is_bounded() {
        let mut c = ConflictTable::default();
        let keys: Vec<Value> = (0..5).map(Value::Int64).collect();
        c.record(ts(2), (0..5).map(|i| (T, r(i), &keys[i as usize])));
        assert_eq!(c.prune(ts(2), 3), 3);
        assert_eq!(c.prune(ts(2), 3), 3);
        assert_eq!(c.prune(ts(2), 100), 4);
        assert_eq!(c.len(), (0, 0));
        assert_eq!(c.prune(ts(9), 100), 0);
    }
}
