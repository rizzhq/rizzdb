//! The single writer of one index under the commit section: apply, replay,
//! settle, the loaded writer of recovery and the `SyncWriter` impl.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;

use rizzdb_core::{ColumnId, Error, Result, Row, RowId, TableId, Timestamp, Value};
use rizzdb_log::files::{FileKind, FileRef, corrupted};
use rizzdb_log::{CommitRecord, MutationOp, Record, RowMutation, Vfs};

use crate::file::{IndexFileExpect, IndexFileHeader, read_index_file_inner};
use crate::pbitmap::PBitmap;
use crate::pmap::PMap;
use crate::rep::{Lifecycle, RepControl, RepId, Root};
use crate::sync_rep::{Retired, SyncWriter, injection_point};
use rizzdb_base::locks::LockStats;
use rizzdb_base::sync::Arc;

use crate::codes::{LatestValues, ValueCodes};
use crate::root::{IndexRoot, insert_bit, position_mut, remove_bit};
use crate::shared::{IndexShared, IndexStats};

use crate::source::{BatchChunks, RowChunks, RowSource};

mod prune;

pub use prune::{
    InstallOutcome, Installed, PRUNE_INSTALL_CONTAINERS, PRUNE_TRIGGER_MIN, PruneCursor,
    install_step, select_batch,
};

/// Adds `n` to an index statistics counter (relaxed).
pub fn bump(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// A put's row (`None` for a delete or a patch).
pub fn put_row(m: &RowMutation) -> Option<&Row> {
    match &m.op {
        MutationOp::Put(row) => Some(row),
        MutationOp::Delete | MutationOp::Patch { .. } => None,
    }
}

/// The after-image a mutation gives its row: a put's row, else `image` (a patch's resolved
/// image; `None` for a delete). The writer reads only the mutation and this row.
fn after_image<'a>(m: &'a rizzdb_log::RowMutation, image: Option<&'a Row>) -> Option<&'a Row> {
    put_row(m).or(image)
}

/// The single writer of one index (commit section once attached; private during the
/// handover). Per ADR-0033 decision 2, one writer serves every position, with one
/// [`PositionState`] per position and the one root.
pub struct IndexWriter {
    shared: Arc<IndexShared>,
    stats: std::sync::Arc<IndexStats>,
    /// The table.
    table: TableId,
    /// The next root; `Arc::new(Root::Live(root.clone()))` publishes it (O(1)).
    root: IndexRoot,
    /// Per position, in the definition's order.
    positions: Vec<PositionState>,
    /// **Test only:** panics in a prune install after its first bit removal
    /// ([`IndexWriter::set_install_panic`]).
    #[cfg(feature = "testing")]
    install_panic: bool,
}

/// One position's writer state, beside the position's part of the root.
pub struct PositionState {
    /// The position's column slot.
    column: usize,
    /// The position's value codes.
    codes: ValueCodes,
    /// Per row, the code of its latest value.
    latest: LatestValues,
    /// D with the last commit that touched each row.
    dirty_since: BTreeMap<u64, Timestamp>,
    /// Per dirty row, the codes it may have bits for: its value when it became dirty plus every
    /// value put since (bits of a clean row are exactly its latest value).
    dirty_values: BTreeMap<u64, BTreeSet<u32>>,
    /// Bits set in `root.position(0).bitmaps`, maintained by every bit change ([`IndexWriter::set_bit`],
    /// [`IndexWriter::clear_bit`]).
    bits: u64,
    /// The bits the row rules require: per row of D its dirty codes, per other row one if it
    /// has a known latest value; maintained per touched row ([`IndexWriter::touched`]). Debug
    /// builds assert `bits == expected_bits` after every touched row: the global form of the
    /// row rules, cheap for any number of values.
    expected_bits: u64,
}

/// **Test support**: read accessors of a position's writer state.
#[cfg(feature = "testing")]
impl PositionState {
    /// The position's value codes.
    pub fn codes(&self) -> &ValueCodes {
        &self.codes
    }

    /// Per row, the code of its latest value.
    pub fn latest(&self) -> &LatestValues {
        &self.latest
    }

    /// D with the last commit that touched each row.
    pub fn dirty_since(&self) -> &BTreeMap<u64, Timestamp> {
        &self.dirty_since
    }

    /// Per dirty row, the codes it may have bits for.
    pub fn dirty_values(&self) -> &BTreeMap<u64, BTreeSet<u32>> {
        &self.dirty_values
    }

    /// Bits set in the position's bitmaps.
    pub fn bits(&self) -> u64 {
        self.bits
    }

    /// The bits the row rules require.
    pub fn expected_bits(&self) -> u64 {
        self.expected_bits
    }
}

impl IndexWriter {
    fn new(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        table: TableId,
        limit: u32,
        lower: Timestamp,
    ) -> Self {
        debug_assert!(
            !shared.def.is_ordered(),
            "a bitmap index (`bitmap_positions` is empty for an ordered one)"
        );
        let positions: Vec<PositionState> = shared
            .def
            .bitmap_positions()
            .iter()
            .map(|position| PositionState {
                column: position.column.index(),
                codes: ValueCodes::new(limit),
                latest: LatestValues::default(),
                dirty_since: BTreeMap::new(),
                dirty_values: BTreeMap::new(),
                bits: 0,
                expected_bits: 0,
            })
            .collect();
        Self {
            shared,
            stats,
            table,
            root: IndexRoot::empty_inner(positions.len(), lower),
            positions,
            #[cfg(feature = "testing")]
            install_panic: false,
        }
    }

    /// The handover build of an index at `tb`: every row of `rows` at `tb`, read in chunks of
    /// `work_batch` rows, each loaded once for every position (`Self::load`: an exact bit, not
    /// dirty); D empty. Counts the rows read and the build.
    ///
    /// Builds a fresh writer over `rows` at snapshot `tb`, projecting only the columns
    /// referenced by `shared.positions` (`ADR-0008`).
    ///
    /// # Errors
    ///
    /// A read error of `rows`.
    pub fn build_from<R: RowSource + ?Sized>(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        limit: u32,
        tb: Timestamp,
        table_def: &rizzdb_core::TableDef,
        rows: &R,
        work_batch: usize,
    ) -> Result<Self> {
        let table = shared.def.table;
        let mut unique_cols: Vec<rizzdb_core::ColumnId> =
            Vec::with_capacity(shared.positions.len());
        let mut pos_to_col: Vec<usize> = Vec::with_capacity(shared.positions.len());
        for pos in &shared.positions {
            if let Some(idx) = unique_cols.iter().position(|&c| c == pos.column) {
                pos_to_col.push(idx);
            } else {
                pos_to_col.push(unique_cols.len());
                unique_cols.push(pos.column);
            }
        }
        let mut writer = Self::new(shared, stats, table, limit, tb);
        // Project only the indexed columns so column-primary tables skip unindexed wide/JSON
        // columns during bitmap index builds, streaming one chunk at a time.
        let mut cursor = rows.rows_projected(tb, table_def, &unique_cols)?;
        loop {
            let chunk = cursor.next_batch(work_batch)?;
            writer.load_batch(&chunk.batch, &pos_to_col)?;
            if !chunk.more {
                break;
            }
        }
        bump(&writer.stats.builds, 1);
        Ok(writer)
    }

    fn load_batch(&mut self, batch: &rizzdb_core::Batch, pos_to_col: &[usize]) -> Result<()> {
        if batch.row_ids.is_empty() {
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        for (j, id) in batch.row_ids.iter().enumerate() {
            let seq = id.sequence;
            for (p, &col_idx) in pos_to_col.iter().enumerate() {
                let val = batch.columns[col_idx].get(j);
                let code_val = shared.code_of(p, &val);
                let before = self.row_expected(p, seq);
                let code = self.positions[p]
                    .codes
                    .try_intern(&code_val)
                    .ok_or_else(|| self.code_limit(p, "build"))?;
                self.set_bit(p, code, seq);
                self.positions[p].codes.retain(code);
                if let Some(old) = self.positions[p].latest.set(seq, Some(code)) {
                    if old != code {
                        let old_val = self.positions[p].codes.value(old).clone();
                        self.clear_bit(p, &old_val, seq);
                    }
                    self.release_code(p, old);
                }
                self.positions[p].expected_bits =
                    self.positions[p].expected_bits + self.row_expected(p, seq) - before;
            }
        }
        self.root.rows = self.positions[0].latest.rows();
        bump(&self.stats.build_rows_read, batch.row_ids.len());
        Ok(())
    }

    /// Drops one reference to `code` at position `p` and reclaims the slot if no row or bitmap
    /// still uses it.
    pub(super) fn release_code(&mut self, p: usize, code: u32) {
        if self.positions[p].codes.release_ref(code) {
            let still_in_bitmaps = self.root.positions[p]
                .bitmaps
                .contains_key(self.positions[p].codes.value(code));
            if !still_in_bitmaps {
                self.positions[p].codes.reclaim_if_unused(code);
            }
        }
    }

    /// Sets `seq`'s bit for the value of `code`, counting it; returns the containers copied.
    /// A value whose bitmap is absent is inserted as the **interned** value
    /// ([`ValueCodes::value`]), never a caller's copy: a re-added value would otherwise keep a
    /// second `Arc<str>` in the value map that `heap_bytes` does not count.
    fn set_bit(&mut self, p: usize, code: u32, seq: u64) -> u64 {
        let (copied, added) = insert_bit(
            position_mut(&mut self.root.positions, p),
            self.positions[p].codes.value(code),
            seq,
        );
        self.positions[p].bits += u64::from(added);
        copied
    }

    /// Clears `seq`'s bit for `v`, counting it; returns the containers copied.
    fn clear_bit(&mut self, p: usize, v: &Value, seq: u64) -> u64 {
        let (copied, removed) = remove_bit(position_mut(&mut self.root.positions, p), v, seq);
        self.positions[p].bits -= u64::from(removed);
        copied
    }

    /// The bits the row rules require of `seq` (see `expected_bits`).
    fn row_expected(&self, p: usize, seq: u64) -> u64 {
        match self.positions[p].dirty_values.get(&seq) {
            Some(codes) => codes.len() as u64,
            None => u64::from(self.positions[p].latest.get(seq).is_some()),
        }
    }

    /// After a change of row `seq` that required `before` bits ([`IndexWriter::row_expected`]
    /// before the change): updates `expected_bits` and runs the debug checks of the row.
    fn touched(&mut self, p: usize, seq: u64, before: u64) {
        self.positions[p].expected_bits =
            self.positions[p].expected_bits + self.row_expected(p, seq) - before;
        self.debug_check_row(p, seq);
    }

    /// The build's row `seq` (one row read for every position) at `Tb`: an exact bit per
    /// position, not dirty.
    #[cfg(feature = "testing")]
    fn load_inner(&mut self, seq: u64, row: &Row) {
        let shared = Arc::clone(&self.shared);
        for p in 0..self.positions.len() {
            let before = self.row_expected(p, seq);
            let code = self.positions[p].codes.intern(&shared.row_code(p, row));
            self.set_bit(p, code, seq);
            self.positions[p].codes.retain(code);
            if let Some(old) = self.positions[p].latest.set(seq, Some(code)) {
                if old != code {
                    let old_val = self.positions[p].codes.value(old).clone();
                    self.clear_bit(p, &old_val, seq);
                }
                self.release_code(p, old);
            }
            self.positions[p].expected_bits =
                self.positions[p].expected_bits + self.row_expected(p, seq) - before;
        }
        self.root.rows = self.positions[0].latest.rows();
    }

    /// Applies one mutation of a commit at `ts`: the row joins D with its old value's code,
    /// moves to `ts` in the dirty order, and a put sets its bit and adds the code. Returns the
    /// containers copied. `row` is the mutation's after-image (a put's row, or a patch's
    /// resolved image: `after_image`; `None` for a delete).
    ///
    /// Per ADR-0031, a mutation that keeps the row's value (`Self::unchanged`) changes nothing
    /// (not D, not the codes, not `dirty_inserts`).
    ///
    /// A patch that names none of the index's columns reads no image and changes nothing;
    /// otherwise each position is applied in turn by `Self::try_apply_position`, skipping any
    /// position whose column the patch does not name with no comparison.
    fn try_apply_mutation_inner(
        &mut self,
        ts: Timestamp,
        m: &rizzdb_log::RowMutation,
        row: Option<&Row>,
    ) -> Result<u64> {
        if let MutationOp::Patch { slots, .. } = &m.op
            && !(0..self.positions.len()).any(|p| self.patch_names(p, slots))
        {
            return Ok(0);
        }
        let mut total = 0;
        for p in 0..self.positions.len() {
            total += self.try_apply_position(p, ts, m, row)?;
        }
        Ok(total)
    }

    #[cfg(feature = "testing")]
    fn apply_mutation_inner(
        &mut self,
        ts: Timestamp,
        m: &rizzdb_log::RowMutation,
        row: Option<&Row>,
    ) -> u64 {
        self.try_apply_mutation_inner(ts, m, row)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`Self::try_apply_mutation_inner`] at position `p`: the row joins `D_p` with its old code,
    /// moves to `ts` in `D_p`'s order, and a put sets its bit and adds the code; nothing if the
    /// mutation keeps the position's code ([`Self::unchanged`]). Returns the containers
    /// copied, or `Err` if interning a new value exceeds the code limit.
    fn try_apply_position(
        &mut self,
        p: usize,
        ts: Timestamp,
        m: &rizzdb_log::RowMutation,
        row: Option<&Row>,
    ) -> Result<u64> {
        if self.unchanged(p, m, row) {
            return Ok(0);
        }
        let new_code = match row {
            Some(row) => {
                let shared = Arc::clone(&self.shared);
                Some(
                    self.positions[p]
                        .codes
                        .try_intern(&shared.row_code(p, row))
                        .ok_or_else(|| self.code_limit(p, "commit apply"))?,
                )
            }
            None => None,
        };
        let seq = m.row_id.sequence;
        let before = self.row_expected(p, seq);
        let mut containers = 0;
        if !self.positions[p].dirty_since.contains_key(&seq) {
            let mut old = BTreeSet::new();
            if let Some(old_code) = self.positions[p].latest.get(seq) {
                old.insert(old_code);
                self.positions[p].codes.retain(old_code);
            }
            self.positions[p].dirty_values.insert(seq, old);
            let before = self.root.positions[p].dirty.copies().containers;
            position_mut(&mut self.root.positions, p).dirty.insert(seq);
            containers += self.root.positions[p].dirty.copies().containers - before;
            self.shared.dirty_inserts[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(previous) = self.positions[p].dirty_since.insert(seq, ts) {
            position_mut(&mut self.root.positions, p)
                .dirty_by_ts
                .remove(&(previous, seq));
        }
        position_mut(&mut self.root.positions, p)
            .dirty_by_ts
            .insert((ts, seq), ());
        match new_code {
            Some(code) => {
                containers += self.set_bit(p, code, seq);
                if self.positions[p]
                    .dirty_values
                    .get_mut(&seq)
                    .expect("a dirty row has a value set")
                    .insert(code)
                {
                    self.positions[p].codes.retain(code);
                }
                self.positions[p].codes.retain(code);
                if let Some(old) = self.positions[p].latest.set(seq, Some(code)) {
                    self.release_code(p, old);
                }
            }
            None => {
                if let Some(old) = self.positions[p].latest.set(seq, None) {
                    self.release_code(p, old);
                }
            }
        }
        self.root.rows = self.positions[p].latest.rows();
        self.touched(p, seq, before);
        Ok(containers)
    }

    /// The root to publish; also stores the writer tables', published root's, and dirty-set O(1)
    /// heap estimates beside it ([`IndexShared::tables_bytes`], [`IndexShared::root_bytes`],
    /// [`IndexShared::dirty_bytes`]).
    fn live_root(&self) -> Arc<Root<IndexRoot>> {
        self.shared.tables_bytes.store(
            u64::try_from(self.tables_bytes()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.shared.root_bytes.store(
            u64::try_from(self.root.approx_heap_bytes()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.shared.dirty_bytes.store(
            u64::try_from(self.dirty_bytes()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        Arc::new(Root::Live(self.root.clone()))
    }

    /// `PMap` nodes copied so far by the root's maps, over every position (cumulative).
    fn node_copies(&self) -> u64 {
        self.root
            .positions
            .iter()
            .map(|r| r.bitmaps.copies() + r.dirty.copies().nodes + r.dirty_by_ts.copies())
            .sum()
    }

    /// The codes `seq` has a bit for (one pass over the bitmaps: tests and debug checks).
    pub(super) fn codes_with_bits(&self, p: usize, seq: u64) -> BTreeSet<u32> {
        self.root.positions[p]
            .bitmaps
            .iter()
            .filter(|(_, bits)| bits.contains(seq))
            .map(|(v, _)| {
                self.positions[p]
                    .codes
                    .code_of(v)
                    .expect("a value with bits has a code")
            })
            .collect()
    }

    /// The writer's row rules for `seq` (writer invariant): a row in D has exactly the bits of
    /// its dirty codes, a row outside D exactly the bit of its latest value (none if it has
    /// none). Debug builds check it for every row an apply, a replay apply or a prune install
    /// touches, bounded per call: the codes' bits when the row has at most [`ROW_CHECK_VALUES`]
    /// codes, and that no other bit is set when also the index holds at most that many values
    /// (the check walks the value map); for any size, the global count `bits == expected_bits`,
    /// which an extra bit of any row breaks. The test helper [`IndexWriter::check_rules`]
    /// checks the full rules for every row.
    fn debug_check_row(&self, p: usize, seq: u64) {
        if !cfg!(debug_assertions) {
            return;
        }
        assert_eq!(
            self.positions[p].bits, self.positions[p].expected_bits,
            "row {seq}: total bits = clean rows with a latest value + Σ |dirty codes|"
        );
        let latest: BTreeSet<u32>;
        let expected = if self.root.positions[p].dirty.contains(seq) {
            self.positions[p]
                .dirty_values
                .get(&seq)
                .expect("a dirty row has a code set")
        } else {
            latest = self.positions[p].latest.get(seq).into_iter().collect();
            &latest
        };
        // Bounded per call: a hot row can hold tens of thousands of codes.
        if expected.len() > ROW_CHECK_VALUES {
            return;
        }
        for code in expected {
            assert!(
                self.root.positions[p]
                    .bitmaps
                    .get(self.positions[p].codes.value(*code))
                    .is_some_and(|b| b.contains(seq)),
                "row {seq}: code {code} has no bit"
            );
        }
        if self.root.positions[p].bitmaps.len() <= ROW_CHECK_VALUES {
            assert_eq!(&self.codes_with_bits(p, seq), expected, "row {seq}: bits");
        }
    }

    /// The dirty-on-change rule (ADR-0031): whether mutation `m` keeps the index as it is, so
    /// the live writer skips it.
    ///
    /// 1. A patch whose slots do not name the column is unchanged, with no image read
    ///    ([`Self::names_column`], the image-free case).
    /// 2. Otherwise a delete always changes, and a put (a full row, or a patch's resolved
    ///    image) is unchanged only if the row is outside D, its latest value is known, and
    ///    that value's code is the code of the after-image's value (`IndexShared::default` for
    ///    a short row). An insert's row has no latest value, so it always changes.
    ///
    /// Exact because outside D the row's bit is its latest value at every covered snapshot
    /// (ADR-0008), and a version with the same value keeps that true below and above its
    /// timestamp; a row in D is applied as before, so the prune's keep-set rules are unchanged
    /// (Invariant 1: index reads stay exact at every covered snapshot). A skip of the second
    /// kind counts one [`IndexShared::unchanged_skips`] (attached writer only). Only the live
    /// writer applies it: [`Self::replay_exact_inner`] uses step 1 only (a loaded writer's D is
    /// the file's, and its unresolved latest values never equal).
    ///
    /// Applied per position `p` (its code, its D, its counter `unchanged_skips[p]`); a patch
    /// that does not name `p`'s column is unchanged at `p` with nothing counted.
    fn unchanged(&self, p: usize, m: &rizzdb_log::RowMutation, row: Option<&Row>) -> bool {
        if !self.names_column(p, m) {
            return true;
        }
        let seq = m.row_id.sequence;
        if self.positions[p].dirty_values.contains_key(&seq) {
            return false;
        }
        let (Some(latest), Some(row)) = (self.positions[p].latest.get(seq), row) else {
            return false;
        };
        let same = self.positions[p]
            .codes
            .code_of(&self.shared.row_code(p, row))
            == Some(latest);
        // Counted only for the attached writer: the handover's private catch-up and attach tail
        // re-apply commits to build a writer, and their skips are not skips of the live index.
        if same && self.shared.rep.lifecycle() == Lifecycle::Attached {
            self.shared.unchanged_skips[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        same
    }

    /// Whether a mutation names the indexed column: a put or a delete, or a patch whose slots
    /// hold it (step 1 of [`Self::unchanged`]).
    fn names_column(&self, p: usize, m: &rizzdb_log::RowMutation) -> bool {
        match &m.op {
            MutationOp::Patch { slots, .. } => self.patch_names(p, slots),
            MutationOp::Put(_) | MutationOp::Delete => true,
        }
    }

    /// Whether a patch's `slots` name position `p`'s column.
    fn patch_names(&self, p: usize, slots: &[(ColumnId, Value)]) -> bool {
        slots
            .iter()
            .any(|(c, _)| c.index() == self.positions[p].column)
    }

    /// The replay-exact apply of one record ([`LoadedIndexWriter::apply_replay`]; only a
    /// loaded, unsettled writer runs it).
    ///
    /// # Errors
    ///
    /// `Unsupported` ("engine limit") when a put would exceed the index's code limit
    /// (`ValueCodes::try_intern`); the record is then partly applied, and the caller drops the
    /// writer (the index is rebuilt, P3). Uses the patch rule (step 1 of [`Self::unchanged`],
    /// [`Self::names_column`]); a patch naming the column takes its new value from the record,
    /// so it needs no after-image (`images[i]` may be `None`: a record replayed only for derived
    /// components). The rest of the dirty-on-change rule is not applied here (ADR-0031 decision
    /// 3).
    ///
    /// Applied per position, each first testing whether the mutation names its column (a patch
    /// of another column leaves the position untouched).
    fn replay_exact_inner(&mut self, c: &CommitRecord, images: &[Option<Row>]) -> Result<()> {
        debug_assert_eq!(images.len(), c.mutations.len(), "one image per mutation");
        let table = self.table;
        let mut first = true;
        for (m, image) in c
            .mutations
            .iter()
            .zip(images)
            .filter(|(m, _)| m.table == table)
        {
            let mut named = false;
            for p in 0..self.positions.len() {
                if self.names_column(p, m) {
                    named = true;
                    self.replay_position(p, m, image.as_ref())?;
                }
            }
            if named && first {
                injection_point(); // `inject_rep_panic` at a replayed ts
                first = false;
            }
        }
        Ok(())
    }

    /// [`Self::replay_exact_inner`] of mutation `m` (which names `p`'s column) at position `p`.
    fn replay_position(
        &mut self,
        p: usize,
        m: &rizzdb_log::RowMutation,
        image: Option<&Row>,
    ) -> Result<()> {
        {
            let seq = m.row_id.sequence;
            let before = self.row_expected(p, seq);
            // The slot's or the image's code (band) at the position.
            let shared = Arc::clone(&self.shared);
            let value = match &m.op {
                MutationOp::Patch { slots, .. } => slots
                    .iter()
                    .find(|(col, _)| col.index() == self.positions[p].column)
                    .map(|(_, v)| shared.code_of(p, v)),
                _ => after_image(m, image).map(|row| shared.row_code(p, row)),
            };
            let new = match value {
                Some(value) => Some(
                    self.positions[p]
                        .codes
                        .try_intern(&value)
                        .ok_or_else(|| self.code_limit(p, "replay"))?,
                ),
                None => None,
            };
            if self.positions[p].dirty_values.contains_key(&seq) {
                if let Some(code) = new {
                    let inserted = self.positions[p]
                        .dirty_values
                        .get_mut(&seq)
                        .expect("checked contains_key")
                        .insert(code);
                    if inserted {
                        self.positions[p].codes.retain(code);
                    }
                    self.set_bit(p, code, seq);
                }
            } else {
                let old = self.positions[p].latest.get(seq);
                if let Some(old) = old.filter(|o| Some(*o) != new) {
                    let value = self.positions[p].codes.value(old).clone();
                    self.clear_bit(p, &value, seq);
                }
                if let Some(code) = new {
                    self.set_bit(p, code, seq);
                }
            }
            if let Some(code) = new {
                self.positions[p].codes.retain(code);
            }
            if let Some(old) = self.positions[p].latest.set(seq, new) {
                self.release_code(p, old);
            }
            self.touched(p, seq, before);
        }
        Ok(())
    }

    /// The error of a replay or settle (`during`) that would exceed the code limit.
    fn code_limit(&self, p: usize, during: &str) -> Error {
        Error::Unsupported {
            message: format!(
                "engine limit: index {} interns at most {} distinct values ({during})",
                self.shared.def.id, self.positions[p].codes.limit
            ),
        }
    }

    /// The end-of-replay settle ([`LoadedIndexWriter::settle`]; only a loaded, unsettled
    /// writer runs it).
    ///
    /// Applied per position ([`Self::settle_position`]), then the index-wide `lower` and `rows`;
    /// the report sums the positions'.
    fn settle_loaded_inner<R: RowSource + ?Sized>(
        &mut self,
        authority: &R,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<Settled> {
        let mut total = Settled::default();
        for p in 0..self.positions.len() {
            let s = self.settle_position(p, authority, visible_ts, work_batch, path)?;
            total.rows += s.rows;
            total.resolved += s.resolved;
            total.scanned |= s.scanned;
            total.scan_chunks += s.scan_chunks;
        }
        self.root.lower = visible_ts;
        self.root.rows = self.positions[0].latest.rows();
        Ok(total)
    }

    /// [`Self::settle_loaded_inner`] at position `p` (its D, codes and latest values).
    fn settle_position<R: RowSource + ?Sized>(
        &mut self,
        p: usize,
        authority: &R,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<Settled> {
        let unknown: Vec<u64> = self.positions[p]
            .dirty_values
            .keys()
            .copied()
            .filter(|seq| self.positions[p].latest.is_unknown(*seq))
            .collect();
        let limit = work_batch.max(usize::try_from(self.root.rows / 64).unwrap_or(usize::MAX));
        let scanned = match path {
            SettlePath::Auto => unknown.len() > limit,
            SettlePath::Points => false,
            SettlePath::Scan => true,
        } && !unknown.is_empty();
        // Resolved rows take their code (band) at the position.
        let shared = Arc::clone(&self.shared);
        let mut scan_chunks = 0;
        if scanned {
            let mut pending = unknown.iter().copied().peekable();
            let mut cursor = authority.rows(visible_ts)?;
            while pending.peek().is_some() {
                let chunk = cursor.next_rows(work_batch.max(1))?;
                scan_chunks += 1;
                for (id, _, row) in &chunk.rows {
                    while let Some(seq) = pending.next_if(|s| *s < id.sequence) {
                        if let Some(old) = self.positions[p].latest.set(seq, None) {
                            self.release_code(p, old);
                        }
                    }
                    if pending.next_if_eq(&id.sequence).is_some() {
                        let code = self.positions[p].codes.try_intern(&shared.row_code(p, row));
                        let code =
                            code.ok_or_else(|| self.code_limit(p, "end-of-replay settle"))?;
                        self.positions[p].codes.retain(code);
                        if let Some(old) = self.positions[p].latest.set(id.sequence, Some(code)) {
                            self.release_code(p, old);
                        }
                    }
                }
                if !chunk.more {
                    break;
                }
            }
            for seq in pending {
                if let Some(old) = self.positions[p].latest.set(seq, None) {
                    self.release_code(p, old);
                }
            }
        } else {
            for &seq in &unknown {
                let row = authority.row(visible_ts, RowId::new(seq))?;
                let code = match row {
                    Some(r) => Some(
                        self.positions[p]
                            .codes
                            .try_intern(&shared.row_code(p, &r))
                            .ok_or_else(|| self.code_limit(p, "end-of-replay settle"))?,
                    ),
                    None => None,
                };
                if let Some(c) = code {
                    self.positions[p].codes.retain(c);
                }
                if let Some(old) = self.positions[p].latest.set(seq, code) {
                    self.release_code(p, old);
                }
            }
        }
        let settled = self.root.positions[p].dirty.len();
        for (seq, codes) in std::mem::take(&mut self.positions[p].dirty_values) {
            let latest = self.positions[p].latest.get(seq);
            debug_assert!(
                !self.positions[p].latest.is_unknown(seq),
                "row {seq} resolved"
            );
            if let Some(code) = latest {
                // Present already (superset at the file's point, or set by replay); kept
                // idempotent so that a settled row is exact whatever the file held.
                self.set_bit(p, code, seq);
            }
            for code in codes {
                if Some(code) != latest {
                    let value = self.positions[p].codes.value(code).clone();
                    self.clear_bit(p, &value, seq);
                }
                self.release_code(p, code);
            }
        }
        position_mut(&mut self.root.positions, p).dirty = PBitmap::new();
        position_mut(&mut self.root.positions, p).dirty_by_ts = PMap::new();
        self.positions[p].dirty_since.clear();
        // D is empty: every row needs exactly the bit of its latest value.
        self.positions[p].expected_bits = self.positions[p].latest.rows();
        debug_assert_eq!(
            self.positions[p].bits, self.positions[p].expected_bits,
            "settled: bits = rows"
        );
        Ok(Settled {
            rows: settled,
            resolved: unknown.len() as u64,
            scanned,
            scan_chunks,
        })
    }

    /// **Test support**: heap bytes of the writer and its root (estimate, for
    /// `representation_bytes`): [`IndexRoot::heap_bytes`] plus `Self::tables_bytes`. O(values +
    /// chunks).
    #[cfg(all(feature = "testing", not(loom)))]
    #[cfg_attr(not(test), allow(dead_code))] // the crate's own tests
    pub(crate) fn heap_bytes(&self) -> usize {
        self.root.heap_bytes() + self.tables_bytes()
    }

    /// Heap bytes of the writer's own tables (estimate, O(1)): latest-value pages, interned
    /// values, and D's writer maps at about 64 bytes per `dirty_since` entry and 100 per
    /// `dirty_values` entry (its set counted with one code; computed at every publication, so it
    /// may not walk D).
    pub(crate) fn tables_bytes(&self) -> usize {
        self.positions
            .iter()
            .map(|p| {
                p.latest.heap_bytes()
                    + p.codes.heap_bytes()
                    + p.dirty_since.len() * 64
                    + p.dirty_values.len() * 100
            })
            .sum()
    }

    /// O(1) heap estimate of the dirty-set structures across all positions (`dirty_since` +
    /// `dirty_values` writer maps + `PositionRoot::{dirty, dirty_by_ts}`).
    pub(crate) fn dirty_bytes(&self) -> usize {
        self.positions
            .iter()
            .zip(self.root.positions.iter())
            .map(|(p, r)| {
                p.dirty_since.len() * 64
                    + p.dirty_values.len() * 100
                    + r.dirty.approx_heap_bytes()
                    + r.dirty_by_ts.approx_node_bytes()
            })
            .sum()
    }

    /// **Test support**: the root the writer would publish (the checkpoint's index file source).
    #[cfg(feature = "testing")]
    pub fn root(&self) -> &IndexRoot {
        &self.root
    }

    /// **Test only:** makes the next prune install panic after its first bit removal
    /// (`a_panic_in_a_prune_install_disconnects_the_index`).
    #[cfg(feature = "testing")]
    pub fn set_install_panic(&mut self, on: bool) {
        self.install_panic = on;
    }
}

/// **Test support**: a constructor, read accessors and one mutator for the tests and loom
/// models, which reach the writer from outside its module.
#[cfg(feature = "testing")]
impl IndexWriter {
    /// An empty private writer of `shared` at `lower` with the code limit `limit` (what a
    /// build starts from; [`Self::load`] adds rows).
    pub fn for_tests(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        table: TableId,
        limit: u32,
        lower: Timestamp,
    ) -> Self {
        Self::new(shared, stats, table, limit, lower)
    }

    /// The build's row `seq` at `Tb` (the build's own load, for the tests and the loom
    /// models that build a writer by hand; review of items 4-5, finding 8: production calls
    /// it only inside this module).
    pub fn load(&mut self, seq: u64, row: &Row) {
        self.load_inner(seq, row);
    }

    /// A replay-exact apply of commit `c` (the loaded writer's apply, for the tests that
    /// replay into a writer directly).
    ///
    /// # Errors
    ///
    /// As the loaded writer's replay: the code limit.
    #[cfg(not(loom))]
    pub fn replay_exact(&mut self, c: &CommitRecord, images: &[Option<Row>]) -> Result<()> {
        self.replay_exact_inner(c, images)
    }

    /// The end-of-replay settle (the loaded writer's, for the tests that settle a writer
    /// directly).
    ///
    /// # Errors
    ///
    /// The authority's read errors.
    #[cfg(not(loom))]
    pub fn settle_loaded<R: RowSource + ?Sized>(
        &mut self,
        authority: &R,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<Settled> {
        self.settle_loaded_inner(authority, visible_ts, work_batch, path)
    }

    /// **Test support** (review of item 7, F2): the live apply of one mutation at `ts` with its
    /// after-image `row` (`apply_mutation_inner`, which the commit-path apply calls); returns
    /// the containers copied.
    pub fn apply_mutation(
        &mut self,
        ts: Timestamp,
        m: &rizzdb_log::RowMutation,
        row: Option<&Row>,
    ) -> u64 {
        self.apply_mutation_inner(ts, m, row)
    }

    /// The writer's state per position, in the definition's order.
    pub fn positions(&self) -> &[PositionState] {
        &self.positions
    }

    /// Sets the bit of `value` for row `seq` at position `p` behind the writer's back (its
    /// private state unchanged; `counted` also raises the position's bit counter): the tests
    /// that show a check catches a stray bit.
    #[cfg(not(loom))]
    pub fn insert_stray_bit(&mut self, p: usize, value: &Value, seq: u64, counted: bool) {
        insert_bit(position_mut(&mut self.root.positions, p), value, seq);
        if counted {
            self.positions[p].bits += 1;
        }
    }
}

/// An index writer reconstructed from an index file, before its end-of-replay settle (recovery
/// steps 2–4). Its rows of D have no `dirty_since`/`dirty_by_ts` and their latest values may be
/// `UNKNOWN`, so it must not be used like an attached writer: a commit apply would overwrite
/// the loaded dirty codes, a prune never visits the loaded rows of D, and a settle of an
/// attached writer would clear D rows that older snapshots need. The type allows only the
/// recovery steps: `Self::apply_replay` while replaying, then `Self::settle_inner`, which
/// consumes it and returns the [`IndexWriter`] that recovery attaches. It does not implement
/// [`SyncWriter`] (no publish, attach, commit apply or prune install), and an [`IndexWriter`]
/// has no replay-exact apply or settle.
pub struct LoadedIndexWriter {
    writer: IndexWriter,
}

impl LoadedIndexWriter {
    /// A writer reconstructed from a decoded index file: codes interned in value order, the
    /// bitmaps and D taken over, then the **inversion**: a row outside D with a bit gets that
    /// code as its latest value (rule X9: at most one), a row in D gets every code it has a
    /// bit for as its dirty codes and an unresolved (`UNKNOWN`) latest value; `dirty_since` and
    /// `dirty_by_ts` stay empty (nothing reads them before the settle). Rule X10 is checked
    /// against the file's `rows`, which the root keeps until the settle. Invariant P1: the
    /// result answers every snapshot at the entry's `replay_from` as the original did.
    ///
    /// # Errors
    ///
    /// The violated rule (X6, X9, X10), for the caller to name the file.
    pub fn from_loaded(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        limit: u32,
        loaded: crate::file::LoadedIndex,
    ) -> std::result::Result<Self, String> {
        let crate::file::LoadedIndex {
            header,
            lower,
            rows,
            positions,
        } = loaded;
        let mut w = IndexWriter::new(shared, stats, header.table, limit, lower);
        if positions.len() != w.positions.len() {
            return Err(format!(
                "X11: {} positions, the index has {}",
                positions.len(),
                w.positions.len()
            ));
        }
        // The inversion per position (X6, X9, X10 per position).
        for (p, crate::file::LoadedPosition { values, dirty }) in positions.into_iter().enumerate()
        {
            if values.len() > w.positions[p].codes.limit as usize {
                return Err(format!(
                    "X6: position {p}: {} values above the code limit {}",
                    values.len(),
                    w.positions[p].codes.limit
                ));
            }
            let mut clean_with_bit = 0_u64;
            // The clean rows with a bit so far: X9 is an intersection with them, whole
            // containers at a time, and the latest values are filled page by page (a lookup
            // per row cost most of an open: 92 % of a 1M-row table's).
            let mut clean_seen = PBitmap::new();
            for (value, bitmap) in values {
                let code = w.positions[p].codes.intern(&value);
                let clean = if dirty.is_empty() {
                    bitmap.clone()
                } else {
                    for seq in bitmap.iter_and(&dirty) {
                        if w.positions[p]
                            .dirty_values
                            .entry(seq)
                            .or_default()
                            .insert(code)
                        {
                            w.positions[p].codes.retain(code);
                        }
                    }
                    bitmap.andnot(&dirty)
                };
                if let Some(seq) = clean.iter_and(&clean_seen).next() {
                    let other = w.positions[p].latest.get(seq).expect("a clean row seen");
                    return Err(format!(
                        "X9: position {p}: clean row {seq} has bits for {:?} and {value:?}",
                        w.positions[p].codes.value(other)
                    ));
                }
                w.positions[p].latest.fill(code, &clean);
                w.positions[p].codes.retain_n(code, clean.len());
                clean_with_bit += clean.len();
                clean_seen = clean_seen.or(&clean);
                w.positions[p].bits += bitmap.len();
                position_mut(&mut w.root.positions, p).insert_loaded_bitmap(value, bitmap);
            }
            for seq in dirty.iter() {
                w.positions[p].dirty_values.entry(seq).or_default();
                let prev = w.positions[p].latest.set_unknown(seq);
                debug_assert!(prev.is_none(), "dirty rows were excluded from clean fill");
            }
            if rows < clean_with_bit || rows > clean_with_bit + dirty.len() {
                return Err(format!(
                    "X10: position {p}: rows {rows} outside [{clean_with_bit}, {clean_with_bit} + |D| {}]",
                    dirty.len()
                ));
            }
            // Every bit is a clean row's latest value or one of its D row's dirty codes.
            w.positions[p].expected_bits = clean_with_bit
                + w.positions[p]
                    .dirty_values
                    .values()
                    .map(|codes| codes.len() as u64)
                    .sum::<u64>();
            debug_assert_eq!(
                w.positions[p].bits, w.positions[p].expected_bits,
                "the inversion accounts for every bit"
            );
            position_mut(&mut w.root.positions, p).dirty = dirty;
        }
        // X10 across the positions: every position holds the same live rows, so a row clean
        // with a bit at one position (live) has a bit or is in D at every other. Set operations
        // on whole containers: O(chunks), not O(rows).
        if w.root.positions.len() > 1 {
            use crate::pbitmap::Candidates;
            let mut clean_somewhere = Candidates::new();
            let mut covered: Vec<Candidates> = Vec::with_capacity(w.root.positions.len());
            for p in 0..w.root.positions.len() {
                let position = w.root.position(p);
                let with_bit = Candidates::or_of(position.bitmaps.iter().map(|(_, b)| b));
                let dirty = Candidates::or_of([&position.dirty]);
                clean_somewhere = clean_somewhere.or(&with_bit.and_not(&dirty));
                covered.push(with_bit.or(&dirty));
            }
            for (q, covered) in covered.iter().enumerate() {
                if let Some(seq) = clean_somewhere.and_not(covered).iter().next() {
                    return Err(format!(
                        "X10: position {q}: row {seq}, clean with a bit at another position, \
                         has no bit and is not in D"
                    ));
                }
            }
        }
        w.root.rows = rows;
        Ok(Self { writer: w })
    }

    /// **Test support**: replay-exact apply of one record (recovery step 3; no snapshot below
    /// the recovered `visible_ts` exists, so nothing needs the old bits): for a row outside D,
    /// a put of `v` removes the bit of its latest value (if any and not `v`), sets `v`'s bit
    /// and `latest = v`, a delete removes the latest bit and clears `latest`; a row in D
    /// (loaded dirty) gets the bit and the dirty code added and its latest value set
    /// (resolved), without `dirty_since`/`dirty_by_ts`. No row enters D. `rows` and `lower` are
    /// left to the settle. Calls the `inject_rep_panic` hook after the first mutation, as the
    /// commit-path apply does.
    ///
    /// # Errors
    ///
    /// `Unsupported` ("engine limit") at the code limit (`ValueCodes::try_intern`, no panic);
    /// the writer must then be dropped (recovery rebuilds the index, reason "replay error").
    /// Other panics (engine bugs, the `inject_rep_panic` hook) are caught by recovery's
    /// `catch_unwind` (reason "replay panic").
    #[cfg(all(feature = "testing", not(loom)))]
    pub fn apply_replay(&mut self, record: &Record) -> Result<()> {
        match record {
            Record::Commit(c) => self
                .writer
                .replay_exact_inner(c, &vec![None; c.mutations.len()]),
            Record::Catalog(_) => Ok(()),
        }
    }

    /// `Self::apply_replay` of a commit record (recovery's replay target receives commit
    /// records, recovery step 3).
    ///
    /// # Errors
    ///
    /// As `Self::apply_replay`.
    pub(crate) fn apply_replay_commit(
        &mut self,
        record: &CommitRecord,
        images: &[Option<Row>],
    ) -> Result<()> {
        self.writer.replay_exact_inner(record, images)
    }

    /// The end-of-replay step of a loaded index (recovery step 4): the rows of D whose latest
    /// value replay did not resolve are read from `authority` at `visible_ts` (which must
    /// cover it: authorities end replay first) — by `get` in ascending `RowId` order when they
    /// are at most `max(work_batch, rows / 64)` (`rows` = the root's, the file's value),
    /// otherwise by one ordered `scan_chunk` pass (chunks of `work_batch`) merged with them;
    /// `path` forces either for tests. Then every row of D keeps only its latest value's bit, D
    /// and the dirty maps are cleared, `lower = visible_ts`, and `rows` and `root.rows` are
    /// recomputed from `latest`. The returned writer holds exactly the state a fresh build at
    /// `visible_ts` holds (bits exact, D empty), so it may be attached.
    ///
    /// # Errors
    ///
    /// An authority read error, or `Unsupported` ("engine limit") when a value read would
    /// exceed the index's code limit (no panic); the writer is dropped and the caller rebuilds
    /// the index (P3).
    pub(crate) fn settle_inner<R: RowSource + ?Sized>(
        mut self,
        authority: &R,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<(IndexWriter, Settled)> {
        let settled = self
            .writer
            .settle_loaded_inner(authority, visible_ts, work_batch, path)?;
        Ok((self.writer, settled))
    }
}

/// **Test support**: test accessors and settle wrapper for [`LoadedIndexWriter`].
#[cfg(all(feature = "testing", not(loom)))]
impl LoadedIndexWriter {
    /// **Test support**: the end-of-replay settle (`settle_inner`, which recovery calls),
    /// consuming the loaded writer.
    ///
    /// # Errors
    ///
    /// As recovery's settle: the authority's read errors, the code limit.
    pub fn settle<R: RowSource + ?Sized>(
        self,
        authority: &R,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<(IndexWriter, Settled)> {
        self.settle_inner(authority, visible_ts, work_batch, path)
    }

    /// Heap bytes ([`IndexWriter::heap_bytes`]).
    #[cfg_attr(not(test), allow(dead_code))] // the crate's own tests
    pub(crate) fn heap_bytes(&self) -> usize {
        self.writer.heap_bytes()
    }

    /// The loaded root (the file's, plus replayed bits).
    pub fn root(&self) -> &IndexRoot {
        self.writer.root()
    }

    /// [`IndexWriter::image`].
    pub fn image(&self, upto: u64) -> crate::check::WriterImage {
        self.writer.image(upto)
    }

    /// [`IndexWriter::check_rules`].
    pub fn check_rules(&self, upto: u64) {
        self.writer.check_rules(upto);
    }

    /// [`IndexWriter::image_at`].
    pub fn writer_image_at(&self, p: usize, upto: u64) -> crate::check::WriterImage {
        self.writer.image_at(p, upto)
    }

    /// Lowers the code limit (for tests where the settle's first new value exceeds it).
    pub fn set_code_limit(&mut self, limit: u32) {
        for p in &mut self.writer.positions {
            p.codes.limit = limit;
        }
    }

    /// Consumes `self` into the reconstructed [`IndexWriter`] for crate-internal unit tests.
    #[cfg(test)]
    pub(crate) fn into_writer_for_test(self) -> IndexWriter {
        self.writer
    }
}

/// Most values an index may hold for `IndexWriter::debug_check_row` to also check that a
/// row has no bit beyond its codes (the check walks the value map).
pub const ROW_CHECK_VALUES: usize = 256;

/// How the loaded writer's end-of-replay settle (`LoadedIndexWriter::settle_inner`)
/// resolves unresolved latest values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlePath {
    /// Point reads up to `max(work_batch, rows / 64)` rows, else one ordered scan.
    Auto,
    /// Point reads (tests).
    Points,
    /// One ordered scan (tests).
    Scan,
}

/// What the end-of-replay settle did (`RecoveryReport::settle_rows`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Rows of the loaded D settled.
    pub rows: u64,
    /// Of them, rows whose latest value was read from the authority.
    pub resolved: u64,
    /// Whether the ordered-scan path ran.
    pub scanned: bool,
    /// `scan_chunk` calls of the ordered-scan path (0 for point reads).
    pub scan_chunks: u64,
}

impl SyncWriter for IndexWriter {
    fn rep(&self) -> RepId {
        RepId::Index(self.shared.def.id)
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn touches(&self, record: &Record) -> bool {
        match record {
            Record::Commit(c) => c.mutations.iter().any(|m| m.table == self.table),
            Record::Catalog(_) => false,
        }
    }

    fn apply_private(&mut self, record: &Record, images: &[Option<Row>]) {
        self.try_apply_private(record, images)
            .unwrap_or_else(|e| panic!("{e}"));
    }

    fn try_apply_private(&mut self, record: &Record, images: &[Option<Row>]) -> Result<()> {
        let Record::Commit(c) = record else {
            return Ok(());
        };
        debug_assert_eq!(images.len(), c.mutations.len(), "one image per mutation");
        let ts = c.commit_ts;
        let mut first = true;
        let table = self.table;
        let nodes = self.node_copies();
        let mut containers = 0;
        for (m, image) in c
            .mutations
            .iter()
            .zip(images)
            .filter(|(m, _)| m.table == table)
        {
            containers += self.try_apply_mutation_inner(ts, m, after_image(m, image.as_ref()))?;
            if first {
                injection_point(); // after the first path copy (`inject_rep_panic`)
                first = false;
            }
        }
        bump(&self.stats.apply_commits, 1);
        bump(
            &self.stats.apply_nodes,
            usize::try_from(self.node_copies() - nodes).unwrap_or(usize::MAX),
        );
        bump(
            &self.stats.apply_containers,
            usize::try_from(containers).unwrap_or(usize::MAX),
        );
        Ok(())
    }

    fn publish(&mut self, locks: &LockStats, retired: &mut Retired) {
        retired.push(self.shared.rep.root.swap(locks, self.live_root()));
    }

    fn disconnect(&self, locks: &LockStats, retired: &mut Retired) {
        bump(&self.stats.disconnects, 1);
        bump(&self.stats.resets, 1);
        self.shared.clear_cached_bytes();
        retired.push(self.shared.rep.disconnect(locks));
    }

    fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp) {
        self.shared.reset_pruned_through();
        retired.push(self.shared.rep.attach(locks, self.live_root(), applied));
    }

    fn index_writer(&mut self) -> Option<&mut IndexWriter> {
        Some(self)
    }

    fn persists(&self) -> bool {
        true
    }

    /// The root as `publish` last published it (persistent maps: an O(1) clone).
    fn persist_root(&self) -> Option<crate::persist::RepRoot> {
        Some(crate::persist::RepRoot::Index(std::sync::Arc::new(
            self.root.clone(),
        )))
    }
}

impl LoadedIndexWriter {
    /// Reads index file `file` (rules X1–X8, `read_index_file`) and reconstructs the writer
    /// from it (inversion, X9, X10; [`LoadedIndexWriter::from_loaded`]). The writer is private
    /// (not attached, nothing published) and of its own type, so it can only be replayed into
    /// (`LoadedIndexWriter::apply_replay`) and settled (`LoadedIndexWriter::settle_inner`,
    /// which returns the [`IndexWriter`] to attach). Returns the file's fixed fields with it
    /// (the caller checks `next_sequence` against the recovered table after replay, X8).
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the rule; I/O errors. Both make the index
    /// rebuild instead (invariant P3).
    pub fn from_file(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        vfs: &dyn Vfs,
        names: &[String],
        file: &FileRef,
        expect: &IndexFileExpect,
    ) -> Result<(Self, IndexFileHeader)> {
        let loaded = read_index_file_inner(vfs, names, file, expect)?;
        let header = loaded.header.clone();
        let name = rizzdb_log::files::file_name(file.id, FileKind::Index);
        let writer = Self::from_loaded(shared, stats, expect.max_codes, loaded)
            .map_err(|reason| corrupted(&name, reason))?;
        Ok((writer, header))
    }
}
