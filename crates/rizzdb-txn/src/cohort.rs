//! `bitmapist`-style event and retention-cohort analytics (Phase 49–50, `E1`).
//!
//! Each `(event, bucket)` pair is represented as a persistent 64-bit roaring bitmap ([`UserSet`])
//! of user IDs, backed durably by a standard RizzDB table of roaring chunks:
//! `(event TEXT NOT NULL, bucket INT NOT NULL, chunk INT NOT NULL, card INT NOT NULL, data TEXT NOT NULL)`
//! with composite primary key `(event, bucket, chunk)`.
//!
//! - Writes (`mark`, `mark_batch`, `unmark`) are idempotent, transactional, and durable across
//!   crash/reopen, persisting only dirty roaring chunks (up to 65 536 users per chunk row) instead
//!   of one row per mark.
//! - Reads (`count`, `contains`, `users`, `cohort`) evaluate roaring set algebra (`AND`, `OR`,
//!   `XOR`, `AND NOT`, multi-bucket unions) directly on the bitmaps in microseconds without
//!   scanning table rows, while the underlying table remains directly queryable via SQL
//!   (e.g. `SELECT bucket, SUM(card) FROM events WHERE event = 'signup' GROUP BY bucket`).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use rizzdb_base::sync::{RwLock, read, write};
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Result, Row, TableDefInput, TableId, Value,
};
use rizzdb_index::pbitmap::PBitmap;

use crate::{Durability, Engine};

/// Calendar time-bucket helpers (`bitmapist`-style hour/day/week/month bucket indices, Phase 50).
pub struct TimeBucket;

impl TimeBucket {
    /// Hour bucket index from Unix epoch seconds (floor division by 3 600).
    #[inline]
    pub const fn hour(unix_secs: i64) -> i64 {
        unix_secs.div_euclid(3_600)
    }

    /// Day bucket index from Unix epoch seconds (floor division by 86 400).
    #[inline]
    pub const fn day(unix_secs: i64) -> i64 {
        unix_secs.div_euclid(86_400)
    }

    /// Week bucket index from Unix epoch seconds (7-day buckets aligned to Monday 1970-01-05).
    #[inline]
    pub const fn week(unix_secs: i64) -> i64 {
        // 1970-01-01 was Thursday (+3 days from Monday 1969-12-29).
        (Self::day(unix_secs) + 3).div_euclid(7)
    }

    /// Month bucket index (`year * 12 + (month - 1)` for `month` in `1..=12`).
    #[inline]
    pub const fn month(year: i32, month: u32) -> i64 {
        (year as i64) * 12 + (month as i64 - 1)
    }

    /// Day bucket index (days since 1970-01-01) from a proleptic Gregorian `(year, month, day)`.
    pub const fn day_ymd(year: i32, month: u32, day: u32) -> i64 {
        let y = (year as i64) - if month <= 2 { 1 } else { 0 };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = month as i64;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + (day as i64) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
}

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

/// Durable, `bitmapist`-style event & cohort store backed by a RizzDB roaring-chunk table
/// `(event TEXT, bucket INT, chunk INT, card INT, data TEXT)` with composite primary key
/// `(event, bucket, chunk)`.
pub struct EventStore {
    engine: Arc<Engine>,
    table_id: TableId,
    table_name: String,
    durability: Durability,
    bitmaps: RwLock<BTreeMap<(String, i64), PBitmap>>,
}

impl EventStore {
    /// Opens (or creates) an event store backed by `table_name` in `engine` with default
    /// [`Durability::Sync`].
    ///
    /// If `table_name` already exists, its roaring chunk rows are scanned once to reconstruct the
    /// in-memory roaring bitmaps. If it does not exist, a new table
    /// `(event TEXT NOT NULL, bucket INT NOT NULL, chunk INT NOT NULL, card INT NOT NULL, data TEXT NOT NULL)`
    /// with composite primary key `(event, bucket, chunk)` is created.
    ///
    /// # Errors
    ///
    /// Propagates DDL/scan errors or `Error::InvalidSchema` if an existing table with the same
    /// name has an incompatible schema.
    pub fn open(engine: Arc<Engine>, table_name: &str) -> Result<Self> {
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
                            name: "chunk".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "card".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "data".to_owned(),
                            data_type: DataType::Text,
                            nullable: false,
                        },
                    ],
                    primary_key: vec![ColumnId::new(0), ColumnId::new(1), ColumnId::new(2)],
                })?;
                tid
            }
            Err(e) => return Err(e),
        };

        // Rebuild roaring bitmaps directly from persisted roaring chunks.
        let ro = engine.begin_read_only();
        let def = ro.table_def(table_id)?;
        let rows = ro.scan(table_id)?;
        drop(ro);

        let mut bitmaps: BTreeMap<(String, i64), PBitmap> = BTreeMap::new();
        for (_, row) in rows {
            if def.columns.len() < 5 {
                return Err(Error::InvalidSchema {
                    message: format!(
                        "table {table_name:?} does not match EventStore chunk schema (event, bucket, chunk, card, data)"
                    ),
                });
            }
            let (Value::Text(ev), Value::Int64(bucket), Value::Int64(chunk_hi), Value::Text(b64)) = (
                row.slot(&def, ColumnId::new(0)),
                row.slot(&def, ColumnId::new(1)),
                row.slot(&def, ColumnId::new(2)),
                row.slot(&def, ColumnId::new(4)),
            ) else {
                return Err(Error::InvalidSchema {
                    message: format!(
                        "table {table_name:?} does not match EventStore chunk schema (event, bucket, chunk, card, data)"
                    ),
                });
            };
            let hi = u64::try_from(*chunk_hi).map_err(|_| Error::InvalidSchema {
                message: format!("negative chunk key {chunk_hi} in EventStore {table_name:?}"),
            })?;
            let bytes = base64_decode(b64).map_err(|msg| Error::InvalidSchema {
                message: format!("corrupt chunk encoding in EventStore {table_name:?}: {msg}"),
            })?;
            bitmaps
                .entry((ev.to_string(), *bucket))
                .or_default()
                .set_chunk_bytes(hi, &bytes)
                .map_err(|msg| Error::InvalidSchema { message: msg })?;
        }

        Ok(Self {
            engine,
            table_id,
            table_name: table_name.to_owned(),
            durability: Durability::Sync,
            bitmaps: RwLock::new(bitmaps),
        })
    }

    /// Configures commit durability ([`Durability::Sync`] by default, or [`Durability::Async`]
    /// for WAL-buffered high-rate marking).
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Updates commit durability for subsequent `mark`/`mark_batch`/`unmark` calls.
    pub fn set_durability(&mut self, durability: Durability) {
        self.durability = durability;
    }

    /// Flushes any buffered [`Durability::Async`] commits to durable WAL storage.
    pub fn flush(&self) -> Result<()> {
        let _ = self.engine.sync()?;
        Ok(())
    }

    /// Underlying RizzDB table name (queryable directly via SQL, e.g. `SUM(card)`).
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
        Ok(self.mark_batch(&[(event, bucket, user_id)])? == 1)
    }

    /// Durably marks a batch of `(event, bucket, user_id)` tuples in a single transaction,
    /// persisting only the dirty roaring chunks. Returns the count of newly inserted marks.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` if any `user_id > i64::MAX as u64` or propagates commit
    /// errors.
    pub fn mark_batch(&self, marks: &[(&str, i64, u64)]) -> Result<usize> {
        if marks.is_empty() {
            return Ok(0);
        }

        // Stage mutations on O(1)-cloned PBitmaps so a failed commit never mutates live state.
        let mut staged: BTreeMap<(String, i64), PBitmap> = BTreeMap::new();
        let mut dirty_chunks: BTreeSet<(String, i64, u64)> = BTreeSet::new();
        let mut inserted = 0usize;
        {
            let guard = read(&self.bitmaps);
            for &(event, bucket, user_id) in marks {
                if user_id > i64::MAX as u64 {
                    return Err(Error::InvalidQuery {
                        message: format!("user_id {user_id} exceeds i64::MAX"),
                    });
                }
                let key = (event.to_owned(), bucket);
                let bm = staged
                    .entry(key.clone())
                    .or_insert_with(|| guard.get(&key).cloned().unwrap_or_default());
                if bm.insert(user_id) {
                    inserted += 1;
                    dirty_chunks.insert((key.0, key.1, user_id >> 16));
                }
            }
        }
        if inserted == 0 {
            return Ok(0);
        }

        // Persist only the dirty roaring chunks in a single RizzDB transaction.
        let mut tx = self.engine.begin();
        tx.set_durability(self.durability);
        for (event, bucket, hi) in &dirty_chunks {
            let bm = staged
                .get(&(event.clone(), *bucket))
                .expect("dirty chunk has staged bitmap");
            let (card, bytes) = bm.chunk_bytes(*hi).expect("inserted chunk is non-empty");
            let pk = [
                Value::text(event),
                Value::Int64(*bucket),
                Value::Int64(*hi as i64),
            ];
            let row = Row::new(vec![
                pk[0].clone(),
                pk[1].clone(),
                pk[2].clone(),
                Value::Int64(card as i64),
                Value::text(&base64_encode(&bytes)),
            ]);
            if let Some((row_id, _)) = tx.get_by_pk(self.table_id, &pk)? {
                tx.update(self.table_id, row_id, row)?;
            } else {
                tx.insert(self.table_id, row)?;
            }
        }
        tx.commit()?;

        let mut guard = write(&self.bitmaps);
        for (key, bm) in staged {
            guard.insert(key, bm);
        }
        Ok(inserted)
    }

    /// Durably removes `(event, bucket, user_id)`. Returns `true` if it was present.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` if `user_id > i64::MAX as u64` or propagates commit errors.
    pub fn unmark(&self, event: &str, bucket: i64, user_id: u64) -> Result<bool> {
        if user_id > i64::MAX as u64 {
            return Err(Error::InvalidQuery {
                message: format!("user_id {user_id} exceeds i64::MAX"),
            });
        }
        let key = (event.to_owned(), bucket);
        let mut updated_bm = {
            let guard = read(&self.bitmaps);
            let Some(bm) = guard.get(&key) else {
                return Ok(false);
            };
            if !bm.contains(user_id) {
                return Ok(false);
            }
            bm.clone()
        };
        updated_bm.remove(user_id);

        let hi = user_id >> 16;
        let pk = [
            Value::text(event),
            Value::Int64(bucket),
            Value::Int64(hi as i64),
        ];
        let mut tx = self.engine.begin();
        tx.set_durability(self.durability);
        match updated_bm.chunk_bytes(hi) {
            Some((card, bytes)) => {
                let row = Row::new(vec![
                    pk[0].clone(),
                    pk[1].clone(),
                    pk[2].clone(),
                    Value::Int64(card as i64),
                    Value::text(&base64_encode(&bytes)),
                ]);
                if let Some((row_id, _)) = tx.get_by_pk(self.table_id, &pk)? {
                    tx.update(self.table_id, row_id, row)?;
                } else {
                    tx.insert(self.table_id, row)?;
                }
            }
            None => {
                if let Some((row_id, _)) = tx.get_by_pk(self.table_id, &pk)? {
                    tx.delete(self.table_id, row_id)?;
                }
            }
        }
        tx.commit()?;

        let mut guard = write(&self.bitmaps);
        if updated_bm.is_empty() {
            guard.remove(&key);
        } else {
            guard.insert(key, updated_bm);
        }
        Ok(true)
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

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((triple >> 18) & 0x3F) as usize]);
        out.push(B64_ENC[((triple >> 12) & 0x3F) as usize]);
        out.push(if chunk.len() > 1 {
            B64_ENC[((triple >> 6) & 0x3F) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            B64_ENC[(triple & 0x3F) as usize]
        } else {
            b'='
        });
    }
    String::from_utf8(out).expect("base64 is valid ASCII/UTF-8")
}

fn b64_val(b: u8) -> std::result::Result<u32, String> {
    match b {
        b'A'..=b'Z' => Ok((b - b'A') as u32),
        b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
        b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 byte {b}")),
    }
}

fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".to_owned());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for quad in bytes.as_chunks::<4>().0 {
        let v0 = b64_val(quad[0])?;
        let v1 = b64_val(quad[1])?;
        let pad2 = quad[2] == b'=';
        let pad3 = quad[3] == b'=';
        let v2 = if pad2 { 0 } else { b64_val(quad[2])? };
        let v3 = if pad3 { 0 } else { b64_val(quad[3])? };
        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xFF) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if !pad3 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}
