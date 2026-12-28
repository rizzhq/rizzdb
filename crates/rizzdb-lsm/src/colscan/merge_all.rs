//! Per-entry merging columnar scan (`merge_all`), kept as the test oracle for the format-2
//! columnar scan: a merge by `(sequence asc, ts desc)` over the memtables and every run of the
//! root loaded at creation, deciding visibility on the sequence, ts and kind sections only and
//! decoding a block's value columns when one of its entries is a candidate. A block whose zone
//! map excludes the filter still takes part in the merge (its versions hide older ones: skipping
//! it could expose an older matching version) but its values are never decoded; its winners are
//! filtered. Column runs are read with `RunHandle::read_raw` (from the file, never inserting into
//! the block cache, which holds chunks rather than decoded groups); an entries run (a row-primary
//! LSM table's) is read through its cached row-form block.

use crate::RunHandle;
use crate::colblock::{BlockFormat, BlockKeys, ColumnSpec};
use crate::group::RawGroup;
use crate::memtable::{DeltaCursor, DeltaRoot};
use rizzdb_core::{Batch, Column, DataType, Result, RowId, Timestamp, Value, ValueRange};

use super::{
    ColumnChunks, ColumnScanInput, ColumnScanStats, Handle, ScanChunk, check_chunk_max, corrupt,
    row_id, zone_of,
};

/// One source of the merge. A scan holds at most 21 (memtables, level-0 runs, one per level):
/// the variants' sizes do not matter.
#[allow(clippy::large_enum_variant)]
// mem-bounded: O(levels/runs) merge-all scan source list
enum Source {
    /// A memtable (active or frozen): its root and a cursor over `(sequence, ts, entry)`.
    Mem(Box<MemSource>),
    /// A level-0 run, or the sorted, disjoint runs of one level ≥ 1, one block at a time.
    Runs {
        runs: Vec<Handle>,
        run: usize,
        block: usize,
        current: Option<RunBlock>,
        pos: usize,
    },
}

/// A memtable source (boxed: a delta root and its cursor are large).
struct MemSource {
    root: DeltaRoot,
    cursor: DeltaCursor,
    current: Option<(u64, Timestamp, Option<u32>)>,
}

/// The block a run source is in.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct RunBlock {
    keys: BlockKeys,
    /// Put index of each entry (`u32::MAX` for a tombstone).
    put_of: Vec<u32>,
    /// A column block's raw bytes and its decoded slots (indexed like `LsmColumnScan::slots`,
    /// decoded at the block's first candidate).
    raw: Option<RawGroup>,
    columns: Option<Vec<Column>>,
    /// A 13b entries block (an LSM table): values come from its rows.
    rows: Option<std::sync::Arc<crate::Block>>,
    /// The filter's zone excludes this block: no value decoded, candidates filtered.
    excluded: bool,
    /// The block's zones (column runs), checked against each decoded slot.
    zones: Option<Vec<crate::colblock::Zone>>,
}

/// A sequence's newest version at or below the scan's timestamp.
// mem-bounded: O(schema) single-row merge candidate
enum Candidate {
    /// A tombstone: the row is hidden.
    Tombstone,
    /// A put in a block the filter's zone excludes.
    Filtered,
    /// A put: the values of `slots`.
    Values(Vec<Value>),
}

/// Per-entry merging scan: every sequence merged per entry (the oracle, `#[doc(hidden)]` in
/// spirit: tests and the `merge_all` switch only). Its rows equal [`super::LsmColumnScan`]'s
/// (README invariant 1).
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct MergeAllScan {
    /// Held for the scan's life: its runs are not retired while the scan reads them.
    _hold: Box<dyn Send>,
    ts: Timestamp,
    specs: Option<std::sync::Arc<[ColumnSpec]>>,
    types: Vec<DataType>,
    /// Output columns (table column positions); the first `columns` entries of `slots`.
    columns: usize,
    /// Table column positions decoded per block: the output columns, then the filter columns
    /// that are not among them.
    slots: Vec<usize>,
    /// The filters (a conjunction): each one's index in `slots` and its range.
    filters: Vec<(usize, ValueRange)>,
    /// Per entry of `slots`: whether the reader's definition drops the slot (it reads `Null`),
    /// and the slot's default (what a stored row too short to hold it reads).
    reads: Vec<(bool, Value)>,
    /// Whether any entry of `reads` is dropped (the override runs only then).
    any_dropped: bool,
    sources: Vec<Source>,
    blobs: Option<std::sync::Arc<dyn rizzdb_core::BlobReader>>,
    stats: ColumnScanStats,
    sink: Box<dyn Fn(ColumnScanStats) + Send>,
}

impl MergeAllScan {
    /// A scan of `input` at `ts` returning the table columns `columns` (positions), keeping
    /// rows whose column `c` lies in `range` for every `(c, range)` of `filters`.
    ///
    /// # Errors
    ///
    /// A read error of a first block.
    pub(super) fn new(
        input: ColumnScanInput,
        ts: Timestamp,
        format: &BlockFormat,
        def: &rizzdb_core::TableDef,
        columns: &[usize],
        filters: Vec<(usize, ValueRange)>,
        sink: Box<dyn Fn(ColumnScanStats) + Send>,
    ) -> Result<Self> {
        let types = def.columns.iter().map(|c| c.data_type).collect();
        let mut slots = columns.to_vec();
        let filters: Vec<(usize, ValueRange)> = filters
            .into_iter()
            .map(|(c, r)| {
                let k = slots.iter().position(|s| *s == c).unwrap_or_else(|| {
                    slots.push(c);
                    slots.len() - 1
                });
                (k, r)
            })
            .collect();
        let reads: Vec<(bool, Value)> = slots
            .iter()
            .map(|c| {
                let id = rizzdb_core::ColumnId::new(u16::try_from(*c).expect("slots fit u16"));
                (def.is_dropped(id), def.default_of(id).clone())
            })
            .collect();
        let ColumnScanInput {
            hold,
            mems,
            version,
            blobs,
        } = input;
        let blobs = blobs.or_else(|| {
            version
                .rows()
                .runs()
                .find_map(|(_, r)| r.blob_reader().cloned())
        });
        let mut sources = Vec::new();
        for mem in mems {
            let mut cursor = mem.cursor(None);
            let current = cursor.next();
            sources.push(Source::Mem(Box::new(MemSource {
                root: mem,
                cursor,
                current,
            })));
        }
        let levels = version.rows();
        for run in levels.level(0) {
            sources.push(Source::Runs {
                runs: vec![run.clone()],
                run: 0,
                block: 0,
                current: None,
                pos: 0,
            });
        }
        for l in 1..crate::LEVELS {
            if !levels.level(l).is_empty() {
                sources.push(Source::Runs {
                    runs: levels.level(l).to_vec(),
                    run: 0,
                    block: 0,
                    current: None,
                    pos: 0,
                });
            }
        }
        let specs = match format {
            BlockFormat::Columns(s) => Some(s.clone()),
            BlockFormat::Entries => None,
        };
        let mut scan = Self {
            _hold: hold,
            ts,
            specs,
            types,
            columns: columns.len(),
            slots,
            filters,
            any_dropped: reads.iter().any(|(dropped, _)| *dropped),
            reads,
            sources,
            blobs,
            stats: ColumnScanStats::default(),
            sink,
        };
        for i in 0..scan.sources.len() {
            scan.fill(i)?;
        }
        Ok(scan)
    }

    /// Makes run source `i`'s current block hold its next entry (reading the next block or
    /// run when the current one is exhausted); a no-op for a memtable or at the end.
    fn fill(&mut self, i: usize) -> Result<()> {
        loop {
            let Source::Runs {
                runs,
                run,
                block,
                current,
                pos,
            } = &mut self.sources[i]
            else {
                return Ok(());
            };
            if current
                .as_ref()
                .is_some_and(|b| *pos < b.keys.sequences.len())
            {
                return Ok(());
            }
            *current = None;
            *pos = 0;
            let Some(handle) = runs.get(*run).cloned() else {
                return Ok(());
            };
            if *block >= handle.block_count() {
                *run += 1;
                *block = 0;
                continue;
            }
            let b = *block;
            *block += 1;
            let loaded = self.load_block(&handle, b)?;
            let Source::Runs { current, .. } = &mut self.sources[i] else {
                unreachable!("a run source")
            };
            *current = Some(loaded);
        }
    }

    fn load_block(&mut self, handle: &RunHandle, b: usize) -> Result<RunBlock> {
        let Some(specs) = self.specs.clone() else {
            // An entries run (an LSM table's): the cached row-form block.
            let block = handle.block(b)?;
            let n = block.len();
            let mut keys = BlockKeys {
                sequences: Vec::with_capacity(n),
                ts: Vec::with_capacity(n),
                puts: Vec::with_capacity(n),
            };
            for i in 0..n {
                let seq = crate::key::row_sequence(block.key(i)).ok_or_else(|| {
                    corrupt(
                        handle,
                        b,
                        &format!("row key length {} != 8", block.key(i).len()),
                    )
                })?;
                keys.sequences.push(seq);
                keys.ts.push(block.ts(i));
                keys.puts.push(block.is_put(i));
            }
            self.stats.blocks_read += 1;
            self.stats.scan.chunks_read += 1;
            self.stats.bytes_read += block.encoded_len() as u64;
            return Ok(RunBlock {
                put_of: Vec::new(),
                keys,
                raw: None,
                columns: None,
                rows: Some(block),
                excluded: false,
                zones: None,
            });
        };
        let raw = handle.read_raw(b)?;
        self.stats.blocks_read += 1;
        self.stats.scan.chunks_read += 1;
        self.stats.bytes_read += raw.encoded_len() as u64;
        let keys = raw.decode_keys().map_err(|r| corrupt(handle, b, &r))?;
        handle.check_keys(b, &keys)?;
        let mut put_of = Vec::with_capacity(keys.puts.len());
        let mut j = 0u32;
        for p in &keys.puts {
            if *p {
                put_of.push(j);
                j += 1;
            } else {
                put_of.push(u32::MAX);
            }
        }
        // A filter on a slot the block does not hold, or on a dropped slot, tests the value
        // every put of the block reads there (the default, or `Null`).
        // Per filter: `Some(excluded)` for such a constant, else whether its zone excludes
        // the block. The block is excluded when any filter excludes it.
        let constant_of = |k: usize, range: &ValueRange| {
            let (dropped, default) = &self.reads[k];
            if *dropped {
                Some(!range.matches(&Value::Null))
            } else if range.column.index() >= raw.slots() {
                Some(!range.matches(default))
            } else {
                None
            }
        };
        let dir = handle.groups()?;
        let zones = dir.zones(b);
        let excluding = self.filters.iter().find(|(k, range)| {
            constant_of(*k, range).unwrap_or_else(|| {
                zone_of(&specs, zones, range.column.index()).is_some_and(|z| !z.may_match(range))
            })
        });
        let excluded = excluding.is_some();
        if excluded {
            self.stats.values_skipped += (j as u64) * self.slots.len() as u64;
            #[cfg(debug_assertions)]
            if excluding.is_some_and(|(k, range)| constant_of(*k, range).is_none()) {
                Self::check_excluded(handle, b, &raw, &specs, excluding.map(|f| &f.1))?;
            }
        }
        Ok(RunBlock {
            keys,
            put_of,
            raw: Some(raw),
            columns: None,
            rows: None,
            excluded,
            zones: zones.map(<[_]>::to_vec),
        })
    }

    /// Debug builds: a block the zone excludes really has no value in the filter's range.
    #[cfg(debug_assertions)]
    fn check_excluded(
        handle: &RunHandle,
        b: usize,
        raw: &RawGroup,
        specs: &[ColumnSpec],
        range: Option<&ValueRange>,
    ) -> Result<()> {
        let Some(range) = range else {
            return Ok(());
        };
        let c = range.column.index();
        let col = raw
            .decode_column(c, specs[c], None)
            .map_err(|r| corrupt(handle, b, &r))?;
        for j in 0..col.len() {
            assert!(
                !range.matches(&col.get(j)),
                "a zone-excluded block of {} holds a matching value",
                handle.name()
            );
        }
        Ok(())
    }

    /// The current `(sequence, ts)` of source `i`, `None` at its end.
    fn head(&self, i: usize) -> Option<(u64, Timestamp)> {
        match &self.sources[i] {
            Source::Mem(m) => m.current.map(|(s, t, _)| (s, t)),
            Source::Runs { current, pos, .. } => current
                .as_ref()
                .map(|b| (b.keys.sequences[*pos], b.keys.ts[*pos])),
        }
    }

    /// Moves source `i` past its current entry.
    fn advance(&mut self, i: usize) -> Result<()> {
        match &mut self.sources[i] {
            Source::Mem(m) => {
                m.current = m.cursor.next();
                Ok(())
            }
            Source::Runs { pos, .. } => {
                *pos += 1;
                self.fill(i)
            }
        }
    }

    /// The candidate of source `i`'s current entry (values read now, while its block is
    /// current).
    fn candidate(&mut self, i: usize) -> Result<Candidate> {
        // Disjoint borrows: no clone of the slot list per candidate (code review of 3a–3b).
        let Self {
            sources,
            slots,
            specs,
            stats,
            reads,
            any_dropped,
            blobs,
            ..
        } = self;
        let out = match &mut sources[i] {
            Source::Mem(m) => match m.current.expect("a head").2 {
                None => Candidate::Tombstone,
                Some(e) => {
                    stats.values_decoded += slots.len() as u64;
                    stats.scan.mem_values += slots.len() as u64;
                    // A memtable generation older than an `ADD COLUMN` has fewer columns; its
                    // rows read the default there.
                    let width = m.root.schema.types().len();
                    let mut vals = Vec::with_capacity(slots.len());
                    for (c, (_, d)) in slots.iter().zip(reads.iter()) {
                        if *c < width {
                            vals.push(m.root.value_of_with_blobs(*c, e, blobs.as_deref())?);
                        } else {
                            vals.push(d.clone());
                        }
                    }
                    Candidate::Values(vals)
                }
            },
            Source::Runs {
                current,
                pos,
                runs,
                run,
                block,
            } => {
                let b = current.as_mut().expect("a head");
                if !b.keys.puts[*pos] {
                    Candidate::Tombstone
                } else if let Some(rows) = &b.rows {
                    // Only the scanned slots are decoded; corrupt bytes under a valid CRC are an
                    // error naming the run and the block (`block` is already the next one).
                    let values = rows
                        .value_columns_with_blobs(*pos, slots, blobs.as_deref())
                        .map_err(|r| runs[*run].decode_err_block(block.saturating_sub(1), r))?
                        .expect("a put of the row tree");
                    stats.values_decoded += slots.len() as u64;
                    stats.scan.values_boxed += slots.len() as u64;
                    Candidate::Values(
                        values
                            .into_iter()
                            .zip(reads.iter())
                            .map(|(v, (_, d))| v.unwrap_or_else(|| d.clone()))
                            .collect(),
                    )
                } else if b.excluded {
                    Candidate::Filtered
                } else {
                    if b.columns.is_none() {
                        let specs = specs.as_ref().expect("a column run");
                        let raw = b.raw.as_ref().expect("a column block");
                        let mut cols = Vec::with_capacity(slots.len());
                        for (c, (dropped, default)) in slots.iter().zip(reads.iter()) {
                            // A slot the block does not hold (rows stored before an `ADD COLUMN`)
                            // reads the default, a dropped one `Null`; neither is decoded.
                            if *c >= raw.slots() || *dropped {
                                let v = if *dropped { &Value::Null } else { default };
                                let mut col = rizzdb_core::Column::with_capacity(
                                    specs[*c].data_type,
                                    raw.puts(),
                                );
                                for _ in 0..raw.puts() {
                                    col.push(v);
                                }
                                cols.push(col);
                                continue;
                            }
                            // The slot's zone is checked against its values (C11) as the
                            // block is decoded, in release builds too.
                            let zone = zone_of(specs, b.zones.as_deref(), *c);
                            let col = raw
                                .decode_column_resolved(*c, specs[*c], zone, blobs.as_ref())
                                .map_err(|r| corrupt(&runs[*run], block.saturating_sub(1), &r))?;
                            stats.values_decoded += col.len() as u64;
                            cols.push(col);
                        }
                        b.columns = Some(cols);
                    }
                    let j = b.put_of[*pos] as usize;
                    let cols = b.columns.as_ref().expect("decoded above");
                    stats.scan.values_boxed += cols.len() as u64;
                    Candidate::Values(cols.iter().map(|col| col.get(j)).collect())
                }
            }
        };
        // A slot the reader's definition drops reads `Null` (stored rows and blocks written
        // before the drop still hold its values).
        let mut out = out;
        if let Candidate::Values(values) = &mut out
            && *any_dropped
        {
            for (v, (dropped, _)) in values.iter_mut().zip(reads.iter()) {
                if *dropped {
                    *v = Value::Null;
                }
            }
        }
        Ok(out)
    }

    /// The next sequence with its newest candidate at or below the scan's timestamp (`None`
    /// candidate: no version at or below it), every source advanced past the sequence; `None`
    /// at the end of every source.
    fn next_sequence(&mut self) -> Result<Option<(u64, Option<Candidate>)>> {
        let Some(seq) = (0..self.sources.len())
            .filter_map(|i| self.head(i).map(|(s, _)| s))
            .min()
        else {
            return Ok(None);
        };
        let mut best: Option<(Timestamp, Candidate)> = None;
        for i in 0..self.sources.len() {
            while let Some((s, t)) = self.head(i) {
                if s != seq {
                    break;
                }
                if t <= self.ts && best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    best = Some((t, self.candidate(i)?));
                }
                self.advance(i)?;
            }
        }
        Ok(Some((seq, best.map(|(_, c)| c))))
    }
}

impl ColumnChunks for MergeAllScan {
    fn next_chunk(&mut self, max: usize) -> Result<ScanChunk> {
        // A chunk of no sequences would never end the scan.
        check_chunk_max(max)?;
        let mut row_ids: Vec<RowId> = Vec::new();
        let mut out: Vec<Column> = self.slots[..self.columns]
            .iter()
            .map(|c| Column::empty(self.types[*c]))
            .collect();
        let mut examined = 0;
        let mut more = true;
        let mut last = None;
        while examined < max {
            let Some((seq, candidate)) = self.next_sequence()? else {
                more = false;
                break;
            };
            examined += 1;
            // Every sequence in the oracle scan is decided by the merge.
            self.stats.scan.rows_merged += 1;
            self.stats.scan.rows_examined += 1;
            last = Some(row_id(seq));
            let Some(Candidate::Values(values)) = candidate else {
                continue; // hidden, absent at the snapshot, or filtered by a zone
            };
            let mut passes = true;
            for (k, range) in &self.filters {
                self.stats.scan.filter_evaluations += 1;
                if !range.matches(&values[*k]) {
                    passes = false;
                    break;
                }
            }
            if !passes {
                continue;
            }
            self.stats.scan.rows_emitted += 1;
            row_ids.push(row_id(seq));
            for (col, v) in out.iter_mut().zip(&values) {
                col.push(v);
            }
        }
        Ok(ScanChunk {
            batch: Batch {
                row_ids,
                columns: out,
            },
            // The last sequence merged (the stream's overlay point).
            examined_through: last,
            more,
        })
    }
}

impl Drop for MergeAllScan {
    fn drop(&mut self) {
        self.stats.scan.values_decoded = self.stats.values_decoded;
        self.stats.scan.values_skipped = self.stats.values_skipped;
        (self.sink)(self.stats);
    }
}
