//! The shadow oracle (Phase 7 spec, "Shadow oracle"): replays committed write sets in timestamp
//! order over `key → (category, value)` and checks every recorded observation at its snapshot.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rizzdb_core::{Row, Timestamp, Value};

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

/// Streaming shadow oracle: commits and observations arrive in any order; [`Shadow::advance`]
/// processes everything at or below a watermark below which nothing more can arrive, then
/// drops it, so memory stays bounded in long runs.
#[derive(Default)]
pub struct Shadow {
    rows: HashMap<i64, (Arc<str>, Option<i64>)>,
    groups: BTreeMap<Arc<str>, Group>,
    applied: Timestamp,
    commits: Vec<Commit>,
    observations: Vec<Observation>,
    checked: usize,
}

impl Shadow {
    /// Queues a commit.
    pub fn commit(&mut self, c: Commit) {
        self.commits.push(c);
    }

    /// Queues an observation.
    pub fn observe(&mut self, o: Observation) {
        self.observations.push(o);
    }

    /// Observations checked so far.
    pub fn checked(&self) -> usize {
        self.checked
    }

    /// Items queued and not yet processed.
    pub fn pending(&self) -> usize {
        self.commits.len() + self.observations.len()
    }

    fn apply(&mut self, commit: Commit) {
        for (key, change) in commit.changes {
            if let Some((cat, value)) = self.rows.remove(&key) {
                let g = self.groups.get_mut(&cat).expect("group of a live row");
                g.count -= 1;
                if let Some(v) = value {
                    g.non_null -= 1;
                    g.sum -= i128::from(v);
                }
                if g.count == 0 {
                    self.groups.remove(&cat);
                }
            }
            if let Some((cat, value)) = change {
                let g = self.groups.entry(cat.clone()).or_default();
                g.count += 1;
                if let Some(v) = value {
                    g.non_null += 1;
                    g.sum += i128::from(v);
                }
                self.rows.insert(key, (cat, value));
            }
        }
    }

    fn check(&self, obs: &Observation) -> bool {
        match obs {
            Observation::Point { key, row, .. } => self.rows.get(key) == row.as_ref(),
            Observation::Aggregate { groups: seen, .. } => {
                let expected: Vec<(Arc<str>, i64, Option<i64>)> = self
                    .groups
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
            } => self.groups.get(category).map_or(0, |g| g.count) == *count,
        }
    }

    /// Processes every queued commit and observation with timestamp `<= watermark`, in
    /// timestamp order (commits at `ts` before observations at `ts`).
    pub fn advance(&mut self, watermark: Timestamp) -> Result<(), String> {
        let mut commits: Vec<Commit> = Vec::new();
        self.commits.retain(|c| {
            if c.ts <= watermark {
                commits.push(c.clone());
                false
            } else {
                true
            }
        });
        let mut observations = Vec::new();
        self.observations.retain(|o| {
            if o.ts() <= watermark {
                observations.push(o.clone());
                false
            } else {
                true
            }
        });
        commits.sort_by_key(|c| c.ts);
        if let Some(w) = commits.windows(2).find(|w| w[0].ts == w[1].ts) {
            return Err(format!("two commits at {}", w[0].ts));
        }
        if let Some(c) = commits.first()
            && c.ts <= self.applied
        {
            return Err(format!(
                "commit {} arrived below the watermark {}",
                c.ts, self.applied
            ));
        }
        observations.sort_by_key(Observation::ts);
        let mut next = commits.into_iter().peekable();
        for obs in observations {
            if obs.ts() < self.applied {
                return Err(format!(
                    "observation at {} arrived below the watermark",
                    obs.ts()
                ));
            }
            while next.peek().is_some_and(|c| c.ts <= obs.ts()) {
                let c = next.next().expect("peeked");
                self.applied = c.ts;
                self.apply(c);
            }
            if !self.check(&obs) {
                return Err(format!("divergence: {obs:?}"));
            }
            self.checked += 1;
        }
        for c in next {
            self.applied = c.ts;
            self.apply(c);
        }
        self.applied = self.applied.max(watermark);
        Ok(())
    }
}

/// Replays `commits` and checks `observations`; returns the number checked, or the first
/// divergence.
pub fn verify(commits: Vec<Commit>, observations: Vec<Observation>) -> Result<usize, String> {
    let mut shadow = Shadow::default();
    for c in commits {
        shadow.commit(c);
    }
    for o in observations {
        shadow.observe(o);
    }
    shadow.advance(Timestamp::new(u64::MAX))?;
    Ok(shadow.checked())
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

    #[test]
    fn advance_is_incremental_and_rejects_late_arrivals() {
        let a: Arc<str> = Arc::from("a");
        let put = |key, v| (key, Some((a.clone(), Some(v))));
        let facet = |ts, count| Observation::Facet {
            ts: Timestamp::new(ts),
            category: a.clone(),
            count,
        };
        let mut s = Shadow::default();
        // Arrival out of order; a commit and an observation at the same ts: the commit first.
        s.observe(facet(2, 2));
        s.commit(Commit {
            ts: Timestamp::new(2),
            changes: vec![put(2, 1)],
        });
        s.commit(Commit {
            ts: Timestamp::new(1),
            changes: vec![put(1, 1)],
        });
        s.commit(Commit {
            ts: Timestamp::new(3),
            changes: vec![(1, None)],
        });
        s.advance(Timestamp::new(2)).expect("consistent");
        assert_eq!((s.checked(), s.pending()), (1, 1), "ts 3 stays queued");
        s.observe(facet(3, 1));
        s.advance(Timestamp::new(3)).expect("consistent");
        assert_eq!((s.checked(), s.pending()), (2, 0));
        // Anything at or below an advanced watermark is a protocol violation, not skipped.
        s.observe(facet(2, 2));
        assert!(s.advance(Timestamp::new(4)).is_err());
        let mut s = Shadow::default();
        s.advance(Timestamp::new(5)).expect("empty");
        s.commit(Commit {
            ts: Timestamp::new(5),
            changes: vec![put(1, 1)],
        });
        assert!(s.advance(Timestamp::new(6)).is_err(), "late commit");
    }
}
