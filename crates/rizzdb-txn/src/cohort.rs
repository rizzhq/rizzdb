//! `bitmapist`-style event and retention-cohort analytics (Phase 49, `E1`).
//!
//! Each `(event, bucket)` pair is represented as a persistent 64-bit roaring bitmap ([`UserSet`])
//! of user IDs, backed durably by a standard RizzDB table `(event TEXT, bucket INT, user_id INT)`
//! with composite primary key `(event, bucket, user_id)`.
//!
//! - Writes (`mark`, `mark_batch`, `unmark`) are idempotent, transactional, and durable across
//!   crash/reopen (rebuilding bitmaps on [`EventStore::open`]).
//! - Reads (`count`, `contains`, `users`, `cohort`) evaluate roaring set algebra (`AND`, `OR`,
//!   `XOR`, `AND NOT`, multi-bucket unions) directly on the bitmaps in microseconds without
//!   scanning table rows, while the underlying table remains fully queryable via SQL.

use std::collections::BTreeMap;
use std::ops::Range;

use rizzdb_base::sync::{RwLock, read, write};
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Result, Row, TableDefInput, TableId, Value,
};
use rizzdb_index::pbitmap::PBitmap;

use crate::Engine;

/// Persistent roaring bitmap of 64-bit user IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserSet(PBitmap);

impl UserSet {
    /// An empty user set.
    pub fn new() -> Self {
        Self(PBitmap::new())
    }

    /// Number of distinct user IDs in this set.
    #[inline]
    pub fn len(&self) -> u64 {
        self.0.len()
    }

    /// Whether the set is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `user_id` is a member of this set.
    #[inline]
    pub fn contains(&self, user_id: u64) -> bool {
        self.0.contains(user_id)
    }

    /// Iterates user IDs in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter()
    }

    /// `self ∩ other`.
    pub fn and(&self, other: &Self) -> Self {
        Self(self.0.and(&other.0))
    }

    /// `self ∪ other`.
    pub fn or(&self, other: &Self) -> Self {
        Self(self.0.or(&other.0))
    }

    /// `self △ other` (symmetric difference).
    pub fn xor(&self, other: &Self) -> Self {
        Self(self.0.xor(&other.0))
    }

    /// `self \ other` (`self AND NOT other`).
    pub fn andnot(&self, other: &Self) -> Self {
        Self(self.0.andnot(&other.0))
    }

    /// `|self ∩ other|` without materializing the intersection.
    #[inline]
    pub fn and_len(&self, other: &Self) -> u64 {
        self.0.and_len(&other.0)
    }

    /// `|self ∪ other|` without materializing the union.
    #[inline]
    pub fn or_len(&self, other: &Self) -> u64 {
        self.0.or_len(&other.0)
    }

    /// `|self △ other|` without materializing the symmetric difference.
    #[inline]
    pub fn xor_len(&self, other: &Self) -> u64 {
        self.0.xor_len(&other.0)
    }

    /// `|self \ other|` without materializing the difference.
    #[inline]
    pub fn andnot_len(&self, other: &Self) -> u64 {
        self.0.andnot_len(&other.0)
    }
}

/// Composable set-algebra expression over `(event, bucket)` user bitmaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventExpr {
    /// Users who performed `event` in `bucket`.
    Event {
        /// Event name (e.g. `"signup"`, `"active"`, `"paid"`).
        event: String,
        /// Time bucket (e.g. day/week/month index).
        bucket: i64,
    },
    /// Union of users who performed `event` in any bucket in `start_bucket..end_bucket_exclusive`.
    AnyBucket {
        /// Event name.
        event: String,
        /// Inclusive start bucket.
        start_bucket: i64,
        /// Exclusive end bucket.
        end_bucket_exclusive: i64,
    },
    /// Set intersection (`A ∩ B`).
    And(Box<EventExpr>, Box<EventExpr>),
    /// Set union (`A ∪ B`).
    Or(Box<EventExpr>, Box<EventExpr>),
    /// Symmetric difference (`A △ B`).
    Xor(Box<EventExpr>, Box<EventExpr>),
    /// Set difference (`A \ B`, i.e. `A AND NOT B`).
    AndNot(Box<EventExpr>, Box<EventExpr>),
}

impl EventExpr {
    /// Users who performed `event` in `bucket`.
    pub fn event(event: impl Into<String>, bucket: i64) -> Self {
        Self::Event {
            event: event.into(),
            bucket,
        }
    }

    /// Users who performed `event` in any bucket within `buckets`.
    pub fn any_bucket(event: impl Into<String>, buckets: Range<i64>) -> Self {
        Self::AnyBucket {
            event: event.into(),
            start_bucket: buckets.start,
            end_bucket_exclusive: buckets.end,
        }
    }

    /// `self ∩ other`.
    pub fn and(self, other: Self) -> Self {
        Self::And(Box::new(self), Box::new(other))
    }

    /// `self ∪ other`.
    pub fn or(self, other: Self) -> Self {
        Self::Or(Box::new(self), Box::new(other))
    }

    /// `self △ other`.
    pub fn xor(self, other: Self) -> Self {
        Self::Xor(Box::new(self), Box::new(other))
    }

    /// `self \ other` (`self AND NOT other`).
    pub fn and_not(self, other: Self) -> Self {
        Self::AndNot(Box::new(self), Box::new(other))
    }
}

/// Specification for a retention cohort table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CohortQuery {
    /// Acquisition/base event defining each cohort (e.g. `"signup"`).
    pub base_event: String,
    /// Retention/target event measured at each offset (e.g. `"active"`).
    pub target_event: String,
    /// First cohort bucket (e.g. week `0`).
    pub start_bucket: i64,
    /// Number of cohort rows (`start_bucket .. start_bucket + num_cohorts`).
    pub num_cohorts: usize,
    /// Number of retention offsets (`0 .. window`, where offset `k` checks `bucket + k`).
    pub window: usize,
}

/// One row in a [`CohortTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CohortRow {
    /// Cohort start bucket.
    pub bucket: i64,
    /// Number of users in `base_event` at `bucket`.
    pub base_count: u64,
    /// Retained counts `|base_event@bucket ∩ target_event@(bucket + offset)|` for `0..window`.
    pub retained: Vec<u64>,
}

impl CohortRow {
    /// Retention percentage (`0.0..=100.0`) at `offset`, or `0.0` if `base_count == 0`.
    pub fn retention_pct(&self, offset: usize) -> f64 {
        if self.base_count == 0 {
            return 0.0;
        }
        let r = self.retained.get(offset).copied().unwrap_or(0);
        (r as f64) * 100.0 / (self.base_count as f64)
    }
}

/// Result of [`EventStore::cohort`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CohortTable {
    /// Base event name.
    pub base_event: String,
    /// Target event name.
    pub target_event: String,
    /// One row per cohort bucket in ascending order.
    pub rows: Vec<CohortRow>,
}

/// Durable, `bitmapist`-style event & cohort store backed by a RizzDB table
/// `(event TEXT, bucket INT, user_id INT)` with composite primary key `(event, bucket, user_id)`.
pub struct EventStore {
    engine: std::sync::Arc<Engine>,
    table_id: TableId,
    table_name: String,
    bitmaps: RwLock<BTreeMap<(String, i64), PBitmap>>,
}

impl EventStore {
    /// Opens (or creates) an event store backed by `table_name` in `engine`.
    ///
    /// If `table_name` already exists, its rows are scanned once to reconstruct the in-memory
    /// roaring bitmaps. If it does not exist, a new table `(event TEXT NOT NULL, bucket INT NOT
    /// NULL, user_id INT NOT NULL)` with composite primary key `(event, bucket, user_id)` is
    /// created.
    ///
    /// # Errors
    ///
    /// Propagates DDL/scan errors or `Error::InvalidSchema` if an existing table with the same
    /// name has an incompatible schema.
    pub fn open(engine: std::sync::Arc<Engine>, table_name: &str) -> Result<Self> {
        let ro = engine.begin_read_only();
        let existing = ro.table(table_name);
        drop(ro);

        let table_id = match existing {
            Ok(tid) => tid,
            Err(Error::UnknownTableName { .. }) => {
                let (tid, _) = engine.create_table(TableDefInput {
                    name: table_name.to_owned(),
                    columns: vec![
                        ColumnDef {
                            name: "event".to_owned(),
                            data_type: DataType::Text,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "bucket".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "user_id".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                    ],
                    primary_key: vec![ColumnId::new(0), ColumnId::new(1), ColumnId::new(2)],
                })?;
                tid
            }
            Err(e) => return Err(e),
        };

        // Rebuild roaring bitmaps from durable table state.
        let ro = engine.begin_read_only();
        let def = ro.table_def(table_id)?;
        let rows = ro.scan(table_id)?;
        drop(ro);

        let mut bitmaps: BTreeMap<(String, i64), PBitmap> = BTreeMap::new();
        for (_, row) in rows {
            let (Value::Text(ev), Value::Int64(bucket), Value::Int64(uid)) = (
                row.slot(&def, ColumnId::new(0)),
                row.slot(&def, ColumnId::new(1)),
                row.slot(&def, ColumnId::new(2)),
            ) else {
                return Err(Error::InvalidSchema {
                    message: format!(
                        "table {table_name:?} does not match EventStore schema (event TEXT, bucket INT, user_id INT)"
                    ),
                });
            };
            if let Ok(u) = u64::try_from(*uid) {
                bitmaps
                    .entry((ev.to_string(), *bucket))
                    .or_default()
                    .insert(u);
            }
        }

        Ok(Self {
            engine,
            table_id,
            table_name: table_name.to_owned(),
            bitmaps: RwLock::new(bitmaps),
        })
    }

    /// Underlying RizzDB table name (queryable directly via SQL).
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    /// Durably marks `(event, bucket, user_id)`. Returns `true` if newly marked, `false` if
    /// already present (idempotent, skipping the write transaction).
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` if `user_id > i64::MAX as u64` or propagates commit errors.
    pub fn mark(&self, event: &str, bucket: i64, user_id: u64) -> Result<bool> {
        let uid_i64 = i64::try_from(user_id).map_err(|_| Error::InvalidQuery {
            message: format!("user_id {user_id} exceeds i64::MAX"),
        })?;
        {
            let guard = read(&self.bitmaps);
            if guard
                .get(&(event.to_owned(), bucket))
                .is_some_and(|bm| bm.contains(user_id))
            {
                return Ok(false);
            }
        }
        let mut tx = self.engine.begin();
        let key = [
            Value::text(event),
            Value::Int64(bucket),
            Value::Int64(uid_i64),
        ];
        if tx.get_by_pk(self.table_id, &key)?.is_none() {
            tx.insert(self.table_id, Row::new(key.to_vec()))?;
            tx.commit()?;
        }
        let mut guard = write(&self.bitmaps);
        Ok(guard
            .entry((event.to_owned(), bucket))
            .or_default()
            .insert(user_id))
    }

    /// Durably marks a batch of `(event, bucket, user_id)` tuples in a single transaction,
    /// deduplicating against both the batch and existing bitmaps. Returns the count of newly
    /// inserted marks.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` if any `user_id > i64::MAX as u64` or propagates commit
    /// errors.
    pub fn mark_batch(&self, marks: &[(&str, i64, u64)]) -> Result<usize> {
        if marks.is_empty() {
            return Ok(0);
        }
        let mut pending: Vec<(String, i64, u64, i64)> = Vec::new();
        {
            let guard = read(&self.bitmaps);
            let mut seen_in_batch: BTreeMap<(&str, i64), PBitmap> = BTreeMap::new();
            for &(event, bucket, user_id) in marks {
                let uid_i64 = i64::try_from(user_id).map_err(|_| Error::InvalidQuery {
                    message: format!("user_id {user_id} exceeds i64::MAX"),
                })?;
                let already = guard
                    .get(&(event.to_owned(), bucket))
                    .is_some_and(|bm| bm.contains(user_id));
                if already {
                    continue;
                }
                if seen_in_batch
                    .entry((event, bucket))
                    .or_default()
                    .insert(user_id)
                {
                    pending.push((event.to_owned(), bucket, user_id, uid_i64));
                }
            }
        }
        if pending.is_empty() {
            return Ok(0);
        }
        let mut tx = self.engine.begin();
        for (event, bucket, _, uid_i64) in &pending {
            tx.insert(
                self.table_id,
                Row::new(vec![
                    Value::text(event),
                    Value::Int64(*bucket),
                    Value::Int64(*uid_i64),
                ]),
            )?;
        }
        tx.commit()?;

        let mut guard = write(&self.bitmaps);
        let mut inserted = 0;
        for (event, bucket, user_id, _) in pending {
            if guard.entry((event, bucket)).or_default().insert(user_id) {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    /// Durably removes `(event, bucket, user_id)`. Returns `true` if it was present.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` if `user_id > i64::MAX as u64` or propagates commit errors.
    pub fn unmark(&self, event: &str, bucket: i64, user_id: u64) -> Result<bool> {
        let uid_i64 = i64::try_from(user_id).map_err(|_| Error::InvalidQuery {
            message: format!("user_id {user_id} exceeds i64::MAX"),
        })?;
        let key = [
            Value::text(event),
            Value::Int64(bucket),
            Value::Int64(uid_i64),
        ];
        let mut tx = self.engine.begin();
        let Some((row_id, _)) = tx.get_by_pk(self.table_id, &key)? else {
            return Ok(false);
        };
        tx.delete(self.table_id, row_id)?;
        tx.commit()?;

        let mut guard = write(&self.bitmaps);
        let removed = guard
            .get_mut(&(event.to_owned(), bucket))
            .is_some_and(|bm| bm.remove(user_id));
        Ok(removed)
    }

    /// Evaluates the cardinality (`COUNT`) of `expr`, using zero-materialization popcounts for
    /// single-event and two-event binary set operations.
    pub fn count(&self, expr: &EventExpr) -> u64 {
        let guard = read(&self.bitmaps);
        eval_count(&guard, expr)
    }

    /// Evaluates whether `user_id` satisfies `expr` in O(1) per leaf without materializing sets.
    pub fn contains(&self, expr: &EventExpr, user_id: u64) -> bool {
        let guard = read(&self.bitmaps);
        eval_contains(&guard, expr, user_id)
    }

    /// Materializes the roaring [`UserSet`] of all user IDs matching `expr`.
    pub fn users(&self, expr: &EventExpr) -> UserSet {
        let guard = read(&self.bitmaps);
        UserSet(eval_bitmap(&guard, expr))
    }

    /// Computes a full retention [`CohortTable`] using direct roaring `PBitmap::and_len`
    /// intersections (zero bitmap materialization).
    pub fn cohort(&self, query: &CohortQuery) -> CohortTable {
        let guard = read(&self.bitmaps);
        let mut rows = Vec::with_capacity(query.num_cohorts);
        for c in 0..query.num_cohorts {
            let bucket = query.start_bucket + c as i64;
            let base_bm = guard.get(&(query.base_event.clone(), bucket));
            let base_count = base_bm.map_or(0, PBitmap::len);
            let mut retained = Vec::with_capacity(query.window);
            for offset in 0..query.window {
                let target_bucket = bucket + offset as i64;
                let cnt = match (
                    base_bm,
                    guard.get(&(query.target_event.clone(), target_bucket)),
                ) {
                    (Some(a), Some(b)) => a.and_len(b),
                    _ => 0,
                };
                retained.push(cnt);
            }
            rows.push(CohortRow {
                bucket,
                base_count,
                retained,
            });
        }
        CohortTable {
            base_event: query.base_event.clone(),
            target_event: query.target_event.clone(),
            rows,
        }
    }
}

fn eval_count(map: &BTreeMap<(String, i64), PBitmap>, expr: &EventExpr) -> u64 {
    match expr {
        EventExpr::Event { event, bucket } => {
            map.get(&(event.clone(), *bucket)).map_or(0, PBitmap::len)
        }
        EventExpr::And(a, b) => match (a.as_ref(), b.as_ref()) {
            (
                EventExpr::Event {
                    event: ea,
                    bucket: ba,
                },
                EventExpr::Event {
                    event: eb,
                    bucket: bb,
                },
            ) => match (map.get(&(ea.clone(), *ba)), map.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.and_len(y),
                _ => 0,
            },
            _ => eval_bitmap(map, a).and_len(&eval_bitmap(map, b)),
        },
        EventExpr::Or(a, b) => match (a.as_ref(), b.as_ref()) {
            (
                EventExpr::Event {
                    event: ea,
                    bucket: ba,
                },
                EventExpr::Event {
                    event: eb,
                    bucket: bb,
                },
            ) => match (map.get(&(ea.clone(), *ba)), map.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.or_len(y),
                (Some(x), None) => x.len(),
                (None, Some(y)) => y.len(),
                (None, None) => 0,
            },
            _ => eval_bitmap(map, a).or_len(&eval_bitmap(map, b)),
        },
        EventExpr::Xor(a, b) => match (a.as_ref(), b.as_ref()) {
            (
                EventExpr::Event {
                    event: ea,
                    bucket: ba,
                },
                EventExpr::Event {
                    event: eb,
                    bucket: bb,
                },
            ) => match (map.get(&(ea.clone(), *ba)), map.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.xor_len(y),
                (Some(x), None) => x.len(),
                (None, Some(y)) => y.len(),
                (None, None) => 0,
            },
            _ => eval_bitmap(map, a).xor_len(&eval_bitmap(map, b)),
        },
        EventExpr::AndNot(a, b) => match (a.as_ref(), b.as_ref()) {
            (
                EventExpr::Event {
                    event: ea,
                    bucket: ba,
                },
                EventExpr::Event {
                    event: eb,
                    bucket: bb,
                },
            ) => match (map.get(&(ea.clone(), *ba)), map.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.andnot_len(y),
                (Some(x), None) => x.len(),
                (None, _) => 0,
            },
            _ => eval_bitmap(map, a).andnot_len(&eval_bitmap(map, b)),
        },
        EventExpr::AnyBucket { .. } => eval_bitmap(map, expr).len(),
    }
}

fn eval_contains(map: &BTreeMap<(String, i64), PBitmap>, expr: &EventExpr, user_id: u64) -> bool {
    match expr {
        EventExpr::Event { event, bucket } => map
            .get(&(event.clone(), *bucket))
            .is_some_and(|bm| bm.contains(user_id)),
        EventExpr::AnyBucket {
            event,
            start_bucket,
            end_bucket_exclusive,
        } => (*start_bucket..*end_bucket_exclusive).any(|b| {
            map.get(&(event.clone(), b))
                .is_some_and(|bm| bm.contains(user_id))
        }),
        EventExpr::And(a, b) => eval_contains(map, a, user_id) && eval_contains(map, b, user_id),
        EventExpr::Or(a, b) => eval_contains(map, a, user_id) || eval_contains(map, b, user_id),
        EventExpr::Xor(a, b) => eval_contains(map, a, user_id) ^ eval_contains(map, b, user_id),
        EventExpr::AndNot(a, b) => {
            eval_contains(map, a, user_id) && !eval_contains(map, b, user_id)
        }
    }
}

fn eval_bitmap(map: &BTreeMap<(String, i64), PBitmap>, expr: &EventExpr) -> PBitmap {
    match expr {
        EventExpr::Event { event, bucket } => map
            .get(&(event.clone(), *bucket))
            .cloned()
            .unwrap_or_default(),
        EventExpr::AnyBucket {
            event,
            start_bucket,
            end_bucket_exclusive,
        } => {
            let mut acc = PBitmap::new();
            for b in *start_bucket..*end_bucket_exclusive {
                if let Some(bm) = map.get(&(event.clone(), b)) {
                    acc = if acc.is_empty() {
                        bm.clone()
                    } else {
                        acc.or(bm)
                    };
                }
            }
            acc
        }
        EventExpr::And(a, b) => eval_bitmap(map, a).and(&eval_bitmap(map, b)),
        EventExpr::Or(a, b) => eval_bitmap(map, a).or(&eval_bitmap(map, b)),
        EventExpr::Xor(a, b) => eval_bitmap(map, a).xor(&eval_bitmap(map, b)),
        EventExpr::AndNot(a, b) => eval_bitmap(map, a).andnot(&eval_bitmap(map, b)),
    }
}
