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
    CheckpointTicket, ComponentEdit, ComponentFiles, ManifestMutex, TableComponent, lock_manifest,
};
use crate::table::DurableComponent;
use rizzdb_sync::locks::{LockClass, LockStats, WORK_BOUND, rank};
use rizzdb_sync::sync::{AtomicBool, AtomicU64, Mutex, Ordering};

use super::{
    FlushState, Frozen, Handle, LsmAuthority, LsmConfig, LsmEnv, LsmRoot, MemRoot, MemWriter,
    Publisher, RETAINED_CAP, RetainedLog, SchemaSnapshot, Uninstalled, block_format,
};

/// Durability state, changed only under the manifest mutex (`component`, `uninstalled`) or by
/// the capture (`capture`, commit section). A rank-7 mutex held O(1) or O(uninstalled).
#[derive(Debug, Default)]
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
            schema: rizzdb_sync::locks::RankedEngineMutex::new(schema),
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
            durability: rizzdb_sync::locks::RankedEngineMutex::new(Durability {
                component,
                ..Durability::default()
            }),
            flush: rizzdb_sync::locks::RankedEngineMutex::new(FlushState::new(retire)),
            compaction: rizzdb_sync::locks::RankedEngineMutex::default(),
            next_token: AtomicU64::new(1),
            replay_wal: AtomicU64::new(0),
            storage: AtomicBool::new(false),
            flushes: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            spills_skipped: AtomicU64::new(0),
            #[cfg(feature = "testing")]
            install_hook: rizzdb_sync::locks::RankedEngineMutex::new(None),
            #[cfg(feature = "testing")]
            flush_hook: rizzdb_sync::locks::RankedEngineMutex::new(None),
            corrupt: rizzdb_sync::locks::RankedEngineMutex::default(),
            index_states: rizzdb_sync::locks::RankedEngineMutex::new(index_states),
            complete: rizzdb_sync::locks::RankedEngineMutex::default(),
            any_corrupt: AtomicBool::new(false),
            flush_marks: rizzdb_sync::locks::RankedEngineMutex::default(),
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
            a.index_states
                .lock()
                .insert(pk, rizzdb_log::manifest::IndexTreeState::Backfilled);
            a.complete.lock().insert(pk, Timestamp::ZERO);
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

    pub(super) fn allocate(manifest: &ManifestMutex) -> Result<FileId> {
        let mut m = lock_manifest(manifest);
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
        manifest: &ManifestMutex,
        f: &Frozen,
        mut out: FlushOutput,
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
        let files: Vec<FileId> = out
            .files
            .iter()
            .copied()
            .filter(|f| gone.iter().all(|(_, r)| r.file.id != *f))
            .collect();
        let files = &files[..];
        // docs/internals/storage-and-wal.md: the trees this flush writes a run into are not idle from here on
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
        let mut m = lock_manifest(manifest);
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
        // `m` (MANIFEST) serializes all mutations to `durability.{component, uninstalled}`, so
        // `durability` stays a strict leaf lock and is never held across `index_list` or `load`.
        let durable_install = {
            let d = self.durability.lock();
            d.component.is_some()
                && self.storage.load(Ordering::Acquire)
                && self.durable(&f.schema)
                && !f.spill_only
        };
        if durable_install {
            // Step 4: name the uninstalled runs (oldest first), then this flush's outputs.
            let indexes = self.index_list();
            let listed = |t: &Tree| match t {
                Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                Tree::Rows => true,
            };
            let (runs, uninstalled_run_ids) = {
                let d = self.durability.lock();
                let runs = d
                    .uninstalled
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .chain(&out.runs)
                    .filter(|(t, _)| listed(t))
                    .map(|(t, r)| (t.kind(), r.clone()))
                    .collect();
                let uninstalled_run_ids: FxSet<FileId> = d
                    .uninstalled
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .filter(|(t, _)| listed(t))
                    .map(|(_, r)| r.file.id)
                    .collect();
                (runs, uninstalled_run_ids)
            };
            let mut needed_blob_ids: FxSet<FileId> = FxSet::new();
            for h in &handles {
                if listed(&h.tree()) {
                    for &bid in h.blob_ids() {
                        needed_blob_ids.insert(FileId(bid));
                    }
                }
            }
            if !uninstalled_run_ids.is_empty() {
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
            let uninstalled = {
                let mut d = self.durability.lock();
                d.uninstalled.push(Uninstalled {
                    freeze_ts: f.freeze_ts,
                    runs: out.runs.clone(),
                });
                d.uninstalled.len()
            };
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
                let attached = self.index_states.lock();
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
        let uninstalled: Vec<Uninstalled> = self
            .durability
            .lock()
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
            let hook = self.install_hook.lock().clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        {
            let mut d = self.durability.lock();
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
        self.durability
            .lock()
            .component
            .clone()
            .map(TableComponent::Lsm)
    }

    fn needs_write(&self) -> bool {
        self.durability.lock().component.is_none()
    }

    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        // Work item 9: the active memtable is frozen only if the table has no entry yet (its
        // creating `Replace` must cover everything up to `C`), before the storage starts
        // (recovery's re-persist names the replayed tail), if uninstalled runs exist (their
        // naming edit raises `replay_from` to `C`), or if it holds back at least half of
        // `checkpoint_wal_bytes` of WAL. Otherwise it stays active and the ticket keeps the
        // WAL: `replay_from` is not raised past it.
        let needs_write = self.durability.lock().component.is_none();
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
        self.durability.lock().capture = Some(Capture {
            token,
            ts,
            live,
            wal,
        });
        // Uninstalled runs are read from the published root (review of 13b item 1, finding 1).
        let root = self.load();
        // An attached index tree the entry does not list yet must be named (an index
        // created at or below `C` is listed by every entry with `replay_from ≥ C`).
        let indexes = self.index_list();
        let unlisted = {
            let d = self.durability.lock();
            d.component
                .as_ref()
                .is_some_and(|e| e.index_states() != indexes)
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
        let mut state = self.flush.lock();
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
        let _m = lock_manifest(manifest);
        // The attached index trees, read under the manifest
        // mutex. An index attached at or below `C` was attached before the capture; one
        // attached later may be listed too (its tree is empty at `C`).
        let indexes = self.index_list();
        let d = self.durability.lock();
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
                let capture = self.durability.lock().capture;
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

mod bulk_load;
mod bulk_sorter;

pub use bulk_load::BulkLoadRuns;
pub use bulk_sorter::BulkEncoderPool;
