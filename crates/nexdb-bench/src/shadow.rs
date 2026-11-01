//! The shadow oracle (Phase 7 spec, "Shadow oracle"): replays committed write sets in timestamp
//! order over `key → (category, value)` and checks every recorded observation at its snapshot.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use nexdb_core::{Row, Timestamp, Value};

/// A committed change to one key: the new `(category, value)`, or `None` for a delete.
pub type Change = (i64, Option<(Arc<str>, Option<i64>)>);

/// The change a row write makes.
pub fn change_of(row: &Row) -> Change {
    let v = row.values();
    let Value::Int64(key) = v[0] else {
        panic!("integer key")
    };
    let Value::Text(category) = &v[1] else {
        panic!("text category")
    };
    let value = match v[2] {
        Value::Int64(x) => Some(x),
        _ => None,
    };
    (key, Some((category.clone(), value)))
}

/// One committed transaction's writes.
#[derive(Clone, Debug)]
pub struct Commit {
    /// Commit timestamp.
    pub ts: Timestamp,
    /// Changes, in write order.
    pub changes: Vec<Change>,
}

/// Something a reader saw at a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    /// A point read by key.
    Point {
        /// Snapshot.
        ts: Timestamp,
        /// Key.
        key: i64,
        /// `(category, value)` if the row existed.
        row: Option<(Arc<str>, Option<i64>)>,
    },
    /// `COUNT(*), SUM(value) GROUP BY category`, in category order.
    Aggregate {
        /// Snapshot.
        ts: Timestamp,
        /// `(category, count, sum)`.
        groups: Vec<(Arc<str>, i64, Option<i64>)>,
    },
    /// `COUNT(*) WHERE category = c`.
    Facet {
        /// Snapshot.
        ts: Timestamp,
        /// Category.
        category: Arc<str>,
        /// Count.
        count: i64,
    },
}

impl Observation {
    fn ts(&self) -> Timestamp {
        match self {
            Self::Point { ts, .. } | Self::Aggregate { ts, .. } | Self::Facet { ts, .. } => *ts,
        }
    }
}

#[derive(Default)]
struct Group {
    count: i64,
    non_null: i64,
    sum: i128,
}

/// Replays `commits` and checks `observations`; returns the number checked, or the first
/// divergence.
pub fn verify(
    mut commits: Vec<Commit>,
    mut observations: Vec<Observation>,
) -> Result<usize, String> {
    commits.sort_by_key(|c| c.ts);
    if let Some(w) = commits.windows(2).find(|w| w[0].ts == w[1].ts) {
        return Err(format!("two commits at {}", w[0].ts));
    }
    observations.sort_by_key(Observation::ts);
    let mut rows: HashMap<i64, (Arc<str>, Option<i64>)> = HashMap::new();
    let mut groups: BTreeMap<Arc<str>, Group> = BTreeMap::new();
    let mut next = commits.into_iter().peekable();
    let mut checked = 0;
    for obs in observations {
        while next.peek().is_some_and(|c| c.ts <= obs.ts()) {
            let commit = next.next().expect("peeked");
            for (key, change) in commit.changes {
                if let Some((cat, value)) = rows.remove(&key) {
                    let g = groups.get_mut(&cat).expect("group of a live row");
                    g.count -= 1;
                    if let Some(v) = value {
                        g.non_null -= 1;
                        g.sum -= i128::from(v);
                    }
                    if g.count == 0 {
                        groups.remove(&cat);
                    }
                }
                if let Some((cat, value)) = change {
                    let g = groups.entry(cat.clone()).or_default();
                    g.count += 1;
                    if let Some(v) = value {
                        g.non_null += 1;
                        g.sum += i128::from(v);
                    }
                    rows.insert(key, (cat, value));
                }
            }
        }
        let ok = match &obs {
            Observation::Point { key, row, .. } => rows.get(key) == row.as_ref(),
            Observation::Aggregate { groups: seen, .. } => {
                let expected: Vec<(Arc<str>, i64, Option<i64>)> = groups
                    .iter()
                    .map(|(c, g)| {
                        let sum = (g.non_null > 0).then(|| i64::try_from(g.sum).expect("sum fits"));
                        (c.clone(), g.count, sum)
                    })
                    .collect();
                *seen == expected
            }
            Observation::Facet {
                category, count, ..
            } => groups.get(category).map_or(0, |g| g.count) == *count,
        };
        if !ok {
            return Err(format!("divergence: {obs:?}"));
        }
        checked += 1;
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_and_detects_divergence() {
        let a: Arc<str> = Arc::from("a");
        let b: Arc<str> = Arc::from("b");
        let commits = vec![
            Commit {
                ts: Timestamp::new(3),
                changes: vec![(1, Some((b.clone(), None))), (2, None)],
            },
            Commit {
                ts: Timestamp::new(2),
                changes: vec![
                    (1, Some((a.clone(), Some(5)))),
                    (2, Some((a.clone(), Some(1)))),
                ],
            },
        ];
        let obs = vec![
            Observation::Aggregate {
                ts: Timestamp::new(2),
                groups: vec![(a.clone(), 2, Some(6))],
            },
            Observation::Point {
                ts: Timestamp::new(3),
                key: 1,
                row: Some((b.clone(), None)),
            },
            Observation::Facet {
                ts: Timestamp::new(3),
                category: b.clone(),
                count: 1,
            },
            Observation::Aggregate {
                ts: Timestamp::new(3),
                groups: vec![(b.clone(), 1, None)],
            },
        ];
        assert_eq!(verify(commits.clone(), obs), Ok(4));
        let wrong = vec![Observation::Facet {
            ts: Timestamp::new(3),
            category: a,
            count: 1,
        }];
        assert!(verify(commits, wrong).is_err());
    }
}
