//! Flushing a frozen memtable into runs: the stepped run writer with the **memtable drop rule**.
//! Pure: memtable roots in, run files out; the authority owns the in-progress state
//! (`flush_state`), the install and the retire of failed outputs.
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
    /// Puts whose dropped slots a compaction wrote as `Null`.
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
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct FlushOutput {
    /// One run per tree with entries, in the memtable's tree order (a tree whose memtable was
    /// empty, or held only dropped entries, has none).
    pub runs: Vec<(Tree, RunRef)>,
    /// Every file allocated during this flush.
    pub files: Box<[FileId]>,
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
#[must_use = "FlushJob must be finished or its allocated files retired via take_files/disarm"]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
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
    bomb: rizzdb_core::DropBomb,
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
    /// A flush of the memtable of the row tree `rows` and the key-form trees `logs` (in the
    /// table's tree order) frozen at `freeze_ts`, dropping at `H = min(version_horizon, freeze_ts)`.
    /// `schema_columns` is recorded in the runs (ADR-0020); `options.origin` says whether this is
    /// a flush or a replay spill.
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
            bomb: rizzdb_core::DropBomb::disarmed("FlushJob"),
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

    /// Takes ownership of every allocated file id for retirement and disarms the debug drop-bomb.
    pub fn take_files(&mut self) -> Vec<FileId> {
        self.bomb.disarm();
        std::mem::take(&mut self.files)
    }

    /// Explicitly disarms the debug drop-bomb after the caller has handled or retired all files.
    pub fn disarm(&mut self) {
        self.bomb.disarm();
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
            let (keep, next_kept) =
                rizzdb_wire::mvcc::should_keep_version(e.ts.get(), h.get(), t.kept_at_or_below);
            t.kept_at_or_below = next_kept;
            if keep {
                if t.writer.is_none() {
                    let id = allocate()?;
                    self.files.push(id);
                    self.bomb.arm();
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
    pub fn finish(mut self) -> FlushOutput {
        assert!(self.is_done(), "finish a done flush");
        self.bomb.disarm();
        FlushOutput {
            runs: self
                .trees
                .into_iter()
                .filter_map(|t| Some((t.tree, t.output?)))
                .collect(),
            files: self.files.into_boxed_slice(),
            stats: self.stats,
        }
    }
}

#[cfg(test)]
mod drop_bomb_tests {
    use super::*;
    use crate::memtable::{DeltaWriter, MemSchema};
    use rizzdb_core::{DataType, RowId, Value};
    use rizzdb_log::SimVfs;
    use std::sync::Arc;

    fn sample_job() -> FlushJob {
        let schema = Arc::new(MemSchema::new(&[DataType::Int64]));
        let mut writer = DeltaWriter::new(schema, 1, 16, 16);
        writer.append(RowId::new(1), Timestamp::new(1), Some(&[Value::Int64(42)]));
        let root = writer.root();
        FlushJob::of_trees(
            TableId::new(1),
            1,
            &root,
            &[],
            Timestamp::new(1),
            Timestamp::new(0),
            RunOptions::default(),
        )
    }

    #[test]
    #[should_panic(expected = "obligation guard `FlushJob` dropped while armed")]
    fn armed_flush_job_panics_when_dropped_without_finish_or_retire() {
        let vfs = SimVfs::new(1);
        let mut job = sample_job();
        let mut next_id = 1u64;
        job.step(&vfs, &mut || {
            let id = FileId(next_id);
            next_id += 1;
            Ok(id)
        })
        .expect("allocate run file");
        assert!(!job.files().is_empty());
        // Dropping `job` here without `finish()` or `take_files()` must trigger the drop-bomb.
    }

    #[test]
    fn flush_job_take_files_disarms_drop_bomb() {
        let vfs = SimVfs::new(1);
        let mut job = sample_job();
        let mut next_id = 1u64;
        job.step(&vfs, &mut || {
            let id = FileId(next_id);
            next_id += 1;
            Ok(id)
        })
        .expect("allocate run file");
        let files = job.take_files();
        assert_eq!(files.len(), 1);
        drop(job);
    }
}
