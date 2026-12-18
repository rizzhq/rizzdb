#![allow(dead_code)]
//! Generic engine-managed sidecar index lifecycle (`ADR-0063`).
//!
//! Unifies the concurrency, buffering, persistence, memory-budget fallback, and DDL/close
//! lifecycle shared by [`crate::fts::FtsStore`] and [`crate::json_bitmap::JsonBitmapStore`].
//!
//! Each live sidecar moves through an explicit [`SidecarPhase`] state machine:
//!
//! ```text
//! Building ──(finish_build + replay)──► Live ◄──(persist_one + rebase)──► Persisting
//!    │                                   │                                    │
//!    ├──(buffer overflow / build err)────┼──(resident cap / persist overflow)─┘
//!    ▼                                   ▼
//! Fallback ──────────────────────────────┴──(remove_index)──► Closed
//! ```
//!
//! # Lock Order
//!
//! `persist_lock` → `inner` (`RwLock<SidecarState<I>>`);
//! `by_index` / `by_table` → `inner` (never nested with each other or with `persist_lock`).
//! `remove_index` drops `by_index` and `by_table` write locks before acquiring `inner` and never
//! takes `persist_lock`, so concurrent `apply_commit`, `persist_one`, `memory_bytes`, and
//! `remove_index` are deadlock-free by construction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use rizzdb_core::{IndexId, Result, Row, TableId, Timestamp};
use rizzdb_index::RoaringBitmap;
use rizzdb_log::{CommitRecord, MutationOp, Vfs};
use rizzdb_sync::sync::{
    Arc, AtomicBool, AtomicU64, Mutex, Ordering, RwLock, RwLockReadGuard, lock, read, write,
};

/// Maximum number of recent commit entries retained per [`LiveSidecar`] for MVCC snapshot
/// overlays. Snapshots older than the oldest retained commit fall back to an exact scan.
const MAX_RECENT_COMMITS: usize = 4_096;

/// Memory budget configuration for a [`SidecarIndexStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SidecarBudget {
    /// Maximum bytes buffered during `Building` or `Persisting` rebase before overflow fallback.
    pub(crate) max_buffer_bytes: usize,
    /// Per-index internal byte limit passed to [`SidecarIndex::empty`] (e.g. JSON bitmap cap).
    pub(crate) max_index_bytes: usize,
    /// Optional hard resident heap ceiling per live sidecar; exceeding it transitions to
    /// [`SidecarPhase::Fallback`] (used by FTS where live deltas can otherwise grow unbounded).
    pub(crate) max_resident_bytes: Option<usize>,
}

/// Precomputed ops for one sidecar index produced during commit preparation.
pub(crate) struct PreparedSidecarEntry<Op> {
    pub(crate) index_id: IndexId,
    pub(crate) ops: Vec<Op>,
    pub(crate) saw_u64: bool,
}

/// Precomputed sidecar index deltas for one commit, built outside the global commit lock.
pub(crate) struct PreparedSidecarCommit<I: SidecarIndex> {
    entries: Vec<PreparedSidecarEntry<I::Op>>,
}

impl<I: SidecarIndex> Default for PreparedSidecarCommit<I> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<I: SidecarIndex> std::fmt::Debug for PreparedSidecarCommit<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSidecarCommit")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl<I: SidecarIndex> PreparedSidecarCommit<I> {
    fn take(&mut self, index_id: IndexId) -> Option<PreparedSidecarEntry<I::Op>> {
        let pos = self.entries.iter().position(|e| e.index_id == index_id)?;
        Some(self.entries.swap_remove(pos))
    }
}

/// Domain-specific sidecar index behavior plugged into [`SidecarIndexStore`].
pub(crate) trait SidecarIndex: Sized + Send + Sync + 'static {
    /// Per-index metadata describing indexed columns (e.g. `Vec<ColumnId>` or `ColumnId`).
    type Meta: Send + Sync + 'static;
    /// Buffered mutation recorded during [`SidecarPhase::Building`] or
    /// [`SidecarPhase::Persisting`].
    type Op: Send + 'static;
    /// Reusable scratch buffer across mutations within a commit or replay pass.
    type Scratch: Default;

    /// Whether [`SidecarIndexStore::persist_one`] buffers concurrent commits during disk I/O to
    /// rebase them onto a reopened lazy disk-backed segment.
    const REBASE_ON_PERSIST: bool;

    /// Creates an empty index configured with `max_index_bytes`.
    fn empty(max_index_bytes: usize) -> Self;

    /// Canonical filename for persisted sidecar `id` (e.g. `fts-00000001.fts`).
    fn filename(id: IndexId) -> String;

    /// Configures `self` with `max_index_bytes` when registered from an existing/rebuilt index.
    fn configure_budget(&mut self, _max_index_bytes: usize) {}

    /// Returns `true` if `op` may affect an index with `meta`.
    fn touches_mutation(meta: &Self::Meta, op: &MutationOp) -> bool;

    /// Extracts a prepared [`Self::Op`] for `doc_id` from a commit mutation and optional
    /// post-image row (called during commit preparation outside the global commit lock, and as a
    /// fallback for un-prepared commits such as mixed DDL+DML).
    fn extract_op(
        meta: &Self::Meta,
        doc_id: u32,
        op: &MutationOp,
        post_image: Option<&Row>,
        scratch: &mut Self::Scratch,
    ) -> Option<Self::Op>;

    /// Applies a precomputed [`Self::Op`] directly to `self`, returning `(doc_id, approx_bytes)`
    /// where `approx_bytes` is a conservative byte-growth hint added to `cached_bytes` when exact
    /// refresh is deferred. When `persist_ops` is `Some`, also appends the equivalent [`Self::Op`]
    /// for post-persist rebase.
    fn apply_prepared_op(
        &mut self,
        op: Self::Op,
        persist_ops: Option<&mut Vec<Self::Op>>,
    ) -> (u32, usize);

    /// Replays one buffered [`Self::Op`] onto `self`, returning the affected `doc_id`.
    fn replay_op(&mut self, op: Self::Op, _scratch: &mut Self::Scratch) -> u32 {
        self.apply_prepared_op(op, None).0
    }

    /// Approximate heap bytes occupied by `ops`.
    fn ops_bytes(ops: &[Self::Op]) -> usize;

    /// Approximate resident heap bytes of `self`.
    fn index_memory_bytes(&self) -> usize;

    /// Whether `apply_commit` should refresh cached heap bytes eagerly on this update.
    fn eager_refresh_bytes(&self, touched_docs: usize) -> bool;

    /// Captures a snapshot of `self` under the index lock to stream to disk outside the lock.
    fn snapshot_for_persist(&self) -> Self;

    /// Streams `self` stamped with `ts` into `write_chunk`.
    fn write_with_ts(
        &self,
        ts: u64,
        write_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()>;

    /// Optionally reopens a freshly persisted file as a lazy disk-backed replacement index.
    /// Called only when [`Self::REBASE_ON_PERSIST`] is `true`.
    fn reopen_persisted(_final_name: &str, _vfs: &dyn Vfs) -> Option<Self> {
        None
    }
}

/// Explicit lifecycle phase of a [`LiveSidecar`] (`ADR-0063`).
///
/// Mutually exclusive variants make contradictory combinations (such as simultaneously buffering
/// for build and persist, or resurrecting a `Fallback` / `Closed` sidecar on persist unwind)
/// unrepresentable by construction.
pub(crate) enum SidecarPhase<Op> {
    /// Online `CREATE INDEX` backfill in progress outside `CommitSection`.
    /// Concurrent commits append here up to `max_buffer_bytes` and queries fall back.
    Building {
        buffer: Vec<(u64, Vec<Op>)>,
        bytes: usize,
    },
    /// Normal serving state: commits apply directly to `index` and record `recent_commits`.
    Live,
    /// `persist_one` is streaming a snapshot to disk outside `live.inner`.
    /// Concurrent commits still apply immediately to `index` and (when `I::REBASE_ON_PERSIST`)
    /// record ops into `buffer` for post-I/O rebase.
    Persisting {
        buffer: Option<Vec<(u64, Vec<Op>)>>,
        bytes: usize,
        overflow: bool,
    },
    /// Bounded scan fallback after backfill failure, buffer overflow, or resident cap breach.
    Fallback,
    /// Permanently dropped/closed: removed from store, memory released, files unlinked.
    Closed,
}

/// Outcome of [`LiveSidecar::finish_build`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildInstallOutcome {
    /// Base index installed and buffered commits replayed; sidecar is now [`SidecarPhase::Live`].
    Installed { replayed_commits: usize },
    /// Sidecar was concurrently dropped or degraded to [`SidecarPhase::Fallback`] before install.
    Aborted,
}

/// Internal state of a [`LiveSidecar`] guarded by its `RwLock`.
pub(crate) struct SidecarState<I: SidecarIndex> {
    pub(crate) index: I,
    pub(crate) phase: SidecarPhase<I::Op>,
    /// Minimum snapshot `read_ts` covered by `recent_commits`.
    pub(crate) min_covered_ts: u64,
    /// Commit timestamp -> doc IDs mutated by that commit.
    pub(crate) recent_commits: BTreeMap<u64, Vec<u32>>,
    /// True if any row with `row_id.sequence > u32::MAX` was observed on this index's table.
    pub(crate) has_u64_row_ids: bool,
}

impl<I: SidecarIndex> SidecarState<I> {
    fn ready(index: I, min_covered_ts: u64, has_u64_row_ids: bool) -> Self {
        Self {
            index,
            phase: SidecarPhase::Live,
            min_covered_ts,
            recent_commits: BTreeMap::new(),
            has_u64_row_ids,
        }
    }

    fn building(min_covered_ts: u64, max_index_bytes: usize) -> Self {
        Self {
            index: I::empty(max_index_bytes),
            phase: SidecarPhase::Building {
                buffer: Vec::new(),
                bytes: 0,
            },
            min_covered_ts,
            recent_commits: BTreeMap::new(),
            has_u64_row_ids: false,
        }
    }

    fn fallback(min_covered_ts: u64, max_index_bytes: usize) -> Self {
        Self {
            index: I::empty(max_index_bytes),
            phase: SidecarPhase::Fallback,
            min_covered_ts,
            recent_commits: BTreeMap::new(),
            has_u64_row_ids: false,
        }
    }

    /// True if queries must use an exact snapshot scan rather than consulting `self.index`.
    #[inline]
    pub(crate) fn uses_scan_fallback(&self) -> bool {
        matches!(
            self.phase,
            SidecarPhase::Building { .. } | SidecarPhase::Fallback | SidecarPhase::Closed
        )
    }

    /// Transitions to [`SidecarPhase::Fallback`] (unless already [`SidecarPhase::Closed`]),
    /// releasing resident index memory and recent commit overlays.
    fn enter_fallback(&mut self, ts: u64, max_index_bytes: usize) {
        if matches!(self.phase, SidecarPhase::Closed) {
            return;
        }
        self.index = I::empty(max_index_bytes);
        self.phase = SidecarPhase::Fallback;
        self.recent_commits.clear();
        self.min_covered_ts = self.min_covered_ts.max(ts);
    }

    /// Transitions permanently to [`SidecarPhase::Closed`], releasing all resident heap memory.
    fn enter_closed(&mut self, max_index_bytes: usize) {
        self.index = I::empty(max_index_bytes);
        self.phase = SidecarPhase::Closed;
        self.recent_commits.clear();
    }

    /// Returns the bitmap of doc IDs committed strictly after `read_ts`, or `None` if `read_ts`
    /// predates `min_covered_ts` (requiring an exact snapshot scan).
    pub(crate) fn dirty_after(&self, read_ts: u64) -> Option<RoaringBitmap> {
        if read_ts < self.min_covered_ts {
            return None;
        }
        let mut dirty = RoaringBitmap::new();
        for (_, docs) in self
            .recent_commits
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            for &doc in docs {
                dirty.insert(doc);
            }
        }
        Some(dirty)
    }

    fn record_commit(&mut self, commit_ts: u64, docs: Vec<u32>) {
        if docs.is_empty() {
            return;
        }
        self.recent_commits
            .entry(commit_ts)
            .or_default()
            .extend(docs);
        while self.recent_commits.len() > MAX_RECENT_COMMITS {
            if let Some((oldest_ts, _)) = self.recent_commits.pop_first() {
                self.min_covered_ts = self.min_covered_ts.max(oldest_ts);
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        let commits: usize = self
            .recent_commits
            .values()
            .map(|docs| 32 + docs.capacity() * std::mem::size_of::<u32>())
            .sum();
        let buffered = match &self.phase {
            SidecarPhase::Building { bytes, .. } | SidecarPhase::Persisting { bytes, .. } => *bytes,
            SidecarPhase::Live | SidecarPhase::Fallback | SidecarPhase::Closed => 0,
        };
        self.index
            .index_memory_bytes()
            .saturating_add(commits)
            .saturating_add(buffered)
    }
}

/// One live engine-managed sidecar index (`ADR-0063`).
pub(crate) struct LiveSidecar<I: SidecarIndex> {
    pub(crate) id: IndexId,
    pub(crate) table: TableId,
    pub(crate) meta: I::Meta,
    inner: RwLock<SidecarState<I>>,
    pub(crate) dirty: AtomicBool,
    /// True only while in [`SidecarPhase::Live`] or [`SidecarPhase::Persisting`]; `false` in
    /// `Building`, `Fallback`, and `Closed` so `checkpoint_volume_due` and `persist_dirty` never
    /// spin on non-persistable sidecars.
    persistable: AtomicBool,
    /// True while in `Building`, `Live`, or `Persisting`; `false` in `Fallback` and `Closed` so
    /// commit preparation skips degraded/closed sidecars without touching `inner`.
    active: AtomicBool,
    pub(crate) dropped: AtomicBool,
    pub(crate) last_ts: AtomicU64,
    apply_gen: AtomicU64,
    cached_bytes: AtomicU64,
    updates: AtomicU64,
    max_index_bytes: usize,
    max_resident_bytes: Option<usize>,
    pub(crate) persist_lock: Mutex<()>,
}

impl<I: SidecarIndex> LiveSidecar<I> {
    /// Acquires a shared read guard over the sidecar's internal state.
    pub(crate) fn read_state(&self) -> RwLockReadGuard<'_, SidecarState<I>> {
        read(&self.inner)
    }

    /// True once [`SidecarIndexStore::remove_index`] has marked this sidecar dropped/closed.
    #[inline]
    pub(crate) fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    /// True while this sidecar accepts commit deltas (`Building`, `Live`, or `Persisting`).
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn refresh_cached_bytes(&self, state: &SidecarState<I>) -> usize {
        let bytes = state.heap_bytes();
        self.cached_bytes.store(bytes as u64, Ordering::Relaxed);
        bytes
    }

    fn maybe_refresh_cached_bytes(
        &self,
        state: &SidecarState<I>,
        touched_docs: usize,
        added_hint: usize,
    ) {
        let u = self.updates.fetch_add(1, Ordering::Relaxed);
        if state.index.eager_refresh_bytes(touched_docs) || (u & 255) == 0 {
            self.refresh_cached_bytes(state);
        } else if added_hint > 0 {
            // Monotonically advance `cached_bytes` by the incoming delta hint so up to 255 large
            // commits can never escape `max_resident_bytes` or `checkpoint_volume_due`.
            self.cached_bytes
                .fetch_add(added_hint as u64, Ordering::Relaxed);
        }
    }

    fn enter_fallback_locked(&self, state: &mut SidecarState<I>, ts: u64) {
        state.enter_fallback(ts, self.max_index_bytes);
        self.active.store(false, Ordering::Release);
        self.persistable.store(false, Ordering::Release);
        self.dirty.store(false, Ordering::Release);
        self.refresh_cached_bytes(state);
    }

    /// Enforces `max_resident_bytes` after an optional post-build disk compaction attempt,
    /// transitioning `Live -> Fallback` if resident heap still exceeds the hard cap.
    pub(crate) fn enforce_resident_budget(&self) {
        let Some(cap) = self.max_resident_bytes else {
            return;
        };
        if self.cached_bytes.load(Ordering::Relaxed) as usize <= cap {
            return;
        }
        let mut state = write(&self.inner);
        if matches!(state.phase, SidecarPhase::Live) && self.refresh_cached_bytes(&state) > cap {
            let ts = self.last_ts.load(Ordering::Acquire);
            self.enter_fallback_locked(&mut state, ts);
        }
    }

    /// Marks an in-progress online backfill as failed, transitioning `Building -> Fallback`
    /// without resurrecting a `Closed` sidecar.
    pub(crate) fn fail_build(&self) {
        let mut state = write(&self.inner);
        if matches!(state.phase, SidecarPhase::Building { .. }) {
            let ts = self.last_ts.load(Ordering::Acquire);
            self.enter_fallback_locked(&mut state, ts);
        }
    }

    /// Installs a freshly backfilled base `index` for a [`SidecarPhase::Building`] sidecar,
    /// replays all buffered commits with `op_ts > commit_ts`, and transitions to
    /// [`SidecarPhase::Live`].
    ///
    /// Returns [`BuildInstallOutcome::Aborted`] if the sidecar was concurrently dropped, already
    /// degraded to [`SidecarPhase::Fallback`], or exceeded `max_resident_bytes` without a
    /// persisted base to compact onto.
    pub(crate) fn finish_build(
        &self,
        mut built: I,
        saw_u64: bool,
        commit_ts: Timestamp,
        persisted_base: bool,
    ) -> BuildInstallOutcome {
        built.configure_budget(self.max_index_bytes);
        let mut state = write(&self.inner);
        if self.dropped.load(Ordering::Acquire)
            || !matches!(state.phase, SidecarPhase::Building { .. })
        {
            return BuildInstallOutcome::Aborted;
        }
        let SidecarPhase::Building { buffer, .. } =
            std::mem::replace(&mut state.phase, SidecarPhase::Live)
        else {
            unreachable!("checked Building above");
        };
        state.index = built;
        state.has_u64_row_ids |= saw_u64;
        let mut scratch = I::Scratch::default();
        let mut replayed_count = 0usize;
        for (op_ts, ops) in buffer {
            if op_ts <= commit_ts.get() {
                continue;
            }
            let mut touched_docs = Vec::with_capacity(ops.len());
            for op in ops {
                let doc_id = state.index.replay_op(op, &mut scratch);
                touched_docs.push(doc_id);
            }
            if !touched_docs.is_empty() {
                state.record_commit(op_ts, touched_docs);
                replayed_count += 1;
            }
        }
        let bytes = self.refresh_cached_bytes(&state);
        if (!persisted_base || replayed_count == 0)
            && self.max_resident_bytes.is_some_and(|cap| bytes > cap)
        {
            let ts = self.last_ts.load(Ordering::Acquire).max(commit_ts.get());
            self.enter_fallback_locked(&mut state, ts);
            return BuildInstallOutcome::Aborted;
        }
        self.persistable.store(true, Ordering::Release);
        self.dirty
            .store(!persisted_base || replayed_count > 0, Ordering::Release);
        self.apply_gen.fetch_add(1, Ordering::AcqRel);
        BuildInstallOutcome::Installed {
            replayed_commits: replayed_count,
        }
    }
}

/// Generic registry and lifecycle coordinator for all live sidecar indexes of type `I` on an
/// [`crate::EngineInner`] (`ADR-0063`).
pub(crate) struct SidecarIndexStore<I: SidecarIndex> {
    /// Fast-path count so commits on databases without sidecar indexes take zero locks.
    count: AtomicU64,
    by_index: RwLock<HashMap<IndexId, Arc<LiveSidecar<I>>>>,
    by_table: RwLock<HashMap<TableId, Vec<Arc<LiveSidecar<I>>>>>,
    budget: SidecarBudget,
}

impl<I: SidecarIndex> SidecarIndexStore<I> {
    /// Creates an empty store configured with `budget`.
    pub(crate) fn with_sidecar_budget(budget: SidecarBudget) -> Self {
        Self {
            count: AtomicU64::new(0),
            by_index: RwLock::new(HashMap::new()),
            by_table: RwLock::new(HashMap::new()),
            budget,
        }
    }

    pub(crate) fn budget(&self) -> SidecarBudget {
        self.budget
    }

    /// Whether no sidecar indexes are registered (lock-free atomic load).
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    /// Exact resident heap estimate across all live sidecars (also refreshing cached byte
    /// estimates). `O(1)` when no sidecar exists.
    pub(crate) fn memory_bytes(&self) -> usize {
        if self.count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let map = read(&self.by_index);
        let mut total = 0usize;
        for live in map.values() {
            if live.dropped.load(Ordering::Acquire) {
                continue;
            }
            let state = read(&live.inner);
            total = total.saturating_add(live.refresh_cached_bytes(&state));
        }
        total
    }

    /// Fast `O(indexes)` cached resident byte sum (`0` in `O(1)` when no sidecar exists).
    pub(crate) fn cached_memory_bytes(&self) -> u64 {
        if self.count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let map = read(&self.by_index);
        map.values()
            .filter(|live| !live.dropped.load(Ordering::Acquire))
            .map(|live| live.cached_bytes.load(Ordering::Relaxed))
            .fold(0u64, u64::saturating_add)
    }

    /// True if any non-dropped persistable sidecar has unpersisted in-memory deltas.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn has_dirty(&self) -> bool {
        if self.count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let map = read(&self.by_index);
        map.values().any(|live| {
            !live.dropped.load(Ordering::Acquire)
                && live.persistable.load(Ordering::Acquire)
                && live.dirty.load(Ordering::Acquire)
        })
    }

    /// True if cached bytes across dirty, persistable (non-`Building`, non-`Fallback`,
    /// non-`Closed`) sidecars exceed `threshold_bytes`, signaling a volume-based checkpoint.
    pub(crate) fn checkpoint_volume_due(&self, threshold_bytes: u64) -> bool {
        if self.count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let map = read(&self.by_index);
        let dirty_bytes: u64 = map
            .values()
            .filter(|live| {
                !live.dropped.load(Ordering::Acquire)
                    && live.persistable.load(Ordering::Acquire)
                    && live.dirty.load(Ordering::Acquire)
            })
            .map(|live| live.cached_bytes.load(Ordering::Relaxed))
            .fold(0u64, u64::saturating_add);
        dirty_bytes > threshold_bytes
    }

    fn insert_live(&self, live: Arc<LiveSidecar<I>>) -> Arc<LiveSidecar<I>> {
        let id = live.id;
        let table = live.table;
        {
            let mut map = write(&self.by_index);
            map.insert(id, Arc::clone(&live));
            self.count.store(map.len() as u64, Ordering::Release);
        }
        {
            let mut by_t = write(&self.by_table);
            let list = by_t.entry(table).or_default();
            list.retain(|x| x.id != id);
            list.push(Arc::clone(&live));
        }
        live
    }

    /// Registers a live sidecar directly in [`SidecarPhase::Live`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        id: IndexId,
        table: TableId,
        meta: I::Meta,
        mut index: I,
        dirty: bool,
        ts: Timestamp,
        min_covered_ts: Timestamp,
        has_u64_row_ids: bool,
    ) -> Arc<LiveSidecar<I>> {
        index.configure_budget(self.budget.max_index_bytes);
        let init_state = SidecarState::ready(index, min_covered_ts.get(), has_u64_row_ids);
        let init_bytes = init_state.heap_bytes() as u64;
        let live = Arc::new(LiveSidecar {
            id,
            table,
            meta,
            inner: RwLock::new(init_state),
            dirty: AtomicBool::new(dirty),
            persistable: AtomicBool::new(true),
            active: AtomicBool::new(true),
            dropped: AtomicBool::new(false),
            last_ts: AtomicU64::new(ts.get()),
            apply_gen: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(init_bytes),
            updates: AtomicU64::new(0),
            max_index_bytes: self.budget.max_index_bytes,
            max_resident_bytes: self.budget.max_resident_bytes,
            persist_lock: Mutex::new(()),
        });
        self.insert_live(live)
    }

    /// Registers a newly created sidecar in [`SidecarPhase::Building`] *before* leaving
    /// `CommitSection`, so every subsequent commit is buffered and replayed once backfill finishes
    /// (mirroring `ADR-0030`).
    pub(crate) fn register_building(
        &self,
        id: IndexId,
        table: TableId,
        meta: I::Meta,
        build_ts: Timestamp,
    ) -> Arc<LiveSidecar<I>> {
        let live = Arc::new(LiveSidecar {
            id,
            table,
            meta,
            inner: RwLock::new(SidecarState::building(
                build_ts.get(),
                self.budget.max_index_bytes,
            )),
            dirty: AtomicBool::new(false),
            persistable: AtomicBool::new(false),
            active: AtomicBool::new(true),
            dropped: AtomicBool::new(false),
            last_ts: AtomicU64::new(build_ts.get()),
            apply_gen: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            updates: AtomicU64::new(0),
            max_index_bytes: self.budget.max_index_bytes,
            max_resident_bytes: self.budget.max_resident_bytes,
            persist_lock: Mutex::new(()),
        });
        self.insert_live(live)
    }

    /// Registers a sidecar directly in [`SidecarPhase::Fallback`] (for example when rebuild on
    /// `Engine::open()` would exceed `memory_budget`).
    pub(crate) fn register_scan_fallback(
        &self,
        id: IndexId,
        table: TableId,
        meta: I::Meta,
        ts: Timestamp,
    ) -> Arc<LiveSidecar<I>> {
        let live = Arc::new(LiveSidecar {
            id,
            table,
            meta,
            inner: RwLock::new(SidecarState::fallback(
                ts.get(),
                self.budget.max_index_bytes,
            )),
            dirty: AtomicBool::new(false),
            persistable: AtomicBool::new(false),
            active: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
            last_ts: AtomicU64::new(ts.get()),
            apply_gen: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            updates: AtomicU64::new(0),
            max_index_bytes: self.budget.max_index_bytes,
            max_resident_bytes: self.budget.max_resident_bytes,
            persist_lock: Mutex::new(()),
        });
        self.insert_live(live)
    }

    pub(crate) fn get(&self, id: IndexId) -> Option<Arc<LiveSidecar<I>>> {
        read(&self.by_index).get(&id).cloned()
    }

    /// Unregisters sidecar `id`, transitions it permanently to [`SidecarPhase::Closed`] (freeing
    /// resident memory immediately), and unlinks its persisted file + `.tmp` artifact if `vfs` is
    /// provided.
    pub(crate) fn remove_index(&self, id: IndexId, vfs: Option<&dyn Vfs>) {
        let removed = {
            let mut map = write(&self.by_index);
            let r = map.remove(&id);
            self.count.store(map.len() as u64, Ordering::Release);
            r
        };
        if let Some(live) = removed {
            // `SeqCst` pairs with the `SeqCst` checks in `persist_one` so a concurrent persist
            // cannot leave an orphaned sidecar file on disk after `remove_index`.
            live.dropped.store(true, Ordering::SeqCst);
            live.active.store(false, Ordering::Release);
            live.persistable.store(false, Ordering::Release);
            {
                let mut by_t = write(&self.by_table);
                if let Some(list) = by_t.get_mut(&live.table) {
                    list.retain(|x| x.id != id);
                    if list.is_empty() {
                        by_t.remove(&live.table);
                    }
                }
            }
            {
                let mut state = write(&live.inner);
                state.enter_closed(live.max_index_bytes);
                live.dirty.store(false, Ordering::Release);
                live.cached_bytes.store(0, Ordering::Relaxed);
            }
        }
        if let Some(vfs) = vfs {
            let name = I::filename(id);
            let tmp_name = format!("{name}.tmp");
            let _ = vfs.remove(&name);
            let _ = vfs.remove(&tmp_name);
            let _ = vfs.sync_dir();
        }
    }

    /// Precomputes sidecar index deltas (e.g. text tokenization, JSON flattening) for `mutations`
    /// during commit preparation, completely outside the global commit lock and without locking
    /// any sidecar's `inner` state.
    pub(crate) fn prepare_commit(
        &self,
        mutations: &[rizzdb_log::RowMutation],
        images: &[Option<Row>],
    ) -> PreparedSidecarCommit<I> {
        if self.count.load(Ordering::Acquire) == 0 || mutations.is_empty() {
            return PreparedSidecarCommit::default();
        }
        let targets: Vec<Arc<LiveSidecar<I>>> = {
            let by_t = read(&self.by_table);
            if by_t.is_empty() {
                return PreparedSidecarCommit::default();
            }
            let mut touched_tables: Vec<TableId> = Vec::new();
            for m in mutations {
                if by_t.contains_key(&m.table) && !touched_tables.contains(&m.table) {
                    touched_tables.push(m.table);
                }
            }
            if touched_tables.is_empty() {
                return PreparedSidecarCommit::default();
            }
            let mut out = Vec::new();
            for table in touched_tables {
                if let Some(indexes) = by_t.get(&table) {
                    for live in indexes {
                        if !live.is_dropped() && live.is_active() {
                            out.push(Arc::clone(live));
                        }
                    }
                }
            }
            out
        };
        if targets.is_empty() {
            return PreparedSidecarCommit::default();
        }
        let mut scratch = I::Scratch::default();
        let mut entries = Vec::with_capacity(targets.len());
        for live in targets {
            let mut ops = Vec::new();
            let mut saw_u64 = false;
            for (m, img) in mutations
                .iter()
                .zip(images.iter())
                .filter(|(m, _)| m.table == live.table)
            {
                let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                    saw_u64 = true;
                    continue;
                };
                if !I::touches_mutation(&live.meta, &m.op) {
                    continue;
                }
                if let Some(op) =
                    I::extract_op(&live.meta, doc_id, &m.op, img.as_ref(), &mut scratch)
                {
                    ops.push(op);
                }
            }
            entries.push(PreparedSidecarEntry {
                index_id: live.id,
                ops,
                saw_u64,
            });
        }
        PreparedSidecarCommit { entries }
    }

    /// Applies committed row mutations to any sidecar indexes on the touched tables, computing
    /// deltas on the fly (used by mixed DDL+DML commits and tests).
    pub(crate) fn apply_commit(&self, commit: &CommitRecord, images: &[Option<Row>]) {
        self.apply_prepared_commit(commit, images, PreparedSidecarCommit::default());
    }

    /// Installs precomputed sidecar deltas from [`Self::prepare_commit`] (falling back to
    /// extracting ops on the fly for any index absent from `prepared`, such as an index created in
    /// the same mixed DDL+DML commit).
    ///
    /// Acquires `write(&live.inner)` at most once per affected index per commit so a concurrent
    /// [`Self::persist_one`] can never observe a torn half-applied commit.
    pub(crate) fn apply_prepared_commit(
        &self,
        commit: &CommitRecord,
        images: &[Option<Row>],
        mut prepared: PreparedSidecarCommit<I>,
    ) {
        if self.count.load(Ordering::Acquire) == 0 || commit.mutations.is_empty() {
            return;
        }
        let by_t = read(&self.by_table);
        if by_t.is_empty() {
            return;
        }
        let mut touched_tables: Vec<TableId> = Vec::new();
        for m in &commit.mutations {
            if by_t.contains_key(&m.table) && !touched_tables.contains(&m.table) {
                touched_tables.push(m.table);
            }
        }
        if touched_tables.is_empty() {
            return;
        }
        let mut scratch: Option<I::Scratch> = None;
        let commit_ts = commit.commit_ts.get();

        for table in touched_tables {
            let Some(indexes) = by_t.get(&table) else {
                continue;
            };
            for live in indexes {
                let prepared_entry = prepared.take(live.id);
                if let Some(entry) = &prepared_entry
                    && entry.ops.is_empty()
                    && !entry.saw_u64
                {
                    continue;
                }
                if prepared_entry.is_none() {
                    let any_touches = commit
                        .mutations
                        .iter()
                        .filter(|m| m.table == table)
                        .any(|m| I::touches_mutation(&live.meta, &m.op));
                    if !any_touches {
                        continue;
                    }
                }
                let mut state = write(&live.inner);
                match &state.phase {
                    SidecarPhase::Fallback | SidecarPhase::Closed => continue,
                    SidecarPhase::Building { .. } => {
                        // A mixed DDL+DML transaction registers the `Building` sidecar at
                        // `min_covered_ts == final_ts` and then applies its own commit at
                        // `final_ts`; those rows are already visible to the backfill scan at
                        // `final_ts`, so skip buffering them.
                        if commit_ts <= state.min_covered_ts {
                            continue;
                        }
                        let (ops, saw_u64) = match prepared_entry {
                            Some(e) => (e.ops, e.saw_u64),
                            None => Self::extract_ops_for_index(
                                &live.meta,
                                table,
                                commit,
                                images,
                                scratch.get_or_insert_with(I::Scratch::default),
                            ),
                        };
                        if !ops.is_empty() {
                            let n_ops = ops.len();
                            let added_bytes = I::ops_bytes(&ops);
                            let overflowed = match &mut state.phase {
                                SidecarPhase::Building { buffer, bytes } => {
                                    let next = bytes.saturating_add(added_bytes);
                                    if next > self.budget.max_buffer_bytes {
                                        true
                                    } else {
                                        buffer.push((commit_ts, ops));
                                        *bytes = next;
                                        false
                                    }
                                }
                                _ => unreachable!("matched Building above"),
                            };
                            if overflowed {
                                live.enter_fallback_locked(&mut state, commit_ts);
                            } else {
                                live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
                                live.apply_gen.fetch_add(1, Ordering::AcqRel);
                                live.maybe_refresh_cached_bytes(&state, n_ops, added_bytes);
                            }
                        }
                        if saw_u64 {
                            state.has_u64_row_ids = true;
                        }
                        continue;
                    }
                    SidecarPhase::Live | SidecarPhase::Persisting { .. } => {}
                }

                let (ops, saw_u64) = match prepared_entry {
                    Some(e) => (e.ops, e.saw_u64),
                    None => Self::extract_ops_for_index(
                        &live.meta,
                        table,
                        commit,
                        images,
                        scratch.get_or_insert_with(I::Scratch::default),
                    ),
                };
                if saw_u64 {
                    state.has_u64_row_ids = true;
                }

                let record_persist = matches!(
                    state.phase,
                    SidecarPhase::Persisting {
                        buffer: Some(_),
                        ..
                    }
                );
                let mut persist_ops = if record_persist {
                    Some(Vec::with_capacity(ops.len()))
                } else {
                    None
                };
                let mut touched_docs = Vec::with_capacity(ops.len());
                let mut added_hint: usize = 0;
                for op in ops {
                    let (doc_id, hint) = state.index.apply_prepared_op(op, persist_ops.as_mut());
                    touched_docs.push(doc_id);
                    added_hint = added_hint.saturating_add(hint);
                }
                if !touched_docs.is_empty() {
                    let n_touched = touched_docs.len();
                    if let Some(ops) = persist_ops
                        && !ops.is_empty()
                        && let SidecarPhase::Persisting {
                            buffer,
                            bytes,
                            overflow,
                        } = &mut state.phase
                        && let Some(buf) = buffer.as_mut()
                    {
                        let added_bytes = I::ops_bytes(&ops);
                        let next = bytes.saturating_add(added_bytes);
                        if next > self.budget.max_buffer_bytes {
                            *buffer = None;
                            *bytes = 0;
                            *overflow = true;
                        } else {
                            buf.push((commit_ts, ops));
                            *bytes = next;
                            added_hint = added_hint.saturating_add(added_bytes);
                        }
                    }
                    state.record_commit(commit_ts, touched_docs);
                    live.dirty.store(true, Ordering::Release);
                    live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
                    live.apply_gen.fetch_add(1, Ordering::AcqRel);
                    live.maybe_refresh_cached_bytes(&state, n_touched, added_hint);
                    if let Some(cap) = live.max_resident_bytes
                        && live.cached_bytes.load(Ordering::Relaxed) as usize > cap
                        && live.refresh_cached_bytes(&state) > cap
                    {
                        live.enter_fallback_locked(&mut state, commit_ts);
                    }
                }
            }
        }
    }

    fn extract_ops_for_index(
        meta: &I::Meta,
        table: TableId,
        commit: &CommitRecord,
        images: &[Option<Row>],
        scratch: &mut I::Scratch,
    ) -> (Vec<I::Op>, bool) {
        let mut ops = Vec::new();
        let mut saw_u64 = false;
        for (m, img) in commit
            .mutations
            .iter()
            .zip(images.iter())
            .filter(|(m, _)| m.table == table)
        {
            let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                saw_u64 = true;
                continue;
            };
            if !I::touches_mutation(meta, &m.op) {
                continue;
            }
            if let Some(op) = I::extract_op(meta, doc_id, &m.op, img.as_ref(), scratch) {
                ops.push(op);
            }
        }
        (ops, saw_u64)
    }

    /// Atomically persists a single [`LiveSidecar`] to disk via `vfs` outside the index lock,
    /// after ensuring WAL durability up to the stamped timestamp.
    ///
    /// When `I::REBASE_ON_PERSIST` is `true`, concurrent commits during disk I/O are buffered in
    /// [`SidecarPhase::Persisting`] and replayed onto the reopened lazy disk-backed index so heap
    /// deltas stay bounded even under continuous writes.
    pub(crate) fn persist_one(
        live: &LiveSidecar<I>,
        vfs: &dyn Vfs,
        through_ts: Timestamp,
        make_durable: impl Fn(Timestamp) -> Result<()>,
    ) -> Result<()> {
        struct PersistGuard<'a, I: SidecarIndex> {
            live: &'a LiveSidecar<I>,
            armed: bool,
        }
        impl<I: SidecarIndex> Drop for PersistGuard<'_, I> {
            fn drop(&mut self) {
                if self.armed {
                    let mut state = write(&self.live.inner);
                    // Only unwind `Persisting -> Live`; never resurrect `Fallback` or `Closed`.
                    if matches!(state.phase, SidecarPhase::Persisting { .. }) {
                        state.phase = SidecarPhase::Live;
                        self.live.refresh_cached_bytes(&state);
                    }
                }
            }
        }

        let _persist_guard = lock(&live.persist_lock);
        if live.dropped.load(Ordering::Acquire) || !live.persistable.load(Ordering::Acquire) {
            return Ok(());
        }
        // Capture `snap` before mutating `state.phase` so an unwind in `snapshot_for_persist`
        // cannot strand `Persisting`. Release the write lock before WAL sync and disk streaming.
        let (snap, snap_ts, snap_gen) = {
            let mut state = write(&live.inner);
            if !matches!(state.phase, SidecarPhase::Live) {
                return Ok(());
            }
            let snap = state.index.snapshot_for_persist();
            let snap_ts = live.last_ts.load(Ordering::Acquire);
            let snap_gen = live.apply_gen.load(Ordering::Acquire);
            state.phase = SidecarPhase::Persisting {
                buffer: I::REBASE_ON_PERSIST.then(Vec::new),
                bytes: 0,
                overflow: false,
            };
            (snap, snap_ts, snap_gen)
        };
        let mut guard = PersistGuard { live, armed: true };

        let ts = through_ts.get().max(snap_ts);
        // Ensure WAL commits up to `ts` are durable before stamping `persisted_ts = ts` on disk.
        make_durable(Timestamp::new(ts))?;
        if live.dropped.load(Ordering::SeqCst) {
            return Ok(());
        }

        let final_name = I::filename(live.id);
        let tmp_name = format!("{final_name}.tmp");
        let _ = vfs.remove(&tmp_name);
        let write_res: Result<()> = (|| {
            let mut f = vfs.create(&tmp_name)?;
            snap.write_with_ts(ts, &mut |chunk| f.append(chunk))?;
            f.sync()?;
            Ok(())
        })();
        drop(snap);
        if let Err(e) = write_res {
            let _ = vfs.remove(&tmp_name);
            if live.dropped.load(Ordering::SeqCst) {
                let _ = vfs.remove(&final_name);
                let _ = vfs.sync_dir();
                return Ok(());
            }
            return Err(e);
        }
        if live.dropped.load(Ordering::SeqCst) {
            let _ = vfs.remove(&tmp_name);
            return Ok(());
        }
        if let Err(e) = vfs.rename(&tmp_name, &final_name) {
            let _ = vfs.remove(&tmp_name);
            // Concurrent `remove_index` may have unlinked `tmp_name` right before `rename`.
            if live.dropped.load(Ordering::SeqCst) {
                let _ = vfs.remove(&final_name);
                let _ = vfs.sync_dir();
                return Ok(());
            }
            return Err(e);
        }
        if let Err(e) = vfs.sync_dir() {
            if live.dropped.load(Ordering::SeqCst) {
                let _ = vfs.remove(&final_name);
                let _ = vfs.sync_dir();
                return Ok(());
            }
            return Err(e);
        }
        if live.dropped.load(Ordering::SeqCst) {
            let _ = vfs.remove(&final_name);
            let _ = vfs.sync_dir();
            return Ok(());
        }

        let reopened = if I::REBASE_ON_PERSIST {
            I::reopen_persisted(&final_name, vfs)
        } else {
            None
        };

        let mut remove_after_unlock = false;
        {
            let mut state = write(&live.inner);
            guard.armed = false;
            if live.dropped.load(Ordering::SeqCst) || matches!(state.phase, SidecarPhase::Closed) {
                remove_after_unlock = true;
            } else if matches!(state.phase, SidecarPhase::Persisting { .. }) {
                let SidecarPhase::Persisting {
                    buffer, overflow, ..
                } = std::mem::replace(&mut state.phase, SidecarPhase::Live)
                else {
                    unreachable!("checked Persisting above");
                };
                let buffered = buffer.unwrap_or_default();
                let had_concurrent = overflow
                    || !buffered.is_empty()
                    || live.apply_gen.load(Ordering::Acquire) != snap_gen;
                if overflow {
                    // `persist_buffer` exceeded budget during I/O, so the persisted segment is
                    // missing some concurrent commits. If resident memory exceeds
                    // `max_resident_bytes`, degrade cleanly to bounded `Fallback` to break any
                    // persist-overflow feedback loop; otherwise keep `dirty = true` for retry.
                    if live
                        .max_resident_bytes
                        .is_some_and(|cap| live.refresh_cached_bytes(&state) > cap)
                    {
                        live.enter_fallback_locked(
                            &mut state,
                            live.last_ts.load(Ordering::Acquire),
                        );
                    } else {
                        live.dirty.store(true, Ordering::Release);
                    }
                } else if let Some(mut disk_idx) = reopened
                    && (I::REBASE_ON_PERSIST || !had_concurrent)
                {
                    if !buffered.is_empty() {
                        let mut scratch = I::Scratch::default();
                        for (_, ops) in buffered {
                            for op in ops {
                                disk_idx.replay_op(op, &mut scratch);
                            }
                        }
                    }
                    disk_idx.configure_budget(live.max_index_bytes);
                    state.index = disk_idx;
                    live.dirty.store(had_concurrent, Ordering::Release);
                    live.last_ts.fetch_max(ts, Ordering::AcqRel);
                    let bytes = live.refresh_cached_bytes(&state);
                    if live.max_resident_bytes.is_some_and(|cap| bytes > cap) {
                        live.enter_fallback_locked(
                            &mut state,
                            live.last_ts.load(Ordering::Acquire),
                        );
                    }
                } else if !had_concurrent {
                    live.dirty.store(false, Ordering::Release);
                    live.last_ts.fetch_max(ts, Ordering::AcqRel);
                    live.refresh_cached_bytes(&state);
                } else {
                    live.refresh_cached_bytes(&state);
                }
            }
        }
        if remove_after_unlock {
            let _ = vfs.remove(&final_name);
            let _ = vfs.sync_dir();
        }
        Ok(())
    }

    /// Persists all dirty (or behind-`through_ts`) persistable sidecars to disk (called on
    /// `checkpoint()` and `close()`), so clean reopens hit the O(1) sidecar load fast path.
    pub(crate) fn persist_dirty(
        &self,
        vfs: &dyn Vfs,
        through_ts: Timestamp,
        make_durable: impl Fn(Timestamp) -> Result<()>,
    ) -> Result<()> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let all: Vec<Arc<LiveSidecar<I>>> = read(&self.by_index).values().cloned().collect();
        for live in all {
            if live.dropped.load(Ordering::Acquire) || !live.persistable.load(Ordering::Acquire) {
                continue;
            }
            if live.dirty.load(Ordering::Acquire)
                || live.last_ts.load(Ordering::Acquire) < through_ts.get()
            {
                Self::persist_one(&live, vfs, through_ts, &make_durable)?;
            }
        }
        Ok(())
    }
}

/// Sweeps orphaned sidecar files (`<prefix>*.<ext>` and `<prefix>*.<ext>.tmp`) not in
/// `live_names`, syncing the directory once if any file was removed.
pub(crate) fn sweep_orphan_sidecars(
    vfs: &dyn Vfs,
    dir_entries: &[String],
    prefix: &str,
    ext: &str,
    live_names: &HashSet<String>,
) -> Result<()> {
    let tmp_ext = format!("{ext}.tmp");
    let mut removed_any = false;
    for name in dir_entries {
        let is_artifact =
            name.starts_with(prefix) && (name.ends_with(ext) || name.ends_with(&tmp_ext));
        if is_artifact && !live_names.contains(name) {
            vfs.remove(name)?;
            removed_any = true;
        }
    }
    if removed_any {
        vfs.sync_dir()?;
    }
    Ok(())
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use rizzdb_core::{Error, RowId, Value};
    use rizzdb_log::{RowMutation, SimVfs};

    /// Minimal deterministic sidecar model implementing [`SidecarIndex`] to exercise every
    /// lifecycle transition, rebase, overflow, error unwind, and drop race in isolation.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct MockIndex {
        docs: BTreeMap<u32, i64>,
        extra_bytes: usize,
    }

    #[derive(Clone, Debug)]
    enum MockOp {
        Put(u32, i64),
        Del(u32),
    }

    impl SidecarIndex for MockIndex {
        type Meta = ();
        type Op = MockOp;
        type Scratch = ();
        const REBASE_ON_PERSIST: bool = true;

        fn empty(_max_index_bytes: usize) -> Self {
            Self::default()
        }

        fn filename(id: IndexId) -> String {
            format!("mock-{:08}.mck", id.get())
        }

        fn touches_mutation(_meta: &(), _op: &MutationOp) -> bool {
            true
        }

        fn extract_op(
            _meta: &(),
            doc_id: u32,
            op: &MutationOp,
            _post_image: Option<&Row>,
            _scratch: &mut (),
        ) -> Option<MockOp> {
            match op {
                MutationOp::Delete => Some(MockOp::Del(doc_id)),
                MutationOp::Put(row) => {
                    let Value::Int64(v) = row.values()[0] else {
                        return None;
                    };
                    Some(MockOp::Put(doc_id, v))
                }
                MutationOp::Patch { .. } => None,
            }
        }

        fn apply_prepared_op(
            &mut self,
            op: MockOp,
            persist_ops: Option<&mut Vec<MockOp>>,
        ) -> (u32, usize) {
            match op {
                MockOp::Del(doc_id) => {
                    self.docs.remove(&doc_id);
                    if let Some(buf) = persist_ops {
                        buf.push(MockOp::Del(doc_id));
                    }
                    (doc_id, 64)
                }
                MockOp::Put(doc_id, v) => {
                    self.docs.insert(doc_id, v);
                    if let Some(buf) = persist_ops {
                        buf.push(MockOp::Put(doc_id, v));
                    }
                    (doc_id, 64)
                }
            }
        }

        fn ops_bytes(ops: &[MockOp]) -> usize {
            ops.len() * 64
        }

        fn index_memory_bytes(&self) -> usize {
            self.docs.len() * 64 + self.extra_bytes
        }

        fn eager_refresh_bytes(&self, _touched_docs: usize) -> bool {
            true
        }

        fn snapshot_for_persist(&self) -> Self {
            self.clone()
        }

        fn write_with_ts(
            &self,
            ts: u64,
            write_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<()> {
            write_chunk(&ts.to_le_bytes())?;
            write_chunk(&(self.docs.len() as u32).to_le_bytes())?;
            for (&k, &v) in &self.docs {
                write_chunk(&k.to_le_bytes())?;
                write_chunk(&v.to_le_bytes())?;
            }
            Ok(())
        }

        fn reopen_persisted(final_name: &str, vfs: &dyn Vfs) -> Option<Self> {
            let rf = vfs.open_read(final_name).ok()?;
            let len = usize::try_from(rf.len().ok()?).ok()?;
            let bytes = rf.read_at(0, len).ok()?;
            if bytes.len() < 12 {
                return None;
            }
            let count = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
            let mut docs = BTreeMap::new();
            let mut off = 12;
            for _ in 0..count {
                let k = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
                let v = i64::from_le_bytes(bytes[off + 4..off + 12].try_into().ok()?);
                docs.insert(k, v);
                off += 12;
            }
            Some(Self {
                docs,
                extra_bytes: 0,
            })
        }
    }

    fn make_commit(ts: u64, table: TableId, ops: Vec<(u64, Option<i64>)>) -> CommitRecord {
        CommitRecord {
            txn_id: rizzdb_core::TxnId::new(ts),
            commit_ts: Timestamp::new(ts),
            catalog_version: rizzdb_core::CatalogVersion::new(1),
            mutations: ops
                .into_iter()
                .map(|(seq, val)| RowMutation {
                    table,
                    row_id: RowId::new(seq),
                    op: match val {
                        Some(v) => MutationOp::Put(Row::new(vec![Value::Int64(v)])),
                        None => MutationOp::Delete,
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn sidecar_lifecycle_transitions_build_persist_rebase_fallback_and_close() {
        let vfs = SimVfs::new(0x51DE);
        let store = SidecarIndexStore::<MockIndex>::with_sidecar_budget(SidecarBudget {
            max_buffer_bytes: 128,
            max_index_bytes: 0,
            max_resident_bytes: Some(512),
        });
        let tid = TableId::new(1);
        let iid = IndexId::new(1);

        // 1. Building -> Live with buffered commit replay; Building must not trigger
        // `checkpoint_volume_due` and must skip commits already covered at `min_covered_ts`.
        let live = store.register_building(iid, tid, (), Timestamp::new(10));
        assert!(live.read_state().uses_scan_fallback());
        let c10_covered = make_commit(10, tid, vec![(90, Some(1)), (91, Some(2)), (92, Some(3))]);
        store.apply_commit(&c10_covered, &[None, None, None]);
        assert!(matches!(
            live.read_state().phase,
            SidecarPhase::Building { .. }
        ));
        let c11 = make_commit(11, tid, vec![(2, Some(200))]);
        store.apply_commit(&c11, &[None]);
        assert!(!store.checkpoint_volume_due(0));
        let mut base = MockIndex::default();
        base.docs.insert(1, 100);
        let out = live.finish_build(base, false, Timestamp::new(10), false);
        assert_eq!(
            out,
            BuildInstallOutcome::Installed {
                replayed_commits: 1
            }
        );
        assert!(!live.read_state().uses_scan_fallback());
        assert_eq!(live.read_state().index.docs.get(&1), Some(&100));
        assert_eq!(live.read_state().index.docs.get(&2), Some(&200));
        assert!(store.has_dirty());
        assert!(store.checkpoint_volume_due(0));

        // 2. Live -> Persisting -> Live clears dirty when no concurrent commits occur.
        SidecarIndexStore::persist_one(&live, &vfs, Timestamp::new(11), |_| Ok(())).unwrap();
        assert!(!store.has_dirty());
        assert!(vfs.exists(&MockIndex::filename(iid)).unwrap());

        // 3. Error during `make_durable` unwinds `Persisting -> Live` cleanly.
        let c12 = make_commit(12, tid, vec![(3, Some(300))]);
        store.apply_commit(&c12, &[None]);
        let err = SidecarIndexStore::persist_one(&live, &vfs, Timestamp::new(12), |_| {
            Err(Error::Io {
                op: "sync",
                file: "wal".to_owned(),
                message: "simulated wal sync failure".to_owned(),
            })
        });
        assert!(err.is_err());
        assert!(matches!(live.read_state().phase, SidecarPhase::Live));
        assert!(live.dirty.load(Ordering::Acquire));

        // 4. Exceeding `max_resident_bytes` transitions `Live -> Fallback` and drops heap state.
        let c13 = make_commit(13, tid, (10..25).map(|i| (i, Some(i as i64))).collect());
        store.apply_commit(&c13, &vec![None; 15]);
        assert!(matches!(live.read_state().phase, SidecarPhase::Fallback));
        assert!(live.read_state().index.docs.is_empty());
        assert!(!live.dirty.load(Ordering::Acquire));

        // 5. `remove_index` transitions to `Closed` and removes on-disk artifact.
        store.remove_index(iid, Some(&vfs));
        assert!(matches!(live.read_state().phase, SidecarPhase::Closed));
        assert!(!vfs.exists(&MockIndex::filename(iid)).unwrap());
        assert_eq!(store.memory_bytes(), 0);

        // 6. `Building` buffer overflow transitions cleanly to `Fallback` and aborts `finish_build`.
        let iid2 = IndexId::new(2);
        let live2 = store.register_building(iid2, tid, (), Timestamp::new(20));
        let big = make_commit(21, tid, vec![(1, Some(1)), (2, Some(2)), (3, Some(3))]);
        store.apply_commit(&big, &[None, None, None]);
        assert!(matches!(live2.read_state().phase, SidecarPhase::Fallback));
        assert_eq!(
            live2.finish_build(MockIndex::default(), false, Timestamp::new(20), false),
            BuildInstallOutcome::Aborted
        );
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use rizzdb_core::{Error, RowId, Value};
    use rizzdb_log::{RowMutation, SyncHandle, VfsFile, VfsLock, VfsReadFile, copy_export};

    /// Minimal Loom-instrumented in-memory [`Vfs`] backed by `rizzdb_sync::sync::Mutex` so
    /// Loom tracks causal happens-before edges across concurrent VFS operations (`create`,
    /// `rename`, `remove`, `exists`).
    struct LoomVfs {
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl LoomVfs {
        fn new() -> Self {
            Self {
                files: Arc::new(Mutex::new(HashMap::new())),
            }
        }
    }

    struct LoomSyncHandle;
    impl SyncHandle for LoomSyncHandle {
        fn sync_data(&self) -> Result<()> {
            Ok(())
        }
    }

    struct LoomWriteFile {
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        name: String,
    }

    impl VfsFile for LoomWriteFile {
        fn len(&self) -> Result<u64> {
            let files = lock(&self.files);
            Ok(files.get(&self.name).map_or(0, |b| b.len() as u64))
        }

        fn read_all(&self) -> Result<Vec<u8>> {
            let files = lock(&self.files);
            files.get(&self.name).cloned().ok_or_else(|| Error::Io {
                op: "read_all",
                file: self.name.clone(),
                message: "not found".to_owned(),
            })
        }

        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            let data = self.read_all()?;
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(len).min(data.len());
            Ok(data[start..end].to_vec())
        }

        fn append(&mut self, bytes: &[u8]) -> Result<()> {
            let mut files = lock(&self.files);
            let buf = files.get_mut(&self.name).ok_or_else(|| Error::Io {
                op: "append",
                file: self.name.clone(),
                message: "not found".to_owned(),
            })?;
            buf.extend_from_slice(bytes);
            Ok(())
        }

        fn sync(&mut self) -> Result<()> {
            Ok(())
        }

        fn sync_data(&mut self) -> Result<()> {
            Ok(())
        }

        fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
            Ok(Box::new(LoomSyncHandle))
        }
    }

    struct LoomReadFile {
        data: Vec<u8>,
    }

    impl VfsReadFile for LoomReadFile {
        fn len(&self) -> Result<u64> {
            Ok(self.data.len() as u64)
        }

        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            let start = (offset as usize).min(self.data.len());
            let end = start.saturating_add(len).min(self.data.len());
            Ok(self.data[start..end].to_vec())
        }
    }

    struct LoomVfsLock;
    impl VfsLock for LoomVfsLock {}

    impl Vfs for LoomVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            let mut files = lock(&self.files);
            files.insert(name.to_owned(), Vec::new());
            Ok(Box::new(LoomWriteFile {
                files: Arc::clone(&self.files),
                name: name.to_owned(),
            }))
        }

        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            let files = lock(&self.files);
            if !files.contains_key(name) {
                return Err(Error::Io {
                    op: "open",
                    file: name.to_owned(),
                    message: "not found".to_owned(),
                });
            }
            Ok(Box::new(LoomWriteFile {
                files: Arc::clone(&self.files),
                name: name.to_owned(),
            }))
        }

        fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
            let files = lock(&self.files);
            let data = files.get(name).cloned().ok_or_else(|| Error::Io {
                op: "open_read",
                file: name.to_owned(),
                message: "not found".to_owned(),
            })?;
            Ok(Box::new(LoomReadFile { data }))
        }

        fn rename(&self, from: &str, to: &str) -> Result<()> {
            let mut files = lock(&self.files);
            let data = files.remove(from).ok_or_else(|| Error::Io {
                op: "rename",
                file: from.to_owned(),
                message: "not found".to_owned(),
            })?;
            files.insert(to.to_owned(), data);
            Ok(())
        }

        fn remove(&self, name: &str) -> Result<()> {
            let mut files = lock(&self.files);
            files.remove(name);
            Ok(())
        }

        fn exists(&self, name: &str) -> Result<bool> {
            let files = lock(&self.files);
            Ok(files.contains_key(name))
        }

        fn list(&self) -> Result<Vec<String>> {
            let files = lock(&self.files);
            let mut keys: Vec<String> = files.keys().cloned().collect();
            keys.sort();
            Ok(keys)
        }

        fn sync_dir(&self) -> Result<()> {
            Ok(())
        }

        fn random_u64(&self) -> u64 {
            0x1002
        }

        fn lock(&self) -> Result<Box<dyn VfsLock>> {
            Ok(Box::new(LoomVfsLock))
        }

        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            copy_export(self, name, len, dest, to)
        }
    }

    /// Lightweight sidecar model for exhaustive Loom schedule exploration.
    #[derive(Clone, Debug, Default)]
    struct LoomIndex {
        mask: u64,
    }

    #[derive(Clone, Copy, Debug)]
    struct LoomOp {
        bit: u32,
    }

    impl SidecarIndex for LoomIndex {
        type Meta = ();
        type Op = LoomOp;
        type Scratch = ();
        const REBASE_ON_PERSIST: bool = true;

        fn empty(_max_index_bytes: usize) -> Self {
            Self { mask: 0 }
        }

        fn filename(id: IndexId) -> String {
            format!("loom-{:08}.lm", id.get())
        }

        fn touches_mutation(_meta: &(), _op: &MutationOp) -> bool {
            true
        }

        fn extract_op(
            _meta: &(),
            doc_id: u32,
            _op: &MutationOp,
            _post_image: Option<&Row>,
            _scratch: &mut (),
        ) -> Option<LoomOp> {
            Some(LoomOp { bit: doc_id })
        }

        fn apply_prepared_op(
            &mut self,
            op: LoomOp,
            persist_ops: Option<&mut Vec<LoomOp>>,
        ) -> (u32, usize) {
            self.mask |= 1u64 << op.bit;
            if let Some(buf) = persist_ops {
                buf.push(LoomOp { bit: op.bit });
            }
            (op.bit, 8)
        }

        fn ops_bytes(ops: &[LoomOp]) -> usize {
            ops.len() * 8
        }

        fn index_memory_bytes(&self) -> usize {
            8
        }

        fn eager_refresh_bytes(&self, _touched_docs: usize) -> bool {
            false
        }

        fn snapshot_for_persist(&self) -> Self {
            self.clone()
        }

        fn write_with_ts(
            &self,
            _ts: u64,
            write_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<()> {
            write_chunk(&self.mask.to_le_bytes())
        }

        fn reopen_persisted(final_name: &str, vfs: &dyn Vfs) -> Option<Self> {
            let rf = vfs.open_read(final_name).ok()?;
            let bytes = rf.read_at(0, 8).ok()?;
            let mask = u64::from_le_bytes(bytes.try_into().ok()?);
            Some(Self { mask })
        }
    }

    fn commit_bit(ts: u64, table: TableId, bit: u64) -> CommitRecord {
        CommitRecord {
            txn_id: rizzdb_core::TxnId::new(ts),
            commit_ts: Timestamp::new(ts),
            catalog_version: rizzdb_core::CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table,
                row_id: RowId::new(bit),
                op: MutationOp::Put(Row::new(vec![Value::Int64(bit as i64)])),
            }],
        }
    }

    fn persist_rebase_model(with_rebase: bool) {
        loom::model(move || {
            let vfs = Arc::new(LoomVfs::new());
            let store = Arc::new(SidecarIndexStore::<LoomIndex>::with_sidecar_budget(
                SidecarBudget {
                    max_buffer_bytes: 1024,
                    max_index_bytes: 0,
                    max_resident_bytes: None,
                },
            ));
            let tid = TableId::new(1);
            let iid = IndexId::new(1);
            let live = store.register(
                iid,
                tid,
                (),
                LoomIndex { mask: 1 << 0 },
                true,
                Timestamp::new(1),
                Timestamp::new(1),
                false,
            );

            let store_c = Arc::clone(&store);
            let writer = loom::thread::spawn(move || {
                let c = commit_bit(2, tid, 1);
                store_c.apply_commit(&c, &[None]);
            });

            if with_rebase {
                SidecarIndexStore::persist_one(&live, vfs.as_ref(), Timestamp::new(1), |_| Ok(()))
                    .unwrap();
            } else {
                // Broken persist that installs the persisted snapshot without rebasing commits
                // that landed while streaming outside the lock.
                let snap = live.read_state().index.snapshot_for_persist();
                let mut state = write(&live.inner);
                state.index = snap;
            }

            writer.join().unwrap();
            let final_mask = live.read_state().index.mask;
            assert_eq!(
                final_mask,
                (1 << 0) | (1 << 1),
                "lost concurrent commit during persist"
            );
        });
    }

    #[test]
    fn loom_sidecar_persist_rebase_never_loses_commit() {
        persist_rebase_model(true);
    }

    #[test]
    #[should_panic(expected = "lost concurrent commit during persist")]
    fn loom_sidecar_persist_rebase_never_loses_commit_must_fail() {
        persist_rebase_model(false);
    }

    fn build_replay_model(with_buffer: bool) {
        loom::model(move || {
            let store = Arc::new(SidecarIndexStore::<LoomIndex>::with_sidecar_budget(
                SidecarBudget {
                    max_buffer_bytes: 1024,
                    max_index_bytes: 0,
                    max_resident_bytes: None,
                },
            ));
            let tid = TableId::new(1);
            let iid = IndexId::new(1);
            let live = store.register_building(iid, tid, (), Timestamp::new(1));

            let store_c = Arc::clone(&store);
            let writer = loom::thread::spawn(move || {
                let c = commit_bit(2, tid, 1);
                store_c.apply_commit(&c, &[None]);
            });

            if with_buffer {
                let out =
                    live.finish_build(LoomIndex { mask: 1 << 0 }, false, Timestamp::new(1), false);
                assert!(matches!(out, BuildInstallOutcome::Installed { .. }));
            } else {
                // Broken finish that overwrites state without draining build_buffer.
                let mut state = write(&live.inner);
                state.index = LoomIndex { mask: 1 << 0 };
                state.phase = SidecarPhase::Live;
            }

            writer.join().unwrap();
            let final_mask = live.read_state().index.mask;
            assert_eq!(
                final_mask,
                (1 << 0) | (1 << 1),
                "lost concurrent commit during build"
            );
        });
    }

    #[test]
    fn loom_sidecar_build_replay_never_loses_commit() {
        build_replay_model(true);
    }

    #[test]
    #[should_panic(expected = "lost concurrent commit during build")]
    fn loom_sidecar_build_replay_never_loses_commit_must_fail() {
        build_replay_model(false);
    }

    fn drop_during_persist_model(with_closed_guard: bool) {
        loom::model(move || {
            let vfs = Arc::new(LoomVfs::new());
            let store = Arc::new(SidecarIndexStore::<LoomIndex>::with_sidecar_budget(
                SidecarBudget {
                    max_buffer_bytes: 1024,
                    max_index_bytes: 0,
                    max_resident_bytes: None,
                },
            ));
            let tid = TableId::new(1);
            let iid = IndexId::new(1);
            let live = store.register(
                iid,
                tid,
                (),
                LoomIndex { mask: 1 << 0 },
                true,
                Timestamp::new(1),
                Timestamp::new(1),
                false,
            );

            let store_d = Arc::clone(&store);
            let vfs_d = Arc::clone(&vfs);
            let dropper = loom::thread::spawn(move || {
                store_d.remove_index(iid, Some(vfs_d.as_ref()));
            });

            if with_closed_guard {
                SidecarIndexStore::persist_one(&live, vfs.as_ref(), Timestamp::new(1), |_| Ok(()))
                    .unwrap();
            } else {
                // Broken persist that writes without checking `dropped` after rename.
                let name = LoomIndex::filename(iid);
                let mut f = vfs.create(&name).unwrap();
                f.append(&1u64.to_le_bytes()).unwrap();
                f.sync().unwrap();
                let mut state = write(&live.inner);
                state.phase = SidecarPhase::Live;
            }

            dropper.join().unwrap();
            assert!(
                matches!(live.read_state().phase, SidecarPhase::Closed),
                "closed sidecar resurrected"
            );
            assert!(
                !vfs.exists(&LoomIndex::filename(iid)).unwrap(),
                "orphan sidecar file left after drop"
            );
            assert!(
                !vfs.exists(&format!("{}.tmp", LoomIndex::filename(iid)))
                    .unwrap(),
                "orphan sidecar tmp file left after drop"
            );
        });
    }

    #[test]
    fn loom_sidecar_drop_during_persist_leaves_no_orphan_or_resurrection() {
        drop_during_persist_model(true);
    }

    #[test]
    #[should_panic]
    fn loom_sidecar_drop_during_persist_leaves_no_orphan_or_resurrection_must_fail() {
        drop_during_persist_model(false);
    }
}
