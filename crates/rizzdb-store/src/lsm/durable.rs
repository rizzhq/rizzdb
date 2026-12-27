//! The `durability` mutex and the manifest: `impl DurableComponent`, the installs and
//! retire.

use rizzdb_core::FxSet;

use rizzdb_core::{Error, Result, TableDef, Timestamp};
use rizzdb_log::Checkpointer;
use rizzdb_log::files::{FileId, FileKind, corrupted};
use rizzdb_log::manifest::{LsmEntry, LsmTree, RunRef};
use rizzdb_lsm::memtable::DeltaWriter;
use rizzdb_lsm::{FlushOutput, KeyLogWriter, LEVELS, Levels, Tree, Version};

use crate::authority::{
    CheckpointTicket, ComponentEdit, ComponentFiles, TableComponent, lock_manifest,
};
use crate::table::DurableComponent;
use rizzdb_sync::locks::{LockClass, LockStats, WORK_BOUND, rank};
use rizzdb_sync::sync::{AtomicBool, AtomicU64, Mutex, Ordering};

use super::{
    FlushState, Frozen, Handle, LsmAuthority, LsmConfig, LsmEnv, LsmRoot, MemRoot, MemWriter,
    Publisher, RETAINED_CAP, RetainedLog, SchemaSnapshot, Uninstalled, block_format, std_lock,
};

/// Durability state, changed only under the manifest mutex (`component`, `uninstalled`) or by
/// the capture (`capture`, commit section). A rank-7 mutex held O(1) or O(uninstalled).
#[derive(Debug, Default)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(super) struct Durability {
    pub(super) component: Option<LsmEntry>,
    /// Oldest first.
    pub(super) uninstalled: Vec<Uninstalled>,
    /// The last capture.
    capture: Option<Capture>,
}

/// What `begin_checkpoint` recorded for its ticket.
#[derive(Clone, Copy, Debug)]
struct Capture {
    token: u64,
    /// The checkpoint timestamp `C`.
    ts: Timestamp,
    /// Live bytes at `C`.
    live: u64,
    /// [`LsmEnv::wal_position`] at the capture (the entry's WAL position once raised to `C`).
    wal: u64,
}

/// The tree `tree` of `entry` (an empty tree if the entry has none).
pub(super) fn entry_tree(entry: &LsmEntry, tree: Tree) -> LsmTree {
    entry
        .tree(tree.kind())
        .cloned()
        .unwrap_or(LsmTree { levels: Vec::new() })
}

impl LsmAuthority {
    fn build(
        def: TableDef,
        created_at: Timestamp,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
        version: Version,
        component: Option<LsmEntry>,
    ) -> Self {
        let schema = std::sync::Arc::new(SchemaSnapshot::new(&def, Timestamp::ZERO));
        let durable_through = def
            .evolution
            .dropped
            .values()
            .map(|ts| ts.get())
            .max()
            .unwrap_or(0);
        let mem_schema = schema.mem_schema.clone();
        // Chunks scale with the memtable: a tiny test memtable is not frozen by one chunk's
        // slots, a large one copies few chunk pointers per new chunk.
        let chunk_entries = (config.memtable_bytes() / 4_096).clamp(16, WORK_BOUND);
        let (next_sequence, replay_from, live) =
            component.as_ref().map_or((0, created_at, 0), |e| {
                (e.next_sequence, e.replay_from, e.live_bytes)
            });
        let index_states = component
            .as_ref()
            .map(|e| e.index_states().into_iter().collect())
            .unwrap_or_default();
        let writer = MemWriter {
            rows: DeltaWriter::new(mem_schema.clone(), 0, chunk_entries, chunk_entries),
            logs: version
                .trees()
                .iter()
                .map(Levels::tree)
                .filter(|t| t.is_key_form())
                .map(|t| (t, KeyLogWriter::new(chunk_entries, chunk_entries)))
                .collect(),
            first_ts: None,
            first_wal: None,
        };
        let mem = MemRoot {
            bytes: 0,
            key_bytes: 0,
            ..Self::mem_root(&writer)
        };
        let initial_meta = version.metadata_bytes();
        if initial_meta > 0 {
            env.counters.metadata_delta(initial_meta, 0);
        }
        let root = LsmRoot {
            mem,
            frozen: std::sync::Arc::new([]),
            version: std::sync::Arc::new(version),
            uninstalled: 0,
        };
        let row_cache = super::RowCache::for_table(&env.row_cache, def.id.get());
        let retire = env.retire.clone();
        Self {
            def,
            // lock: leaf (LSM schema snapshot)
            schema: rizzdb_sync::sync::EngineMutex::new(schema),
            // The definition a table opens with is the catalog's at `checkpoint_ts`: its drops
            // are in a durable system file (code review of items 2b and 3, finding 3).
            durable_through: AtomicU64::new(durable_through),
            schema_changed_at: AtomicU64::new(0),
            config: *config,
            env,
            locks,
            batch: WORK_BOUND,
            chunk_entries,
            next_sequence: AtomicU64::new(next_sequence),
            committed_next: AtomicU64::new(next_sequence),
            applied: AtomicU64::new(replay_from.get()),
            lower: AtomicU64::new(replay_from.get()),
            live_bytes: AtomicU64::new(live),
            publisher: Publisher::new(root),
            writer: Mutex::new(writer),
            retained: Mutex::new(RetainedLog::new(RETAINED_CAP)),
            // lock: leaf (LSM durability watermarks)
            durability: rizzdb_sync::sync::EngineMutex::new(Durability {
                component,
                ..Durability::default()
            }),
            // lock: rank::STORAGE_MAINT (LSM flush serializer)
            flush: rizzdb_sync::sync::EngineMutex::new(FlushState::new(retire)),
            // lock: leaf (per-tree compaction mutex map)
            compaction: rizzdb_sync::sync::EngineMutex::default(),
            next_token: AtomicU64::new(1),
            replay_wal: AtomicU64::new(0),
            storage: AtomicBool::new(false),
            flushes: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            spills_skipped: AtomicU64::new(0),
            #[cfg(feature = "testing")]
            install_hook: rizzdb_sync::sync::EngineMutex::new(None),
            #[cfg(feature = "testing")]
            flush_hook: rizzdb_sync::sync::EngineMutex::new(None),
            // lock: leaf (per-tree corruption map)
            corrupt: rizzdb_sync::sync::EngineMutex::default(),
            // lock: leaf (index tree states map)
            index_states: rizzdb_sync::sync::EngineMutex::new(index_states),
            // lock: leaf (completed index tree set)
            complete: rizzdb_sync::sync::EngineMutex::default(),
            any_corrupt: AtomicBool::new(false),
            // lock: leaf (idle flush marks)
            flush_marks: rizzdb_sync::sync::EngineMutex::default(),
            task_dead: AtomicBool::new(false),
            storage_news: AtomicBool::new(false),
            row_cache,
            write_gen: AtomicU64::new(0),
        }
    }

    /// An empty table created at `created_at` (no manifest entry: `needs_write`); coverage
    /// `[created_at, created_at]`.
    pub fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        let id = def.id;
        let pk_id = def.primary_key_index;
        let version = match pk_id {
            Some(pk) => Version::from_trees(vec![
                Levels::empty(Tree::Rows, id),
                Levels::empty(Tree::Index(pk), id),
            ]),
            None => Version::empty(id),
        };
        let a = Self::build(def, created_at, config, env, locks, version, None);
        if let Some(pk) = pk_id {
            std_lock(&a.index_states).insert(pk, rizzdb_log::manifest::IndexTreeState::Backfilled);
            std_lock(&a.complete).insert(pk, Timestamp::ZERO);
        }
        a.next_sequence.store(next_sequence, Ordering::Relaxed);
        a.committed_next.store(next_sequence, Ordering::Relaxed);
        a
    }

    /// Recovery open: opens every run of `entry` (`RunHandle::open_format` with the table's
    /// block format, checking the manifest metadata), builds a shape-checked `Version` from the
    /// levels with empty memtables, coverage `[replay_from, replay_from]`, and restores
    /// `next_sequence` and live bytes from the entry.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming the run and the check; `Io` for a missing run.
    pub fn open(
        def: TableDef,
        created_at: Timestamp,
        entry: &LsmEntry,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
    ) -> Result<Self> {
        let id = def.id;
        let format = block_format(&def);
        let open = |kind| {
            let tree = Tree::of_kind(kind);
            Levels::from_tree(tree, id, &entry_tree(entry, tree), |r| {
                env.open_run(r, tree, id, &format)
            })
        };
        let version = Version::from_trees(
            entry
                .trees()
                .map(|(kind, _)| open(kind))
                .collect::<Result<_>>()?,
        );
        Ok(Self::build(
            def,
            created_at,
            config,
            env.clone(),
            locks,
            version,
            Some(entry.clone()),
        ))
    }

    /// Whether `schema`'s definition is in a durable checkpoint's system file.
    fn durable(&self, schema: &SchemaSnapshot) -> bool {
        schema.changed_at.get() <= self.durable_through.load(Ordering::Acquire)
    }

    pub(super) fn allocate(
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<FileId> {
        let (mut m, _rank) = lock_manifest(manifest);
        m.allocate()
    }

    pub(super) fn retire(&self, ids: impl IntoIterator<Item = FileId>) {
        self.env
            .retire
            .retire_all(ids.into_iter().map(|id| (id, FileKind::Run)));
    }

    /// Step 4 (durable) or step 0 (in memory) under the manifest mutex. On an error the outputs
    /// are retired (their handles' drop, or explicitly before they were opened).
    pub(super) fn install_flush(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        f: &Frozen,
        mut out: FlushOutput,
        files: &[FileId],
    ) -> Result<()> {
        let id = self.def.id;
        // The run of an index dropped during the flush is not installed.
        // (A drop under the manifest mutex below is ordered after this by the edit's list.)
        let attached = self.index_trees();
        let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut out.runs)
            .into_iter()
            .partition(|(t, _)| !matches!(t, Tree::Index(_)) || attached.contains(t));
        out.runs = keep;
        self.retire(gone.iter().map(|(_, r)| r.file.id));
        let files: Vec<FileId> = files
            .iter()
            .copied()
            .filter(|f| gone.iter().all(|(_, r)| r.file.id != *f))
            .collect();
        let files = &files[..];
        // ADR-0037 rule 4: the trees this flush writes a run into are not idle from here on
        // (marked before the install: a failed install is retried as a new flush).
        self.mark_flushed(&out.runs);
        let mut handles = Vec::new();
        for (tree, run) in &out.runs {
            match self.env.open_run(run, *tree, id, &self.schema().format) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    let opened: FxSet<FileId> = handles.iter().map(|h| h.id()).collect();
                    self.retire(files.iter().copied().filter(|f| !opened.contains(f)));
                    return Err(e);
                }
            }
        }
        let (mut m, _rank) = lock_manifest(manifest);
        let root = self.load();
        if root.frozen.last().map(|o| o.token) != Some(f.token) {
            debug_assert!(
                false,
                "engine bug: the flushed memtable is not the oldest frozen"
            );
            return Err(Error::Unsupported {
                message: format!(
                    "table {}: flush of a memtable no longer frozen",
                    self.def.name
                ),
            });
        }
        drop(root);
        let mut d = std_lock(&self.durability);
        // A memtable whose schema is newer than the
        // durable system file installs in memory only; the next checkpoint names it.
        if d.component.is_some()
            && self.storage.load(Ordering::Acquire)
            && self.durable(&f.schema)
            && !f.spill_only
        {
            // Step 4: name the uninstalled runs (oldest first), then this flush's outputs.
            let indexes = self.index_list();
            let listed = |t: &Tree| match t {
                Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                Tree::Rows => true,
            };
            let runs = d
                .uninstalled
                .iter()
                .flat_map(|u| u.runs.iter())
                .chain(&out.runs)
                .filter(|(t, _)| listed(t))
                .map(|(t, r)| (t.kind(), r.clone()))
                .collect();
            let mut needed_blob_ids: FxSet<FileId> = FxSet::new();
            for h in &handles {
                if listed(&h.tree()) {
                    for &bid in h.blob_ids() {
                        needed_blob_ids.insert(FileId(bid));
                    }
                }
            }
            if !d.uninstalled.is_empty() {
                let uninstalled_run_ids: FxSet<FileId> = d
                    .uninstalled
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .filter(|(t, _)| listed(t))
                    .map(|(_, r)| r.file.id)
                    .collect();
                let cur = self.load();
                for levels in cur.version.trees() {
                    for l in 0..LEVELS {
                        for h in levels.level(l) {
                            if uninstalled_run_ids.contains(&h.id()) {
                                for &bid in h.blob_ids() {
                                    needed_blob_ids.insert(FileId(bid));
                                }
                            }
                        }
                    }
                }
            }
            drop(d);
            let missing_blobs: Vec<rizzdb_log::manifest::BlobEntry> = self
                .env
                .blobs
                .entries_for_ids(&needed_blob_ids)
                .into_iter()
                .filter(|e| !m.current().blobs.contains_key(&e.file.id))
                .collect();
            let added_blob_ids: Vec<FileId> = missing_blobs.iter().map(|e| e.file.id).collect();
            let edit = ComponentEdit::AddL0Runs {
                indexes,
                runs,
                ts: f.freeze_ts,
                next_sequence: f.next_sequence,
                live_bytes: f.live_bytes,
            };
            let entry = if missing_blobs.is_empty() {
                self.install_edit(&mut m, &edit)?
            } else {
                let ops = vec![
                    rizzdb_log::manifest::EditOp::AddBlobs {
                        blobs: missing_blobs,
                    },
                    rizzdb_log::manifest::EditOp::Table {
                        table: id,
                        edit: edit.clone(),
                    },
                ];
                m.install_edit(&rizzdb_log::manifest::ManifestEdit::new(ops))?;
                self.env.blobs.confirm_manifested(&added_blob_ids);
                match &m.current().tables[&id] {
                    TableComponent::Lsm(e) => e.clone(),
                    TableComponent::FullState(_) => {
                        unreachable!("an LSM edit yields an LSM entry")
                    }
                }
            };
            self.replay_wal.fetch_max(f.freeze_wal, Ordering::Relaxed);
            self.installed_locked(&entry, &handles, Some(f.token));
        } else {
            // Step 0: in memory only; the runs join the `Version` in front of level 0.
            let cur = self.load();
            let mut trees = Vec::new();
            for levels in cur.version.trees() {
                let tree = levels.tree();
                let mut runs: Vec<Vec<Handle>> =
                    (0..LEVELS).map(|l| levels.level(l).to_vec()).collect();
                runs[0].splice(
                    0..0,
                    handles.iter().filter(|h| h.tree() == tree).rev().cloned(),
                );
                trees.push(Levels::new(tree, id, runs)?);
            }
            drop(cur);
            d.uninstalled.push(Uninstalled {
                freeze_ts: f.freeze_ts,
                runs: out.runs.clone(),
            });
            let uninstalled = d.uninstalled.len();
            drop(d);
            self.swap_version(Version::from_trees(trees), Some(f.token), uninstalled);
        }
        drop(m);
        Ok(())
    }

    /// Installs `edit` of this table's entry (manifest mutex held; one edit
    /// appended to the manifest, O(entry), no clone of the manifest); returns the installed
    /// entry. The runs it stopped referencing are retired when their handles drop, not from
    /// the outcome: an older `Version` may still read them.
    pub(super) fn install_edit(
        &self,
        m: &mut Checkpointer,
        edit: &ComponentEdit,
    ) -> Result<LsmEntry> {
        let id = self.def.id;
        m.install_edit(&rizzdb_log::manifest::ManifestEdit::new(vec![
            rizzdb_log::manifest::EditOp::Table {
                table: id,
                edit: edit.clone(),
            },
        ]))?;
        match &m.current().tables[&id] {
            TableComponent::Lsm(e) => Ok(e.clone()),
            TableComponent::FullState(_) => unreachable!("an LSM edit yields an LSM entry"),
        }
    }

    /// Publishes `version` (built under the manifest mutex) with the frozen memtable `token`
    /// removed: O(frozen) under `install`, the old root dropped after it; then bumps the
    /// storage progress generation (stalled committers re-check).
    pub(super) fn swap_version(&self, version: Version, remove: Option<u64>, uninstalled: usize) {
        // Keep any index tree added (`index_added`) after `version` was built, and retain
        // only attached index trees (a drop meanwhile removes one).
        let mut new_meta = 0;
        let old = self.publisher.swap_version_with(
            &self.locks,
            |cur| {
                let attached = std_lock(&self.index_states);
                let next = version.with_trees_of(cur).retain_trees(|t| match t {
                    Tree::Index(i) => attached.contains_key(&i),
                    Tree::Rows => true,
                });
                new_meta = next.metadata_bytes();
                next
            },
            remove,
            uninstalled,
        );
        let (removed, removed_keys) = remove.map_or((0, 0), |t| {
            old.frozen
                .iter()
                .filter(|f| f.token == t)
                .fold((0, 0), |(b, k), f| (b + f.mem.bytes, k + f.mem.key_bytes))
        });
        self.env.counters.memtable_delta(0, removed);
        self.env.counters.key_log_delta(0, removed_keys);
        self.env
            .counters
            .metadata_delta(new_meta, old.version.metadata_bytes());
        drop(old);
        self.note_storage_news();
        self.env.progress.bump();
    }

    /// `installed` (manifest mutex held): adopt `entry`, drop the runs it names from the
    /// uninstalled list, build the `Version` from the entry plus the runs still uninstalled (in
    /// front of level 0) outside `install`, remove the frozen memtable `remove` of a step-4
    /// flush, swap in O(1).
    pub(super) fn installed_locked(&self, entry: &LsmEntry, fresh: &[Handle], remove: Option<u64>) {
        rizzdb_sync::locks::assert_held(rank::MANIFEST, "LsmAuthority::installed_locked");
        let named: FxSet<FileId> = entry.runs().map(|r| r.file.id).collect();
        // Everything here runs under the manifest mutex, which every change of `uninstalled`
        // and `component` holds (flush step 0 included), so the list read now is the list
        // adopted after the swap's build; the test hook below sits in that window.
        // A dropped index's run is never named; it does not keep a flush
        // uninstalled.
        let attached_now = self.index_trees();
        let still = |u: &Uninstalled| {
            u.runs.iter().any(|(t, r)| {
                (!matches!(t, Tree::Index(_)) || attached_now.contains(t))
                    && !named.contains(&r.file.id)
            })
        };
        let uninstalled: Vec<Uninstalled> = std_lock(&self.durability)
            .uninstalled
            .iter()
            .filter(|u| still(u))
            .cloned()
            .collect();
        let cur = self.load();
        let id = self.def.id;
        let build = |tree: Tree| {
            let mut t = entry_tree(entry, tree);
            if t.levels.is_empty() {
                t.levels.push(Vec::new());
            }
            let extra = uninstalled
                .iter()
                .rev()
                .flat_map(|u| u.runs_of(tree).rev().cloned());
            t.levels[0].splice(0..0, extra);
            Levels::from_tree(tree, id, &t, |r| {
                if let Some(h) = cur.version.find(r.file.id) {
                    return Ok(h.clone());
                }
                if let Some(h) = fresh.iter().find(|h| h.id() == r.file.id) {
                    return Ok(h.clone());
                }
                // Every run an install names was opened before it (no I/O under the manifest
                // mutex; review of 13b item 5).
                debug_assert!(false, "engine bug: run {} installed unopened", r.file.id.0);
                Err(corrupted(
                    &format!("run {}", r.file.id.0),
                    "installed without an open handle",
                ))
            })
            .expect("engine bug: an installed LSM entry does not open")
        };
        // The entry's trees and the attached index trees it does not list yet (an
        // index added after the edit was made; its runs, if any, are uninstalled).
        // An entry tree of an index dropped since stays out (item 8).
        let attached = self.index_trees();
        let mut kinds: Vec<Tree> = entry
            .trees()
            .map(|(kind, _)| Tree::of_kind(kind))
            .filter(|t| !matches!(t, Tree::Index(_)) || attached.contains(t))
            .collect();
        for tree in attached {
            if !kinds.contains(&tree) {
                kinds.push(tree);
            }
        }
        kinds[rizzdb_lsm::version::PRIMARY_TREES..].sort();
        let version = Version::from_trees(kinds.into_iter().map(build).collect());
        drop(cur);
        #[cfg(feature = "testing")]
        {
            let hook = std_lock(&self.install_hook).clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        {
            let mut d = std_lock(&self.durability);
            d.component = Some(entry.clone());
            d.uninstalled.retain(still);
            debug_assert_eq!(
                d.uninstalled.len(),
                uninstalled.len(),
                "manifest mutex held"
            );
        }
        self.swap_version(version, remove, uninstalled.len());
    }
}

impl DurableComponent for LsmAuthority {
    fn component(&self) -> Option<TableComponent> {
        std_lock(&self.durability)
            .component
            .clone()
            .map(TableComponent::Lsm)
    }

    fn needs_write(&self) -> bool {
        std_lock(&self.durability).component.is_none()
    }

    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        // Work item 9: the active memtable is frozen only if the table has no entry yet (its
        // creating `Replace` must cover everything up to `C`), before the storage starts
        // (recovery's re-persist names the replayed tail), if uninstalled runs exist (their
        // naming edit raises `replay_from` to `C`), or if it holds back at least half of
        // `checkpoint_wal_bytes` of WAL. Otherwise it stays active and the ticket keeps the
        // WAL: `replay_from` is not raised past it.
        let needs_write = std_lock(&self.durability).component.is_none();
        let root = self.load();
        let uninstalled = root.uninstalled > 0;
        // The WAL the table holds back starts where its `replay_from` will be after this
        // checkpoint's flushes: the newest frozen memtable's freeze point, else the entry's.
        let base = root
            .frozen
            .first()
            .map_or(self.replay_wal.load(Ordering::Relaxed), |f| f.freeze_wal);
        drop(root);
        let wal = self.env.wal_position();
        let keeps_wal = {
            let mut w = self.locks.lock(&self.writer, LockClass::Authority);
            debug_assert!(
                self.applied.load(Ordering::Relaxed) <= ts.get(),
                "the capture is at or above the last applied commit"
            );
            let empty = w.is_empty();
            let lag = wal.saturating_sub(base);
            // Never for a definition newer than the durable one (replay would feed
            // the kept WAL to a table opened with the older definition).
            let eligible = !needs_write
                && !uninstalled
                && self.storage_started()
                && self.durable(&self.schema());
            let keep = !empty && eligible && lag < self.config.checkpoint_wal_bytes / 2;
            if !empty && !keep {
                if eligible {
                    // Frozen by the WAL bound alone (code review of item 9, L5: counted).
                    self.env
                        .counters
                        .wal_bound_freezes
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.freeze_locked(&mut w, ts);
            }
            keep
        };
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let live = self.live_bytes.load(Ordering::Relaxed);
        std_lock(&self.durability).capture = Some(Capture {
            token,
            ts,
            live,
            wal,
        });
        // Uninstalled runs are read from the published root (review of 13b item 1, finding 1).
        let root = self.load();
        // An attached index tree the entry does not list yet must be named (an index
        // created at or below `C` is listed by every entry with `replay_from ≥ C`).
        let unlisted = {
            let d = std_lock(&self.durability);
            d.component
                .as_ref()
                .is_some_and(|e| e.index_states() != self.index_list())
        };
        let dirty = needs_write || !root.frozen.is_empty() || root.uninstalled > 0 || unlisted;
        CheckpointTicket {
            ts,
            next_sequence,
            dirty,
            token,
            keeps_wal,
        }
    }

    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        _pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        // The test-only checkpoint hook (deterministic interleaving), before the flush mutex.
        files.before_read();
        let manifest = files.manifest();
        let c = ticket.ts;
        let _rank = rizzdb_sync::locks::ranked(rank::STORAGE_MAINT);
        let mut state = std_lock(&self.flush);
        // Frozen memtables at or below `C`, oldest first, each with its own install.
        loop {
            let oldest = self.load().frozen.last().map(|f| f.freeze_ts);
            match oldest {
                Some(f) if f <= c => {
                    self.flush_locked(&mut state, manifest)?;
                }
                _ => break,
            }
        }
        let (_m, _mrank) = lock_manifest(manifest);
        // The attached index trees, read under the manifest
        // mutex. An index attached at or below `C` was attached before the capture; one
        // attached later may be listed too (its tree is empty at `C`).
        let indexes = self.index_list();
        let d = std_lock(&self.durability);
        let live = match d.capture {
            Some(c) if c.token == ticket.token => c.live,
            _ => {
                debug_assert!(false, "engine bug: a ticket without its capture");
                self.live_bytes.load(Ordering::Relaxed)
            }
        };
        if ticket.keeps_wal {
            // Work item 9: the active memtable was not frozen at `C`, so `replay_from` stays
            // at the newest flushed freeze point (the flushes above installed their own). No
            // uninstalled run existed at the capture; one installed since (a flush of
            // a schema newer than the durable one) is of a memtable frozen after `C`, which
            // this checkpoint does not name.
            debug_assert!(d.component.is_some() && d.uninstalled.iter().all(|u| u.freeze_ts > c));
            return Ok(ComponentEdit::RaiseReplayFrom {
                ts: Timestamp::ZERO,
                next_sequence: 0,
            });
        }
        let named: Vec<&Uninstalled> = d
            .uninstalled
            .iter()
            .take_while(|u| u.freeze_ts <= c)
            .collect();
        let oldest_first = |tree: Tree| -> Vec<RunRef> {
            named
                .iter()
                .flat_map(|u| u.runs_of(tree).cloned())
                .collect()
        };
        Ok(match &d.component {
            Some(e) if named.is_empty() && e.index_states() == indexes => {
                ComponentEdit::RaiseReplayFrom {
                    ts: c,
                    next_sequence: ticket.next_sequence,
                }
            }
            Some(_) => ComponentEdit::AddL0Runs {
                indexes: indexes.clone(),
                // Exclude the runs of any index dropped since.
                runs: named
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .filter(|(t, _)| match t {
                        Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                        Tree::Rows => true,
                    })
                    .map(|(t, r)| (t.kind(), r.clone()))
                    .collect(),
                ts: c,
                next_sequence: ticket.next_sequence,
                live_bytes: live,
            },
            None => {
                // The creating entry (13a open item's resolution): level 0 newest first.
                let mut entry = LsmEntry::empty(self.def.id, c, ticket.next_sequence, live);
                entry.merge_indexes(&indexes);
                let kinds: Vec<_> = entry.trees().map(|(kind, _)| kind).collect();
                for kind in kinds {
                    let mut runs = oldest_first(Tree::of_kind(kind));
                    runs.reverse();
                    if let Some(tree) = entry.tree_mut(kind) {
                        *tree = LsmTree { levels: vec![runs] };
                    }
                }
                ComponentEdit::Replace(TableComponent::Lsm(entry))
            }
        })
    }

    fn installed(&self, entry: &TableComponent) {
        match entry {
            TableComponent::Lsm(e) => {
                // A checkpoint that raised the entry to its `C` moves the table's WAL position.
                let capture = std_lock(&self.durability).capture;
                if let Some(c) = capture.filter(|c| e.replay_from >= c.ts) {
                    self.replay_wal.fetch_max(c.wal, Ordering::Relaxed);
                }
                self.installed_locked(e, &[], None);
            }
            TableComponent::FullState(_) => {
                unreachable!(
                    "engine bug: a full-state entry for LSM table {}",
                    self.def.id
                )
            }
        }
    }

    fn checkpoint_installed(&self, c: Timestamp) {
        self.durable_through.fetch_max(c.get(), Ordering::AcqRel);
    }

    fn end_replay_at(&self, visible_ts: Timestamp, prune_horizon: Timestamp) {
        debug_assert!(
            self.applied.load(Ordering::Relaxed) <= visible_ts.get(),
            "replay ends at the last record"
        );
        debug_assert!(
            prune_horizon <= visible_ts,
            "prune_horizon must not exceed visible_ts"
        );
        self.applied.store(visible_ts.get(), Ordering::Release);
        self.lower.store(prune_horizon.get(), Ordering::Release);
    }
}

/// Output of [`LsmAuthority::bulk_load_write`].
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct BulkLoadRuns {
    /// Persisted row-tree runs at the deepest level.
    pub rows: Vec<RunRef>,
    /// Persisted primary-key index runs at the deepest level.
    pub keys: Vec<RunRef>,
    /// Out-of-row `.blb` files created during bulk ingestion.
    pub blobs: Vec<rizzdb_log::manifest::BlobEntry>,
    /// Total number of rows written.
    pub count: u64,
    /// Total encoded row payload bytes written.
    pub live_bytes: u64,
}

impl LsmAuthority {
    /// Whether this empty LSM/Column table can accept direct-run bulk ingestion (storage active,
    /// no rows, no memtable or run data, no attached secondary ordered indexes, not corrupt).
    pub fn can_bulk_load(&self) -> bool {
        if !self.storage.load(Ordering::Acquire) || self.any_corrupt.load(Ordering::Acquire) {
            return false;
        }
        if self.next_sequence.load(Ordering::Acquire) != 0
            || self.committed_next.load(Ordering::Acquire) != 0
        {
            return false;
        }
        if std_lock(&self.index_states)
            .keys()
            .any(|&id| Some(id) != self.def.primary_key_index)
        {
            return false;
        }
        if std_lock(&self.durability)
            .component
            .as_ref()
            .is_some_and(|e| {
                e.indexes
                    .iter()
                    .any(|ix| Some(ix.index) != self.def.primary_key_index)
            })
        {
            return false;
        }
        let root = self.load();
        root.mem.bytes == 0
            && root.mem.rows.version_count() == 0
            && root.frozen.is_empty()
            && root.uninstalled == 0
            && root
                .version
                .trees()
                .iter()
                .all(|t| t.runs().next().is_none())
    }

    /// Streams `rows` directly into sorted `Tree::Rows` and (when keyed) primary-key
    /// `Tree::Index(pk_id)` runs at `load_ts` using deep level group bounds (no WAL, no memtable,
    /// no L0 compaction). Validates every row against `def` and rejects duplicate primary keys
    /// before returning. Every created `FileId` is pushed to `files` (or `blob_files` for `.blb`)
    /// so the caller can retire them on error.
    ///
    /// When `rows_opts` uses column format and `executor` has background workers (ADR-0011),
    /// closed row groups are encoded (`GroupBuilder::finish`) in parallel on worker threads while
    /// the calling thread builds the next group and extracts primary keys.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_load_write(
        &self,
        def: &TableDef,
        load_ts: Timestamp,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        retire_queue: &rizzdb_log::checkpoint::RetireQueue,
        executor: Option<&dyn BulkEncoderPool>,
        max_key_buf_bytes: Option<usize>,
        inline_value_threshold: usize,
        cancel: Option<&dyn Fn() -> Result<()>>,
        files: &mut Vec<FileId>,
        spill_files: &mut Vec<FileId>,
        blob_files: &mut Vec<FileId>,
    ) -> Result<BulkLoadRuns> {
        let _consumer = self
            .env
            .memory
            .register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let schema = self.schema();
        let [_, deep] = self.group_bounds();
        let rows_opts = rizzdb_lsm::RunOptions {
            block_bytes: self.config.block_bytes.max(1),
            bloom_bits_per_key: self.config.bloom_bits_per_key,
            origin: rizzdb_lsm::Origin::Compaction,
            format: schema.format.clone(),
            compression: rizzdb_lsm::run::BlockCompression::Lz4,
            group_entries: deep.group_entries,
            group_bytes: deep.group_bytes,
            max_group_entries: deep.max_group_entries,
            max_group_bytes: deep.max_group_bytes,
            cluster_bytes: self.effective_cluster_bytes(),
        };
        let keys_opts = rizzdb_lsm::RunOptions {
            format: rizzdb_lsm::colblock::BlockFormat::Entries,
            ..rows_opts.clone()
        };
        let target = self.config.compaction().run_target_bytes.max(1);
        let slot_count = schema.slot_count();
        let configured_cap = max_key_buf_bytes.unwrap_or(16 * 1024 * 1024);
        let fair = _consumer.fair_budget(256 << 10);
        let mut key_buf_cap = if fair == u64::MAX {
            configured_cap.max(256 * 1024)
        } else {
            configured_cap
                .min(usize::try_from(fair).unwrap_or(usize::MAX))
                .max(4096)
        };
        let _bulk_mem_guard = if def.primary_key_index.is_none() {
            rizzdb_core::MemoryGuard::empty(
                self.env.memory.clone(),
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            )
        } else {
            match self.env.memory.try_reserve(
                rizzdb_core::MemoryClass::MaintenanceRecovery,
                key_buf_cap as u64,
            ) {
                Some(g) => g,
                None => {
                    let rem = usize::try_from(
                        self.env
                            .memory
                            .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery),
                    )
                    .unwrap_or(usize::MAX);
                    let shrunk = rem.min(key_buf_cap);
                    if shrunk >= 4096
                        && let Some(g) = self.env.memory.try_reserve(
                            rizzdb_core::MemoryClass::MaintenanceRecovery,
                            shrunk as u64,
                        )
                    {
                        key_buf_cap = shrunk;
                        g
                    } else {
                        return Err(self.env.memory.budget_exceeded_error(
                            rizzdb_core::MemoryClass::MaintenanceRecovery,
                            key_buf_cap as u64,
                        ));
                    }
                }
            }
        };

        let mut row_runs = Vec::new();
        let mut row_writer: Option<rizzdb_lsm::RunWriter> = None;
        let mut blob_writer: Option<rizzdb_log::blob::BlobFileWriter> = None;
        let mut blob_entries: Vec<rizzdb_log::manifest::BlobEntry> = Vec::new();
        let mut key_sorter = BulkKeySorter::new(
            &*self.env.vfs,
            self.def.id,
            def.primary_key_index.map(Tree::Index),
            slot_count,
            load_ts,
            keys_opts,
            target,
            key_buf_cap,
            manifest,
            retire_queue,
            spill_files,
            cancel,
        );
        let mut seq = 0u64;
        let mut live_bytes = 0u64;

        let externalize = |row: rizzdb_core::Row,
                           blob_writer: &mut Option<rizzdb_log::blob::BlobFileWriter>,
                           blob_entries: &mut Vec<rizzdb_log::manifest::BlobEntry>,
                           blob_files: &mut Vec<FileId>|
         -> Result<rizzdb_core::Row> {
            crate::blobs::check_row_value_sizes(&row)?;
            let mut any = false;
            for (i, v) in row.values().iter().enumerate() {
                let cid = rizzdb_core::ColumnId::new(u16::try_from(i).expect("columns fit u16"));
                if !def.is_key_column(cid)
                    && !def.is_dropped(cid)
                    && crate::blobs::blob_payload(v, inline_value_threshold).is_some()
                {
                    any = true;
                    break;
                }
            }
            if !any {
                return Ok(row);
            }
            let mut blobs: Vec<(u16, rizzdb_core::BlobKind, rizzdb_core::BlobRef)> =
                row.blobs().to_vec();
            let mut values = row.values().to_vec();
            for (i, val) in values.iter_mut().enumerate() {
                let slot = u16::try_from(i).expect("columns fit u16");
                let cid = rizzdb_core::ColumnId::new(slot);
                if def.is_key_column(cid) || def.is_dropped(cid) {
                    continue;
                }
                let Some((kind, bytes)) = crate::blobs::blob_payload(val, inline_value_threshold)
                else {
                    continue;
                };
                if blob_writer
                    .as_ref()
                    .is_some_and(|w| w.bytes_written() >= crate::blobs::BLOB_FILE_TARGET_BYTES)
                {
                    let w = blob_writer.take().expect("active blob writer");
                    let file = w.finish()?;
                    blob_entries.push(rizzdb_log::manifest::BlobEntry {
                        table: self.def.id,
                        file,
                        created_ts: load_ts,
                    });
                }
                if blob_writer.is_none() {
                    let fid = Self::allocate(manifest)?;
                    blob_files.push(fid);
                    *blob_writer = Some(rizzdb_log::blob::BlobFileWriter::create(
                        &*self.env.vfs,
                        fid,
                    )?);
                }
                let w = blob_writer.as_mut().expect("created above");
                let bref = w.append_blob(kind, bytes)?;
                *val = rizzdb_core::Value::Null;
                blobs.retain(|(s, _, _)| *s != slot);
                blobs.push((slot, kind, bref));
            }
            Ok(rizzdb_core::Row::with_blobs(values, blobs))
        };

        let workers = executor.map_or(0, BulkEncoderPool::concurrent_workers);
        if workers >= 1
            && let rizzdb_lsm::colblock::BlockFormat::Columns(ref specs) = rows_opts.format
        {
            let exec = executor.expect("workers >= 1 implies an executor");
            let n = (slot_count as usize).min(specs.len());
            let gb_specs: std::sync::Arc<[rizzdb_lsm::colblock::ColumnSpec]> = specs[..n].into();
            let bounds = rows_opts.group_bounds();
            let max_in_flight = workers.min(4);
            let mut gb = rizzdb_lsm::group::GroupBuilder::new(std::sync::Arc::clone(&gb_specs));
            let mut group_data_bytes = 0u64;
            let mut group_blob_ids: Vec<u64> = Vec::new();

            type EncodedGroup = (Vec<u8>, rizzdb_lsm::group::GroupMeta);
            // mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
            struct PendingGroup {
                rx: OneShotReceiver<EncodedGroup>,
                fallback: std::sync::Arc<std::sync::Mutex<Option<rizzdb_lsm::group::GroupBuilder>>>,
                data_bytes: u64,
                blob_ids: Vec<u64>,
            }
            let mut in_flight: std::collections::VecDeque<PendingGroup> =
                std::collections::VecDeque::with_capacity(max_in_flight + 1);

            let push_encoded = |bytes: Vec<u8>,
                                meta: rizzdb_lsm::group::GroupMeta,
                                g_data_bytes: u64,
                                g_blob_ids: &[u64],
                                row_writer: &mut Option<rizzdb_lsm::RunWriter>,
                                row_runs: &mut Vec<rizzdb_log::manifest::RunRef>,
                                files: &mut Vec<FileId>|
             -> Result<()> {
                if row_writer.is_none() {
                    let id = Self::allocate(manifest)?;
                    files.push(id);
                    *row_writer = Some(rizzdb_lsm::RunWriter::new(
                        &*self.env.vfs,
                        id,
                        Tree::Rows,
                        self.def.id,
                        slot_count,
                        rows_opts.clone(),
                    )?);
                }
                let w = row_writer.as_mut().expect("created above");
                if !g_blob_ids.is_empty() {
                    w.note_blob_ids(g_blob_ids.iter().copied());
                }
                w.push_encoded_group(bytes, meta, g_data_bytes)?;
                if w.bytes() >= target {
                    row_runs.push(row_writer.take().expect("open").finish()?);
                }
                Ok(())
            };

            let recv_pending = |p: PendingGroup| -> Result<(EncodedGroup, u64, Vec<u64>)> {
                let stolen = p
                    .fallback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let encoded = match stolen {
                    Some(mut b) => b.finish(false),
                    None => match p.rx.recv() {
                        Some(res) => res,
                        None => return Err(Error::Poisoned),
                    },
                };
                Ok((encoded, p.data_bytes, p.blob_ids))
            };

            for row in rows {
                let row = row?;
                def.check_row(&row)?;
                let row = externalize(row, &mut blob_writer, &mut blob_entries, blob_files)?;
                let rlen_usize = rizzdb_log::codec::row_len(&row);
                // Match single-row WAL commit record framing (31-byte CommitRecord header + 17-byte
                // Put mutation header) so direct-run bulk_load and WAL-logged fallback enforce the
                // same per-row limit and never emit > MAX_GROUP_BYTES 1-row groups.
                let single_commit_size = 48usize.saturating_add(rlen_usize);
                if single_commit_size > rizzdb_log::wal::MAX_RECORD {
                    return Err(Error::TransactionTooLarge {
                        size: single_commit_size,
                    });
                }
                let key = def.key_of(&row);
                let rlen = rlen_usize as u64;
                live_bytes += rlen;
                if gb.close_before_with_bytes(
                    seq,
                    Some(row.values().len()),
                    gb.entry_bytes_hint(seq, load_ts, Some(&row)),
                    &bounds,
                ) != rizzdb_lsm::group::Close::No
                {
                    let mut full_gb = std::mem::replace(
                        &mut gb,
                        rizzdb_lsm::group::GroupBuilder::new(std::sync::Arc::clone(&gb_specs)),
                    );
                    let g_bytes = std::mem::take(&mut group_data_bytes);
                    let g_blobs = std::mem::take(&mut group_blob_ids);
                    // Drain any already-finished front groups without blocking.
                    while let Some(front) = in_flight.front() {
                        match front.rx.try_recv() {
                            Ok((bytes, meta)) => {
                                let p = in_flight.pop_front().expect("non-empty");
                                push_encoded(
                                    bytes,
                                    meta,
                                    p.data_bytes,
                                    &p.blob_ids,
                                    &mut row_writer,
                                    &mut row_runs,
                                    files,
                                )?;
                            }
                            Err(TryRecv::Empty) => break,
                            Err(TryRecv::Closed) => {
                                let p = in_flight.pop_front().expect("non-empty");
                                let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                                push_encoded(
                                    bytes,
                                    meta,
                                    d_bytes,
                                    &b_ids,
                                    &mut row_writer,
                                    &mut row_runs,
                                    files,
                                )?;
                            }
                        }
                    }
                    if in_flight.len() >= max_in_flight {
                        // All background workers are busy encoding earlier groups: encode this
                        // group on the calling thread in parallel with them, then drain earlier
                        // groups in strict FIFO order before appending ours.
                        let (my_bytes, my_meta) = full_gb.finish(false);
                        while let Some(p) = in_flight.pop_front() {
                            let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                            push_encoded(
                                bytes,
                                meta,
                                d_bytes,
                                &b_ids,
                                &mut row_writer,
                                &mut row_runs,
                                files,
                            )?;
                        }
                        push_encoded(
                            my_bytes,
                            my_meta,
                            g_bytes,
                            &g_blobs,
                            &mut row_writer,
                            &mut row_runs,
                            files,
                        )?;
                    } else {
                        let (tx, rx) = one_shot();
                        // lock: leaf (bulk_load work-stealing fallback slot)
                        let fallback = std::sync::Arc::new(std::sync::Mutex::new(Some(full_gb)));
                        let worker_slot = std::sync::Arc::clone(&fallback);
                        exec.spawn_once(
                            self.def.id,
                            Box::new(move || {
                                let b = worker_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                if let Some(mut builder) = b {
                                    tx.send(builder.finish(false));
                                }
                            }),
                        );
                        in_flight.push_back(PendingGroup {
                            rx,
                            fallback,
                            data_bytes: g_bytes,
                            blob_ids: g_blobs,
                        });
                    }
                }
                if row.has_blobs() {
                    for fid in row.blob_file_ids() {
                        if !group_blob_ids.contains(&fid) {
                            group_blob_ids.push(fid);
                        }
                    }
                }
                gb.push(seq, load_ts, Some(&row))
                    .map_err(|reason| Error::StorageCorrupted {
                        file: format!("table-{}", self.def.id.get()),
                        offset: 0,
                        reason,
                    })?;
                group_data_bytes += rlen;
                if let Some(key) = key {
                    key_sorter.push(key, seq)?;
                }
                seq += 1;
            }
            // Encode the final partial group inline while workers complete earlier groups.
            let last_group =
                (!gb.is_empty()).then(|| (gb.finish(false), group_data_bytes, group_blob_ids));
            while let Some(p) = in_flight.pop_front() {
                let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                push_encoded(
                    bytes,
                    meta,
                    d_bytes,
                    &b_ids,
                    &mut row_writer,
                    &mut row_runs,
                    files,
                )?;
            }
            if let Some(((bytes, meta), d_bytes, b_ids)) = last_group {
                push_encoded(
                    bytes,
                    meta,
                    d_bytes,
                    &b_ids,
                    &mut row_writer,
                    &mut row_runs,
                    files,
                )?;
            }
        } else {
            for row in rows {
                let row = row?;
                def.check_row(&row)?;
                let row = externalize(row, &mut blob_writer, &mut blob_entries, blob_files)?;
                let rlen_usize = rizzdb_log::codec::row_len(&row);
                let single_commit_size = 48usize.saturating_add(rlen_usize);
                if single_commit_size > rizzdb_log::wal::MAX_RECORD {
                    return Err(Error::TransactionTooLarge {
                        size: single_commit_size,
                    });
                }
                let key = def.key_of(&row);
                live_bytes += rlen_usize as u64;
                if row_writer.is_none() {
                    let id = Self::allocate(manifest)?;
                    files.push(id);
                    row_writer = Some(rizzdb_lsm::RunWriter::new(
                        &*self.env.vfs,
                        id,
                        Tree::Rows,
                        self.def.id,
                        slot_count,
                        rows_opts.clone(),
                    )?);
                }
                let w = row_writer.as_mut().expect("created above");
                let rk = rizzdb_lsm::key::row_key(seq);
                w.push_value(&rk, load_ts, Some(&rizzdb_lsm::RunValue::Row(row)))?;
                if w.bytes() >= target {
                    row_runs.push(row_writer.take().expect("open").finish()?);
                }
                if let Some(key) = key {
                    key_sorter.push(key, seq)?;
                }
                seq += 1;
            }
        }
        if let Some(w) = row_writer {
            row_runs.push(w.finish()?);
        }
        if let Some(w) = blob_writer {
            let file = w.finish()?;
            blob_entries.push(rizzdb_log::manifest::BlobEntry {
                table: self.def.id,
                file,
                created_ts: load_ts,
            });
        }
        if seq == 0 {
            return Ok(BulkLoadRuns {
                rows: Vec::new(),
                keys: Vec::new(),
                blobs: Vec::new(),
                count: 0,
                live_bytes: 0,
            });
        }

        let key_runs = key_sorter.finish(files)?;

        Ok(BulkLoadRuns {
            rows: row_runs,
            keys: key_runs,
            blobs: blob_entries,
            count: seq,
            live_bytes,
        })
    }

    /// Opens the runs written by [`Self::bulk_load_write`] into a `Version` placing them at the
    /// deepest level (`LEVELS - 1`) and builds the corresponding [`LsmEntry`].
    pub fn open_bulk_runs(
        &self,
        load_ts: Timestamp,
        built: &BulkLoadRuns,
    ) -> Result<(LsmEntry, Version)> {
        let id = self.def.id;
        let format = self.schema().format.clone();
        let mut entry = LsmEntry::empty(id, load_ts, built.count, built.live_bytes);
        let mut row_levels = vec![Vec::new(); LEVELS];
        row_levels[LEVELS - 1] = built.rows.clone();
        entry.rows = LsmTree { levels: row_levels };

        let open_tree = |tree: Tree, runs: &[RunRef]| -> Result<Levels> {
            let mut levels: Vec<Vec<Handle>> = vec![Vec::new(); LEVELS];
            for r in runs {
                levels[LEVELS - 1].push(self.env.open_run(r, tree, id, &format)?);
            }
            Levels::new(tree, id, levels)
        };
        let mut trees = vec![open_tree(Tree::Rows, &built.rows)?];
        if let Some(pk_id) = self.def.primary_key_index {
            let mut key_levels = vec![Vec::new(); LEVELS];
            key_levels[LEVELS - 1] = built.keys.clone();
            entry.indexes.push(rizzdb_log::manifest::IndexTreeEntry {
                index: pk_id,
                state: rizzdb_log::manifest::IndexTreeState::Backfilled,
                tree: LsmTree { levels: key_levels },
            });
            trees.push(open_tree(Tree::Index(pk_id), &built.keys)?);
        }
        let version = Version::from_trees(trees);
        Ok((entry, version))
    }

    /// Atomically reserves row sequences `0..count` for a direct-run bulk load if no concurrent
    /// transaction has allocated a sequence on this empty table yet (ADR-0051).
    pub fn try_claim_bulk_sequence(&self, count: u64) -> bool {
        self.next_sequence
            .compare_exchange(0, count, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Streams every row out of a staged direct-run bulk load `version` in batches of at most
    /// `batch_size`, used to fall back transparently to WAL-logged batched transactions if a
    /// concurrent commit or backup hold raced during `bulk_load_write` (ADR-0051).
    pub fn read_bulk_rows(
        version: &Version,
        load_ts: Timestamp,
        batch_size: usize,
        blob_reader: &dyn rizzdb_core::BlobReader,
        mut on_batch: impl FnMut(Vec<rizzdb_core::Row>) -> Result<()>,
    ) -> Result<()> {
        let mut cursor =
            rizzdb_lsm::MergeCursor::new(&[], version.rows(), std::ops::Bound::Unbounded)?;
        let mut batch = Vec::with_capacity(batch_size.min(65_536));
        let mut budget = rizzdb_core::ReadBudget::default();
        while let Some(kv) = cursor.next_key(load_ts)? {
            if let Some(rizzdb_lsm::RunValue::Row(row)) = kv.visible() {
                batch.push(crate::blobs::resolve_row_owned_budgeted(
                    row.clone(),
                    blob_reader,
                    &mut budget,
                )?);
                if batch.len() >= batch_size {
                    budget = rizzdb_core::ReadBudget::default();
                    on_batch(std::mem::replace(
                        &mut batch,
                        Vec::with_capacity(batch_size.min(65_536)),
                    ))?;
                }
            }
        }
        if !batch.is_empty() {
            on_batch(batch)?;
        }
        Ok(())
    }

    /// Publishes an already manifest-installed bulk load into the live in-memory authority.
    pub fn install_bulk_load(
        &self,
        entry: LsmEntry,
        version: Version,
        load_ts: Timestamp,
        wal_now: u64,
    ) {
        self.write_gen.fetch_add(1, Ordering::SeqCst);
        self.row_cache.clear();
        self.next_sequence
            .fetch_max(entry.next_sequence, Ordering::AcqRel);
        self.committed_next
            .fetch_max(entry.next_sequence, Ordering::AcqRel);
        self.live_bytes.store(entry.live_bytes, Ordering::Relaxed);
        self.durable_through
            .fetch_max(load_ts.get(), Ordering::AcqRel);
        self.replay_wal.fetch_max(wal_now, Ordering::Relaxed);
        {
            let mut d = std_lock(&self.durability);
            d.component = Some(entry);
            d.uninstalled.clear();
        }
        self.swap_version(version, None, 0);
        self.applied.store(load_ts.get(), Ordering::Release);
        self.write_gen.fetch_add(1, Ordering::SeqCst);
    }
}

/// Upper bound on simultaneous open spill runs during external-merge primary-key sorting.
const MAX_BULK_KEY_SPILL_FANIN: usize = 16;

/// Heap item for k-way merge over sorted primary-key `Tree::Index(pk_id)` spill runs.
#[derive(Eq, PartialEq)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct SpillMergeItem {
    key: Vec<u8>,
    owner: u64,
    run_idx: usize,
}

impl Ord for SpillMergeItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.run_idx.cmp(&other.run_idx))
    }
}

impl PartialOrd for SpillMergeItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Bounded-memory primary-key sorter for [`LsmAuthority::bulk_load_write`].
///
/// Accumulates `(Key, RowSeq)` pairs up to `key_buf_cap` bytes; when exceeded, sorts the buffer,
/// checks intra-chunk duplicates, and spills a sorted `Tree::Index(pk_id)` run to disk (entries
/// encoded as `enc(pk) || seq_be_8 -> seq_le_8`), compacting older spill runs whenever fan-in
/// reaches the adaptive memory/FD ceiling so peak RAM and open file descriptors remain strictly
/// bounded even for multi-gigabyte streams with megabyte-scale keys.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct BulkKeySorter<'a> {
    vfs: &'a dyn rizzdb_log::Vfs,
    table_id: rizzdb_core::TableId,
    pk_tree: Option<Tree>,
    slot_count: u32,
    load_ts: Timestamp,
    keys_opts: rizzdb_lsm::RunOptions,
    target_run_bytes: u64,
    key_buf_cap: usize,
    manifest: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
    retire_queue: &'a rizzdb_log::checkpoint::RetireQueue,
    spill_files: &'a mut Vec<FileId>,
    cancel: Option<&'a dyn Fn() -> Result<()>>,
    keys: Vec<(rizzdb_core::Key, u64)>,
    keys_bytes: usize,
    max_entry_bytes: usize,
    strictly_ascending: bool,
    spill_runs: Vec<rizzdb_log::manifest::RunRef>,
    /// Direct-streamed runs written while keys arrive in strictly ascending order across buffers.
    streamed_runs: Vec<rizzdb_log::manifest::RunRef>,
    streamed_files: Vec<FileId>,
    streamed_writer: Option<rizzdb_lsm::RunWriter>,
    last_streamed_key: Option<rizzdb_core::Key>,
}

impl<'a> BulkKeySorter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        vfs: &'a dyn rizzdb_log::Vfs,
        table_id: rizzdb_core::TableId,
        pk_tree: Option<Tree>,
        slot_count: u32,
        load_ts: Timestamp,
        keys_opts: rizzdb_lsm::RunOptions,
        target_run_bytes: u64,
        key_buf_cap: usize,
        manifest: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
        retire_queue: &'a rizzdb_log::checkpoint::RetireQueue,
        spill_files: &'a mut Vec<FileId>,
        cancel: Option<&'a dyn Fn() -> Result<()>>,
    ) -> Self {
        Self {
            vfs,
            table_id,
            pk_tree,
            slot_count,
            load_ts,
            keys_opts,
            target_run_bytes,
            key_buf_cap,
            manifest,
            retire_queue,
            spill_files,
            cancel,
            keys: Vec::new(),
            keys_bytes: 0,
            max_entry_bytes: 0,
            strictly_ascending: true,
            spill_runs: Vec::new(),
            streamed_runs: Vec::new(),
            streamed_files: Vec::new(),
            streamed_writer: None,
            last_streamed_key: None,
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if let Some(check) = self.cancel {
            check()?;
        }
        Ok(())
    }

    fn adaptive_fanin(&self) -> usize {
        let per_cursor = self.max_entry_bytes.max(4096);
        (self.key_buf_cap / per_cursor).clamp(2, MAX_BULK_KEY_SPILL_FANIN)
    }

    fn push(&mut self, key: rizzdb_core::Key, seq: u64) -> Result<()> {
        const KEY_HEAP_OVERHEAD: usize = 32;
        let entry_bytes = key
            .as_bytes()
            .len()
            .saturating_add(std::mem::size_of::<(rizzdb_core::Key, u64)>())
            .saturating_add(KEY_HEAP_OVERHEAD);
        if entry_bytes > self.max_entry_bytes {
            self.max_entry_bytes = entry_bytes;
        }
        if self.strictly_ascending
            && let Some((prev, _)) = self.keys.last()
            && key <= *prev
        {
            self.strictly_ascending = false;
        }
        self.keys.push((key, seq));
        self.keys_bytes = self.keys_bytes.saturating_add(entry_bytes);
        if self.keys_bytes >= self.key_buf_cap {
            self.spill_buffer()?;
        }
        Ok(())
    }

    fn can_stream_directly(&self) -> bool {
        self.spill_runs.is_empty()
            && self.strictly_ascending
            && self.keys.first().is_some_and(|(first, _)| {
                self.last_streamed_key
                    .as_ref()
                    .is_none_or(|prev| first > prev)
            })
    }

    fn demote_streamed_to_spills(&mut self) -> Result<()> {
        if let Some(w) = self.streamed_writer.take() {
            self.streamed_runs.push(w.finish_unsynced()?);
        }
        if !self.streamed_runs.is_empty() {
            self.spill_runs.append(&mut self.streamed_runs);
        }
        // `streamed_files` were already registered in `self.spill_files`, so cleanup and
        // compaction ownership transfers seamlessly without duplicates.
        self.streamed_files.clear();
        self.last_streamed_key = None;
        Ok(())
    }

    fn stream_keys_directly(&mut self) -> Result<()> {
        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        self.check_cancel()?;
        let cancel = self.cancel;
        let mut entry_buf = Vec::new();
        let mut last_key: Option<rizzdb_core::Key> = None;
        for (idx, (key, owner)) in self.keys.drain(..).enumerate() {
            if idx & 0x3ff == 0
                && let Some(check) = cancel
            {
                check()?;
            }
            if self.streamed_writer.is_none() {
                let id = LsmAuthority::allocate(self.manifest)?;
                self.spill_files.push(id);
                self.streamed_files.push(id);
                self.streamed_writer = Some(rizzdb_lsm::RunWriter::new(
                    self.vfs,
                    id,
                    pk_tree,
                    self.table_id,
                    self.slot_count,
                    self.keys_opts.clone(),
                )?);
            }
            let w = self.streamed_writer.as_mut().expect("created above");
            entry_buf.clear();
            entry_buf.extend_from_slice(key.as_bytes());
            entry_buf.extend_from_slice(&owner.to_be_bytes());
            w.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
            if w.bytes() >= self.target_run_bytes {
                self.streamed_runs
                    .push(self.streamed_writer.take().expect("open").finish()?);
            }
            last_key = Some(key);
        }
        if let Some(k) = last_key {
            self.last_streamed_key = Some(k);
        }
        self.keys.shrink_to(0);
        self.keys_bytes = 0;
        self.strictly_ascending = true;
        Ok(())
    }

    fn spill_buffer(&mut self) -> Result<()> {
        if self.keys.is_empty() {
            return Ok(());
        }
        if self.can_stream_directly() {
            return self.stream_keys_directly();
        }
        self.demote_streamed_to_spills()?;

        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        self.check_cancel()?;
        if !self.strictly_ascending {
            self.keys.sort_unstable();
            if self.keys.windows(2).any(|w| w[0].0 == w[1].0) {
                return Err(Error::DuplicateKey {
                    table: self.table_id,
                });
            }
        }
        let id = LsmAuthority::allocate(self.manifest)?;
        self.spill_files.push(id);
        let mut writer = rizzdb_lsm::RunWriter::new(
            self.vfs,
            id,
            pk_tree,
            self.table_id,
            self.slot_count,
            self.keys_opts.clone(),
        )?;
        let cancel = self.cancel;
        let mut entry_buf = Vec::new();
        for (idx, (key, owner)) in self.keys.drain(..).enumerate() {
            if idx & 0x3ff == 0
                && let Some(check) = cancel
            {
                check()?;
            }
            entry_buf.clear();
            entry_buf.extend_from_slice(key.as_bytes());
            entry_buf.extend_from_slice(&owner.to_be_bytes());
            writer.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
        }
        let run_ref = writer.finish_unsynced()?;
        self.keys.shrink_to(0);
        self.keys_bytes = 0;
        self.strictly_ascending = true;
        self.spill_runs.push(run_ref);

        let fanin = self.adaptive_fanin();
        if self.spill_runs.len() >= fanin {
            self.compact_spill_runs()?;
        }
        Ok(())
    }

    fn compact_spill_runs(&mut self) -> Result<()> {
        let fanin = self.adaptive_fanin();
        while self.spill_runs.len() >= fanin {
            let count = fanin.min(self.spill_runs.len());
            let inputs: Vec<_> = self.spill_runs.drain(..count).collect();
            let old_ids: Vec<FileId> = inputs.iter().map(|r| r.file.id).collect();
            let mut out_ids = Vec::new();
            let merged_res = self.merge_runs(&inputs, None, &mut out_ids);
            // Register any newly written output files before propagating an error so Drop always
            // retires them instead of leaking orphaned `.run` files on DuplicateKey or cancellation.
            self.spill_files.extend(out_ids);
            let merged = merged_res?;
            // Immediately retire superseded intermediate spill files to keep disk usage bounded.
            self.spill_files.retain(|id| !old_ids.contains(id));
            self.retire_queue.retire_all(
                old_ids
                    .into_iter()
                    .map(|id| (id, rizzdb_log::files::FileKind::Run)),
            );
            self.spill_runs.extend(merged);
        }
        Ok(())
    }

    fn merge_runs(
        &self,
        inputs: &[rizzdb_log::manifest::RunRef],
        split_target: Option<u64>,
        out_files: &mut Vec<FileId>,
    ) -> Result<Vec<rizzdb_log::manifest::RunRef>> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        let sync_out = split_target.is_some();
        let mut cursors = Vec::with_capacity(inputs.len());
        let mut heap: BinaryHeap<Reverse<SpillMergeItem>> = BinaryHeap::with_capacity(inputs.len());
        for (run_idx, r) in inputs.iter().enumerate() {
            self.check_cancel()?;
            let handle = std::sync::Arc::new(rizzdb_lsm::RunHandle::open(
                self.vfs,
                r,
                pk_tree,
                self.table_id,
            )?);
            let cursor = rizzdb_lsm::RunCursor::seek_isolated(handle, rizzdb_lsm::Seek::First)?;
            if let Some(entry) = cursor.entry() {
                let owner = match entry.value() {
                    Some(rizzdb_lsm::RunValue::Owner(o)) => *o,
                    other => {
                        return Err(Error::StorageCorrupted {
                            file: format!("table-{}-spill", self.table_id.get()),
                            offset: 0,
                            reason: format!("unexpected key spill value: {other:?}"),
                        });
                    }
                };
                heap.push(Reverse(SpillMergeItem {
                    key: entry.key.to_vec(),
                    owner,
                    run_idx,
                }));
            }
            cursors.push(cursor);
        }

        let mut out_runs = Vec::new();
        let mut writer: Option<rizzdb_lsm::RunWriter> = None;
        let mut prev_prefix: Option<Vec<u8>> = None;
        let mut emitted = 0u64;

        while let Some(Reverse(item)) = heap.pop() {
            if emitted & 0x3ff == 0 {
                self.check_cancel()?;
            }
            emitted += 1;
            let prefix = &item.key[..item.key.len().saturating_sub(8)];
            if prev_prefix.as_deref() == Some(prefix) {
                return Err(Error::DuplicateKey {
                    table: self.table_id,
                });
            }
            if writer.is_none() {
                let id = LsmAuthority::allocate(self.manifest)?;
                out_files.push(id);
                writer = Some(rizzdb_lsm::RunWriter::new(
                    self.vfs,
                    id,
                    pk_tree,
                    self.table_id,
                    self.slot_count,
                    self.keys_opts.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            w.push(&item.key, self.load_ts, Some(&item.owner.to_le_bytes()))?;
            if let Some(limit) = split_target
                && w.bytes() >= limit
            {
                let finished = writer.take().expect("open");
                out_runs.push(if sync_out {
                    finished.finish()?
                } else {
                    finished.finish_unsynced()?
                });
            }
            let mut p = item.key;
            p.truncate(p.len().saturating_sub(8));
            prev_prefix = Some(p);

            let cursor = &mut cursors[item.run_idx];
            cursor.advance()?;
            if let Some(entry) = cursor.entry() {
                let owner = match entry.value() {
                    Some(rizzdb_lsm::RunValue::Owner(o)) => *o,
                    other => {
                        return Err(Error::StorageCorrupted {
                            file: format!("table-{}-spill", self.table_id.get()),
                            offset: 0,
                            reason: format!("unexpected key spill value: {other:?}"),
                        });
                    }
                };
                heap.push(Reverse(SpillMergeItem {
                    key: entry.key.to_vec(),
                    owner,
                    run_idx: item.run_idx,
                }));
            }
        }
        if let Some(w) = writer {
            out_runs.push(if sync_out {
                w.finish()?
            } else {
                w.finish_unsynced()?
            });
        }
        Ok(out_runs)
    }

    fn finish(
        mut self,
        final_files: &mut Vec<FileId>,
    ) -> Result<Vec<rizzdb_log::manifest::RunRef>> {
        let Some(pk_tree) = self.pk_tree else {
            return Ok(Vec::new());
        };
        if self.spill_runs.is_empty()
            && (!self.streamed_runs.is_empty() || self.streamed_writer.is_some())
        {
            if self.keys.is_empty() || self.can_stream_directly() {
                if !self.keys.is_empty() {
                    self.stream_keys_directly()?;
                }
                if let Some(w) = self.streamed_writer.take() {
                    self.streamed_runs.push(w.finish()?);
                }
                let streamed_ids = std::mem::take(&mut self.streamed_files);
                self.spill_files.retain(|id| !streamed_ids.contains(id));
                final_files.extend(streamed_ids);
                return Ok(self.streamed_runs);
            }
            self.demote_streamed_to_spills()?;
        }

        if self.spill_runs.is_empty() {
            self.check_cancel()?;
            if !self.strictly_ascending {
                self.keys.sort_unstable();
                if self.keys.windows(2).any(|w| w[0].0 == w[1].0) {
                    return Err(Error::DuplicateKey {
                        table: self.table_id,
                    });
                }
            }
            let cancel = self.cancel;
            let mut key_runs = Vec::new();
            let mut key_writer: Option<rizzdb_lsm::RunWriter> = None;
            let mut entry_buf = Vec::new();
            for (idx, (key, owner)) in self.keys.into_iter().enumerate() {
                if idx & 0xfff == 0
                    && let Some(check) = cancel
                {
                    check()?;
                }
                if key_writer.is_none() {
                    let id = LsmAuthority::allocate(self.manifest)?;
                    final_files.push(id);
                    key_writer = Some(rizzdb_lsm::RunWriter::new(
                        self.vfs,
                        id,
                        pk_tree,
                        self.table_id,
                        self.slot_count,
                        self.keys_opts.clone(),
                    )?);
                }
                let w = key_writer.as_mut().expect("created above");
                entry_buf.clear();
                entry_buf.extend_from_slice(key.as_bytes());
                entry_buf.extend_from_slice(&owner.to_be_bytes());
                w.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
                if w.bytes() >= self.target_run_bytes {
                    key_runs.push(key_writer.take().expect("open").finish()?);
                }
            }
            if let Some(w) = key_writer {
                key_runs.push(w.finish()?);
            }
            return Ok(key_runs);
        }

        if !self.keys.is_empty() {
            self.spill_buffer()?;
        }
        self.compact_spill_runs()?;
        let inputs = std::mem::take(&mut self.spill_runs);
        self.merge_runs(&inputs, Some(self.target_run_bytes), final_files)
    }
}

/// Narrow worker-pool hook used by [`LsmAuthority::bulk_load_write`] to encode columnar row
/// groups on background threads without depending on `rizzdb-txn`'s executor.
pub trait BulkEncoderPool {
    /// Background workers available to run in parallel with the caller (`0` = inline).
    fn concurrent_workers(&self) -> usize;

    /// Schedules a single-shot encoding closure for `table`.
    fn spawn_once(&self, table: rizzdb_core::TableId, task: Box<dyn FnOnce() + Send>);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TryRecv {
    Empty,
    Closed,
}

enum OneShotSlot<T> {
    Empty,
    Full(T),
    Closed,
}

struct OneShot<T> {
    // lock: leaf (one-shot result slot)
    slot: rizzdb_sync::sync::EngineMutex<OneShotSlot<T>>,
    filled: rizzdb_sync::sync::EngineCondvar,
}

struct OneShotSender<T>(std::sync::Arc<OneShot<T>>);
struct OneShotReceiver<T>(std::sync::Arc<OneShot<T>>);

fn one_shot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = std::sync::Arc::new(OneShot {
        slot: rizzdb_sync::sync::EngineMutex::new(OneShotSlot::Empty),
        filled: rizzdb_sync::sync::EngineCondvar::new(),
    });
    (
        OneShotSender(std::sync::Arc::clone(&shared)),
        OneShotReceiver(shared),
    )
}

impl<T> OneShotSender<T> {
    fn send(&self, value: T) {
        *rizzdb_sync::sync::engine_lock(&self.0.slot) = OneShotSlot::Full(value);
        self.0.filled.notify_all();
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        if matches!(*slot, OneShotSlot::Empty) {
            *slot = OneShotSlot::Closed;
            drop(slot);
            self.0.filled.notify_all();
        }
    }
}

impl<T> OneShotReceiver<T> {
    fn recv(&self) -> Option<T> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        loop {
            match std::mem::replace(&mut *slot, OneShotSlot::Closed) {
                OneShotSlot::Full(value) => return Some(value),
                OneShotSlot::Closed => return None,
                OneShotSlot::Empty => {
                    *slot = OneShotSlot::Empty;
                    slot = self
                        .0
                        .filled
                        .wait(slot)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }

    fn try_recv(&self) -> std::result::Result<T, TryRecv> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        match std::mem::replace(&mut *slot, OneShotSlot::Closed) {
            OneShotSlot::Full(value) => Ok(value),
            OneShotSlot::Closed => Err(TryRecv::Closed),
            OneShotSlot::Empty => {
                *slot = OneShotSlot::Empty;
                Err(TryRecv::Empty)
            }
        }
    }
}
