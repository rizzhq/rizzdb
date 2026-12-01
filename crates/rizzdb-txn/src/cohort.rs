//! `bitmapist`-style event and retention-cohort analytics (Phase 49–51, `E1`).
//!
//! Each `(event, bucket)` pair is represented as a persistent 64-bit roaring bitmap ([`UserSet`])
//! of user IDs, backed durably by a standard RizzDB table of raw binary roaring chunks:
//! `(event TEXT NOT NULL, bucket INT NOT NULL, chunk INT NOT NULL, card INT NOT NULL, data BLOB NOT NULL)`
//! with composite primary key `(event, bucket, chunk)`.
//!
//! - Writes (`mark`, `mark_batch`, `unmark`) are idempotent, transactional, and durable across
//!   crash/reopen, persisting only dirty roaring chunks (up to 65 536 users per chunk row) instead
//!   of one row per mark.
//! - Reads (`count`, `contains`, `users`, `cohort`) evaluate roaring set algebra (`AND`, `OR`,
//!   `XOR`, `AND NOT`, multi-bucket unions) directly on the bitmaps in microseconds without
//!   scanning table rows, while the underlying table remains directly queryable via SQL
//!   (e.g. `SELECT bucket, SUM(card) FROM events WHERE event = 'signup' GROUP BY bucket`).
//! - Long-history workloads can use [`EventStore::open_lazy`] or
//!   [`EventStore::with_max_cached_buckets`] to bound in-memory bitmaps with LRU eviction and
//!   on-demand PK prefix loading from LSM.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, Range};
use std::sync::Arc;

use rizzdb_base::sync::{RwLock, read, write};
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Key, KeyRange, Result, Row, TableDefInput, TableId, Value,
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

struct BucketEntry {
    bitmap: PBitmap,
    last_access: u64,
}

struct BucketCache {
    entries: BTreeMap<(String, i64), BucketEntry>,
    clock: u64,
    max_entries: Option<usize>,
    may_have_cold: bool,
    evictions: u64,
}

impl BucketCache {
    fn new(max_entries: Option<usize>, may_have_cold: bool) -> Self {
        Self {
            entries: BTreeMap::new(),
            clock: 0,
            max_entries,
            may_have_cold,
            evictions: 0,
        }
    }

    fn get(&self, key: &(String, i64)) -> Option<&PBitmap> {
        self.entries.get(key).map(|e| &e.bitmap)
    }

    fn insert(&mut self, key: (String, i64), bitmap: PBitmap) {
        self.clock += 1;
        let tick = self.clock;
        self.entries.insert(
            key,
            BucketEntry {
                bitmap,
                last_access: tick,
            },
        );
        self.evict_if_needed();
    }

    fn touch(&mut self, key: &(String, i64)) {
        if let Some(entry) = self.entries.get_mut(key) {
            self.clock += 1;
            entry.last_access = self.clock;
        }
    }

    fn evict_if_needed(&mut self) {
        let Some(limit) = self.max_entries else {
            return;
        };
        while self.entries.len() > limit {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_access)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
            self.evictions += 1;
            self.may_have_cold = true;
        }
    }
}

/// Durable, `bitmapist`-style event & cohort store backed by a RizzDB roaring-chunk table
/// `(event TEXT, bucket INT, chunk INT, card INT, data BLOB)` with composite primary key
/// `(event, bucket, chunk)`.
pub struct EventStore {
    engine: Arc<Engine>,
    table_id: TableId,
    table_name: String,
    durability: Durability,
    cache: RwLock<BucketCache>,
}

impl EventStore {
    /// Opens (or creates) an event store backed by `table_name` in `engine` with default
    /// [`Durability::Sync`].
    ///
    /// If `table_name` already exists, its roaring chunk rows are scanned once to reconstruct the
    /// in-memory roaring bitmaps. If it does not exist, a new table
    /// `(event TEXT NOT NULL, bucket INT NOT NULL, chunk INT NOT NULL, card INT NOT NULL, data BLOB NOT NULL)`
    /// with composite primary key `(event, bucket, chunk)` is created.
    ///
    /// For long-history datasets where only a hot subset of `(event, bucket)` pairs should stay in
    /// RAM, use [`EventStore::open_lazy`] or [`EventStore::with_max_cached_buckets`].
    ///
    /// # Errors
    ///
    /// Propagates DDL/scan errors or `Error::InvalidSchema` if an existing table with the same
    /// name has an incompatible schema.
    pub fn open(engine: Arc<Engine>, table_name: &str) -> Result<Self> {
        Self::open_inner(engine, table_name, None, false)
    }

    /// Opens (or creates) an event store in O(1) without scanning existing chunks on startup,
    /// loading cold `(event, bucket)` bitmaps on-demand via PK prefix range scans and evicting
    /// least-recently-used entries once `max_cached_buckets` is exceeded.
    ///
    /// # Errors
    ///
    /// Propagates DDL errors or `Error::InvalidSchema` if an existing table with the same name
    /// has an incompatible schema.
    pub fn open_lazy(
        engine: Arc<Engine>,
        table_name: &str,
        max_cached_buckets: usize,
    ) -> Result<Self> {
        Self::open_inner(engine, table_name, Some(max_cached_buckets.max(1)), true)
    }

    fn open_inner(
        engine: Arc<Engine>,
        table_name: &str,
        max_cached_buckets: Option<usize>,
        lazy: bool,
    ) -> Result<Self> {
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
                            data_type: DataType::Bytes,
                            nullable: false,
                        },
                    ],
                    primary_key: vec![ColumnId::new(0), ColumnId::new(1), ColumnId::new(2)],
                })?;
                tid
            }
            Err(e) => return Err(e),
        };

        let ro = engine.begin_read_only();
        let def = ro.table_def(table_id)?;
        validate_chunk_schema(&def, table_name)?;
        if lazy {
            drop(ro);
            return Ok(Self {
                engine,
                table_id,
                table_name: table_name.to_owned(),
                durability: Durability::Sync,
                cache: RwLock::new(BucketCache::new(max_cached_buckets, true)),
            });
        }

        // Eagerly rebuild roaring bitmaps directly from persisted binary roaring chunks.
        let rows = ro.scan(table_id)?;
        drop(ro);

        let mut raw_map: BTreeMap<(String, i64), PBitmap> = BTreeMap::new();
        for (_, row) in rows {
            let (Value::Text(ev), Value::Int64(bucket), Value::Int64(chunk_hi), Value::Bytes(raw)) = (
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
            raw_map
                .entry((ev.to_string(), *bucket))
                .or_default()
                .set_chunk_bytes(hi, raw)
                .map_err(|msg| Error::InvalidSchema { message: msg })?;
        }

        let mut cache = BucketCache::new(max_cached_buckets, false);
        for (k, bm) in raw_map {
            cache.insert(k, bm);
        }

        Ok(Self {
            engine,
            table_id,
            table_name: table_name.to_owned(),
            durability: Durability::Sync,
            cache: RwLock::new(cache),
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

    /// Configures the maximum number of `(event, bucket)` bitmaps kept hot in memory (`None` =
    /// unlimited). Evicts least-recently-used entries immediately if currently over the limit.
    pub fn with_max_cached_buckets(self, max_cached_buckets: Option<usize>) -> Self {
        {
            let mut guard = write(&self.cache);
            guard.max_entries = max_cached_buckets.map(|n| n.max(1));
            guard.evict_if_needed();
        }
        self
    }

    /// Number of `(event, bucket)` bitmaps currently resident in the in-memory cache.
    pub fn cached_buckets(&self) -> usize {
        read(&self.cache).entries.len()
    }

    /// Total number of cold LRU evictions performed since opening this handle.
    pub fn evictions(&self) -> u64 {
        read(&self.cache).evictions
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

    /// Loads one cold `(event, bucket)` from LSM via PK prefix range scan on `(event, bucket, ..)`.
    fn load_bucket_from_disk(&self, event: &str, bucket: i64) -> Result<PBitmap> {
        let ro = self.engine.begin_read_only();
        let def = ro.table_def(self.table_id)?;
        let lo = Key::encode(
            &def,
            &[
                Value::text(event),
                Value::Int64(bucket),
                Value::Int64(i64::MIN),
            ],
        )?;
        let hi = Key::encode(
            &def,
            &[
                Value::text(event),
                Value::Int64(bucket),
                Value::Int64(i64::MAX),
            ],
        )?;
        let range = KeyRange {
            lower: Bound::Included(lo),
            upper: Bound::Included(hi),
        };
        let rows = ro.scan_range(self.table_id, &range)?;
        drop(ro);

        let mut bm = PBitmap::new();
        for (_, row) in rows {
            let (Value::Int64(chunk_hi), Value::Bytes(raw)) = (
                row.slot(&def, ColumnId::new(2)),
                row.slot(&def, ColumnId::new(4)),
            ) else {
                return Err(Error::InvalidSchema {
                    message: format!("corrupt chunk row in EventStore {:?}", self.table_name),
                });
            };
            let hi = u64::try_from(*chunk_hi).map_err(|_| Error::InvalidSchema {
                message: format!(
                    "negative chunk key {chunk_hi} in EventStore {:?}",
                    self.table_name
                ),
            })?;
            bm.set_chunk_bytes(hi, raw)
                .map_err(|msg| Error::InvalidSchema { message: msg })?;
        }
        Ok(bm)
    }

    /// Ensures every `(event, bucket)` in `keys` is present in the hot cache when cold buckets
    /// may exist on disk, returning any I/O or decode error.
    fn ensure_loaded(&self, keys: &[(String, i64)]) -> Result<()> {
        let missing: Vec<(String, i64)> = {
            let guard = read(&self.cache);
            if !guard.may_have_cold {
                return Ok(());
            }
            keys.iter()
                .filter(|k| !guard.entries.contains_key(*k))
                .cloned()
                .collect()
        };
        if missing.is_empty() {
            // Update LRU recency only when bounded.
            if read(&self.cache).max_entries.is_some() {
                let mut guard = write(&self.cache);
                for k in keys {
                    guard.touch(k);
                }
            }
            return Ok(());
        }
        let mut loaded = Vec::with_capacity(missing.len());
        for (ev, b) in missing {
            let bm = self.load_bucket_from_disk(&ev, b)?;
            loaded.push(((ev, b), bm));
        }
        let mut guard = write(&self.cache);
        for (k, bm) in loaded {
            guard.insert(k, bm);
        }
        for k in keys {
            guard.touch(k);
        }
        Ok(())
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

        // If cold buckets may exist on disk, ensure touched (event, bucket) pairs are loaded first
        // so we merge with existing chunks rather than overwriting them.
        if read(&self.cache).may_have_cold {
            let mut uniq: BTreeSet<(String, i64)> = BTreeSet::new();
            for &(ev, b, _) in marks {
                uniq.insert((ev.to_owned(), b));
            }
            let keys: Vec<(String, i64)> = uniq.into_iter().collect();
            self.ensure_loaded(&keys)?;
        }

        // Stage mutations on O(1)-cloned PBitmaps so a failed commit never mutates live state.
        let mut staged: BTreeMap<(String, i64), PBitmap> = BTreeMap::new();
        let mut dirty_chunks: BTreeSet<(String, i64, u64)> = BTreeSet::new();
        let mut inserted = 0usize;
        {
            let guard = read(&self.cache);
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

        // Persist only the dirty roaring chunks as raw binary BLOBs in one RizzDB transaction.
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
                Value::bytes(bytes),
            ]);
            if let Some((row_id, _)) = tx.get_by_pk(self.table_id, &pk)? {
                tx.update(self.table_id, row_id, row)?;
            } else {
                tx.insert(self.table_id, row)?;
            }
        }
        tx.commit()?;

        let mut guard = write(&self.cache);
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
        self.ensure_loaded(std::slice::from_ref(&key))?;
        let mut updated_bm = {
            let guard = read(&self.cache);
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
                    Value::bytes(bytes),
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

        let mut guard = write(&self.cache);
        if updated_bm.is_empty() && !guard.may_have_cold {
            guard.entries.remove(&key);
        } else {
            guard.insert(key, updated_bm);
        }
        Ok(true)
    }

    fn ensure_expr_loaded(&self, expr: &EventExpr) {
        if !read(&self.cache).may_have_cold {
            return;
        }
        let mut keys = Vec::new();
        collect_expr_keys(expr, &mut keys);
        let _ = self.ensure_loaded(&keys);
    }

    /// Evaluates the cardinality (`COUNT`) of `expr`, using zero-materialization popcounts for
    /// single-event and two-event binary set operations.
    pub fn count(&self, expr: &EventExpr) -> u64 {
        self.ensure_expr_loaded(expr);
        let guard = read(&self.cache);
        eval_count(&guard, expr)
    }

    /// Evaluates whether `user_id` satisfies `expr` in O(1) per leaf without materializing sets.
    pub fn contains(&self, expr: &EventExpr, user_id: u64) -> bool {
        self.ensure_expr_loaded(expr);
        let guard = read(&self.cache);
        eval_contains(&guard, expr, user_id)
    }

    /// Materializes the roaring [`UserSet`] of all user IDs matching `expr`.
    pub fn users(&self, expr: &EventExpr) -> UserSet {
        self.ensure_expr_loaded(expr);
        let guard = read(&self.cache);
        UserSet(eval_bitmap(&guard, expr))
    }

    fn get_bitmap(&self, event: &str, bucket: i64) -> PBitmap {
        let key = (event.to_owned(), bucket);
        let _ = self.ensure_loaded(std::slice::from_ref(&key));
        read(&self.cache).get(&key).cloned().unwrap_or_default()
    }

    /// Computes a full retention [`CohortTable`] using direct roaring `PBitmap::and_len`
    /// intersections (zero bitmap materialization).
    pub fn cohort(&self, query: &CohortQuery) -> CohortTable {
        if read(&self.cache).may_have_cold {
            let mut rows = Vec::with_capacity(query.num_cohorts);
            for c in 0..query.num_cohorts {
                let bucket = query.start_bucket + c as i64;
                let base_bm = self.get_bitmap(&query.base_event, bucket);
                let base_count = base_bm.len();
                let mut retained = Vec::with_capacity(query.window);
                for offset in 0..query.window {
                    let target_bucket = bucket + offset as i64;
                    let cnt = if base_count == 0 {
                        0
                    } else {
                        let target_bm = self.get_bitmap(&query.target_event, target_bucket);
                        base_bm.and_len(&target_bm)
                    };
                    retained.push(cnt);
                }
                rows.push(CohortRow {
                    bucket,
                    base_count,
                    retained,
                });
            }
            return CohortTable {
                base_event: query.base_event.clone(),
                target_event: query.target_event.clone(),
                rows,
            };
        }

        let guard = read(&self.cache);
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

fn validate_chunk_schema(def: &rizzdb_core::TableDef, table_name: &str) -> Result<()> {
    let ok = def.columns.len() >= 5
        && def.columns[0].data_type == DataType::Text
        && def.columns[1].data_type == DataType::Int64
        && def.columns[2].data_type == DataType::Int64
        && def.columns[3].data_type == DataType::Int64
        && def.columns[4].data_type == DataType::Bytes;
    if !ok {
        return Err(Error::InvalidSchema {
            message: format!(
                "table {table_name:?} does not match EventStore chunk schema (event TEXT, bucket INT, chunk INT, card INT, data BLOB)"
            ),
        });
    }
    Ok(())
}

fn collect_expr_keys(expr: &EventExpr, out: &mut Vec<(String, i64)>) {
    match expr {
        EventExpr::Event { event, bucket } => out.push((event.clone(), *bucket)),
        EventExpr::AnyBucket {
            event,
            start_bucket,
            end_bucket_exclusive,
        } => {
            for b in *start_bucket..*end_bucket_exclusive {
                out.push((event.clone(), b));
            }
        }
        EventExpr::And(a, b)
        | EventExpr::Or(a, b)
        | EventExpr::Xor(a, b)
        | EventExpr::AndNot(a, b) => {
            collect_expr_keys(a, out);
            collect_expr_keys(b, out);
        }
    }
}

fn eval_count(cache: &BucketCache, expr: &EventExpr) -> u64 {
    match expr {
        EventExpr::Event { event, bucket } => {
            cache.get(&(event.clone(), *bucket)).map_or(0, PBitmap::len)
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
            ) => match (cache.get(&(ea.clone(), *ba)), cache.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.and_len(y),
                _ => 0,
            },
            _ => eval_bitmap(cache, a).and_len(&eval_bitmap(cache, b)),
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
            ) => match (cache.get(&(ea.clone(), *ba)), cache.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.or_len(y),
                (Some(x), None) => x.len(),
                (None, Some(y)) => y.len(),
                (None, None) => 0,
            },
            _ => eval_bitmap(cache, a).or_len(&eval_bitmap(cache, b)),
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
            ) => match (cache.get(&(ea.clone(), *ba)), cache.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.xor_len(y),
                (Some(x), None) => x.len(),
                (None, Some(y)) => y.len(),
                (None, None) => 0,
            },
            _ => eval_bitmap(cache, a).xor_len(&eval_bitmap(cache, b)),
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
            ) => match (cache.get(&(ea.clone(), *ba)), cache.get(&(eb.clone(), *bb))) {
                (Some(x), Some(y)) => x.andnot_len(y),
                (Some(x), None) => x.len(),
                (None, _) => 0,
            },
            _ => eval_bitmap(cache, a).andnot_len(&eval_bitmap(cache, b)),
        },
        EventExpr::AnyBucket { .. } => eval_bitmap(cache, expr).len(),
    }
}

fn eval_contains(cache: &BucketCache, expr: &EventExpr, user_id: u64) -> bool {
    match expr {
        EventExpr::Event { event, bucket } => cache
            .get(&(event.clone(), *bucket))
            .is_some_and(|bm| bm.contains(user_id)),
        EventExpr::AnyBucket {
            event,
            start_bucket,
            end_bucket_exclusive,
        } => (*start_bucket..*end_bucket_exclusive).any(|b| {
            cache
                .get(&(event.clone(), b))
                .is_some_and(|bm| bm.contains(user_id))
        }),
        EventExpr::And(a, b) => {
            eval_contains(cache, a, user_id) && eval_contains(cache, b, user_id)
        }
        EventExpr::Or(a, b) => eval_contains(cache, a, user_id) || eval_contains(cache, b, user_id),
        EventExpr::Xor(a, b) => eval_contains(cache, a, user_id) ^ eval_contains(cache, b, user_id),
        EventExpr::AndNot(a, b) => {
            eval_contains(cache, a, user_id) && !eval_contains(cache, b, user_id)
        }
    }
}

fn eval_bitmap(cache: &BucketCache, expr: &EventExpr) -> PBitmap {
    match expr {
        EventExpr::Event { event, bucket } => cache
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
                if let Some(bm) = cache.get(&(event.clone(), b)) {
                    acc = if acc.is_empty() {
                        bm.clone()
                    } else {
                        acc.or(bm)
                    };
                }
            }
            acc
        }
        EventExpr::And(a, b) => eval_bitmap(cache, a).and(&eval_bitmap(cache, b)),
        EventExpr::Or(a, b) => eval_bitmap(cache, a).or(&eval_bitmap(cache, b)),
        EventExpr::Xor(a, b) => eval_bitmap(cache, a).xor(&eval_bitmap(cache, b)),
        EventExpr::AndNot(a, b) => eval_bitmap(cache, a).andnot(&eval_bitmap(cache, b)),
    }
}
