//! Flushing a frozen memtable into runs (Phase 13b spec, "Flush", step 3): the stepped run
//! writer with the **memtable drop rule**. Pure: memtable roots in, run files out; the
//! authority (item 5) owns the in-progress state (`flush_state`), the install and the retire of
//! failed outputs.
//!
//! **Memtable drop rule** at `H = min(version_horizon, freeze_ts)`: for each key, keep every
//! entry with `ts > H` and the newest entry with `ts ≤ H`; drop older ones. Tombstones are kept
//! (older entries of the key may be in runs). Every snapshot that can still read is at or above
//! the version horizon (it is published only after every older pin was excluded), and it sees
//! for each key the newest entry at or below its timestamp, which is kept (Invariant 6).
//!
//! **Steps** are bounded by one block: at most [`MAX_BLOCK_ENTRIES`] entries read and at most
//! one output block written (a run's last block and its meta region count as that block).

use crate::memtable::DeltaRoot;
use rizzdb_core::{Error, Result, TableId, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;

use crate::iter::{Mem, MemCursor};
use crate::keylog::KeyLogRoot;
use crate::run::{MAX_BLOCK_ENTRIES, RunOptions, RunWriter, Tree};

/// Work of one step of a flush or a compaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepWork {
    /// Input entries read (dropped ones included).
    pub entries_read: usize,
    /// Output blocks written (a run's last block with its meta region counts as one).
    pub blocks_written: usize,
}

/// Counters of a finished flush or compaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteStats {
    /// Input entries read.
    pub entries_read: u64,
    /// Entries written to the outputs.
    pub entries_written: u64,
    /// Entries dropped by the drop rule.
    pub entries_dropped: u64,
    /// Tombstones dropped (compactions at the base level only).
    pub tombstones_dropped: u64,
    /// Bytes of the output files.
    pub bytes_written: u64,
    /// Steps taken.
    pub steps: u64,
    /// Phase 16: puts whose dropped slots a compaction wrote as `Null`.
    pub values_nulled: u64,
}

/// The error a step returns after an earlier step failed.
pub(crate) fn failed_earlier(what: &str) -> Error {
    Error::Io {
        op: "append",
        file: what.to_owned(),
        message: "an earlier step failed; the outputs must be retired".to_owned(),
    }
}

/// One tree of a flush.
struct TreeFlush {
    tree: Tree,
    cursor: MemCursor,
    writer: Option<RunWriter>,
    output: Option<RunRef>,
    /// The key of the last entry read, and whether one of its entries `≤ H` was kept.
    key: Option<Box<[u8]>>,
    kept_at_or_below: bool,
}

/// What a finished flush wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlushOutput {
    /// One run per tree with entries, in the memtable's tree order (a tree whose memtable was
    /// empty, or held only dropped entries, has none).
    pub runs: Vec<(Tree, RunRef)>,
    /// Counters.
    pub stats: WriteStats,
}

impl FlushOutput {
    /// The run of `tree`, if the flush wrote one.
    pub fn run(&self, tree: Tree) -> Option<&RunRef> {
        self.runs.iter().find(|(t, _)| *t == tree).map(|(_, r)| r)
    }
}

/// The stepped flush of one frozen memtable (every tree, rows first) into at most one run per
/// tree. Every file it creates is listed by [`FlushJob::files`] (retired by the caller
/// if the flush fails or is abandoned). After a step's error the job is failed: further steps
/// return an error.
pub struct FlushJob {
    table: TableId,
    schema_columns: u32,
    options: RunOptions,
    horizon: Timestamp,
    trees: Vec<TreeFlush>,
    current: usize,
    files: Vec<FileId>,
    synced: bool,
    failed: bool,
    stats: WriteStats,
}

impl std::fmt::Debug for FlushJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushJob")
            .field("table", &self.table)
            .field("horizon", &self.horizon)
            .field("current", &self.current)
            .field("files", &self.files)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl FlushJob {
    /// A flush of the memtable `(rows, keys)` frozen at `freeze_ts`, dropping at `H =
    /// min(version_horizon, freeze_ts)`. `schema_columns` is recorded in the runs (ADR-0020);
    /// `options.origin` says whether this is a flush or a replay spill.
    pub fn new(
        table: TableId,
        schema_columns: u32,
        rows: &DeltaRoot,
        keys: &KeyLogRoot,
        freeze_ts: Timestamp,
        version_horizon: Timestamp,
        options: RunOptions,
    ) -> Self {
        Self::of_trees(
            table,
            schema_columns,
            rows,
            &[(Tree::Keys, keys)],
            freeze_ts,
            version_horizon,
            options,
        )
    }

    /// A flush of the memtable of the row tree `rows` and the key-form trees `logs` (in the
    /// table's tree order), as [`FlushJob::new`].
    pub fn of_trees(
        table: TableId,
        schema_columns: u32,
        rows: &DeltaRoot,
        logs: &[(Tree, &KeyLogRoot)],
        freeze_ts: Timestamp,
        version_horizon: Timestamp,
        options: RunOptions,
    ) -> Self {
        let tree = |tree: Tree, mem: Mem<'_>| TreeFlush {
            tree,
            cursor: mem.cursor(std::ops::Bound::Unbounded),
            writer: None,
            output: None,
            key: None,
            kept_at_or_below: false,
        };
        Self {
            table,
            schema_columns,
            options,
            horizon: version_horizon.min(freeze_ts),
            trees: std::iter::once(tree(Tree::Rows, Mem::Rows(rows)))
                .chain(logs.iter().map(|(t, log)| tree(*t, Mem::Keys(log))))
                .collect(),
            current: 0,
            files: Vec::new(),
            synced: false,
            failed: false,
            stats: WriteStats::default(),
        }
    }

    /// The drop rule's horizon `H`.
    pub fn horizon(&self) -> Timestamp {
        self.horizon
    }

    /// Every file the flush created so far (finished or not).
    pub fn files(&self) -> &[FileId] {
        &self.files
    }

    /// Whether every run is written and synced and the directory synced.
    pub fn is_done(&self) -> bool {
        self.synced
    }

    /// One step: at most [`MAX_BLOCK_ENTRIES`] entries read and at most one block written (or
    /// the final directory sync). `allocate` gives the ids of new runs
    /// (`ComponentFiles::allocate`). A step on a done job does nothing.
    ///
    /// # Errors
    ///
    /// `Io` from the `Vfs` or `allocate`; the job is failed afterwards.
    pub fn step(
        &mut self,
        vfs: &dyn Vfs,
        allocate: &mut dyn FnMut() -> Result<FileId>,
    ) -> Result<StepWork> {
        if self.failed {
            return Err(failed_earlier("flush"));
        }
        let r = self.step_inner(vfs, allocate);
        if r.is_err() {
            self.failed = true;
        }
        if let Ok(w) = &r {
            self.stats.steps += 1;
            self.stats.entries_read += w.entries_read as u64;
        }
        r
    }

    fn step_inner(
        &mut self,
        vfs: &dyn Vfs,
        allocate: &mut dyn FnMut() -> Result<FileId>,
    ) -> Result<StepWork> {
        let mut work = StepWork::default();
        if self.synced {
            return Ok(work);
        }
        while self.current < self.trees.len() {
            let h = self.horizon;
            let t = &mut self.trees[self.current];
            let Some(e) = t.cursor.entry() else {
                self.current += 1;
                if let Some(w) = t.writer.take() {
                    let run = w.finish()?;
                    self.stats.bytes_written += run.file.len;
                    t.output = Some(run);
                    work.blocks_written += 1;
                    return Ok(work);
                }
                continue;
            };
            if work.entries_read == MAX_BLOCK_ENTRIES {
                return Ok(work);
            }
            work.entries_read += 1;
            let new_key = t.key.as_deref() != Some(e.key);
            if new_key {
                t.key = Some(e.key.into());
                t.kept_at_or_below = false;
            }
            let keep = if e.ts > h {
                true
            } else if t.kept_at_or_below {
                false
            } else {
                t.kept_at_or_below = true;
                true
            };
            if keep {
                if t.writer.is_none() {
                    let id = allocate()?;
                    self.files.push(id);
                    t.writer = Some(RunWriter::new(
                        vfs,
                        id,
                        t.tree,
                        self.table,
                        self.schema_columns,
                        self.options.clone(),
                    )?);
                }
                let w = t.writer.as_mut().expect("created above");
                let before = w.blocks_written();
                w.push_value(e.key, e.ts, e.value())?;
                self.stats.entries_written += 1;
                let wrote = w.blocks_written() > before;
                t.cursor.advance();
                if wrote {
                    work.blocks_written += 1;
                    return Ok(work);
                }
            } else {
                self.stats.entries_dropped += 1;
                t.cursor.advance();
            }
        }
        if !self.files.is_empty() {
            vfs.sync_dir()?;
        }
        self.synced = true;
        Ok(work)
    }

    /// The runs written.
    ///
    /// # Panics
    ///
    /// Panics if the flush is not done.
    pub fn finish(self) -> FlushOutput {
        assert!(self.is_done(), "finish a done flush");
        FlushOutput {
            runs: self
                .trees
                .into_iter()
                .filter_map(|t| Some((t.tree, t.output?)))
                .collect(),
            stats: self.stats,
        }
    }
}
