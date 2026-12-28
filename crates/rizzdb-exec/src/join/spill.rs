//! `Joined` iterator, Grace hash-join spilling, and block nested-loop fallback.

use super::*;

/// The joined rows of a [`JoinPlan`], as batches of its `read` columns.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct Joined<'a> {
    pub(super) plan: &'a JoinPlan,
    pub(super) env: Env<'a>,
    pub(super) storage: &'a dyn Storage,
    /// The leaves in join order.
    pub(super) order: Vec<usize>,
    pub(super) steps: Vec<Step>,
    pub(super) hashed: Vec<Hashed>,
    /// Probe batch column types entering each step (for NULL-padding unmatched build rows).
    pub(super) probe_types: Vec<Vec<DataType>>,
    pub(super) source: SourceRows<'a>,
    pub(super) source_done: bool,
    /// Next step whose unmatched build rows (`RIGHT`/`FULL`) should be flushed after `source` ends.
    pub(super) flush_step: usize,
    /// Next build row index within `hashed[flush_step]` to inspect during unmatched build flush.
    pub(super) flush_cursor: usize,
    /// Joined batches not handed out yet (a window plan's).
    pub(super) buf: VecDeque<ResultBatch>,
    /// The batches being joined, one a step: each step's rows from `start` are still to probe.
    pub(super) pending: Vec<Pending>,
    /// The joined batch column of each `read` slot.
    pub(super) out_pos: Vec<usize>,
    pub(super) window: Option<(&'a [(usize, Order)], usize)>,
    pub(super) held: Reservation<'a>,
    /// Streaming Grace hash-join pipeline when any step's build side spilled to disk (`ADR-0080`).
    pub(super) spilled_stream: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
}

impl Iterator for Joined<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(sp) = &mut self.spilled_stream {
            return match sp.next()? {
                Ok(b) => Some(Ok(self.project(b))),
                Err(e) => Some(Err(e)),
            };
        }
        if let Some(b) = self.buf.pop_front() {
            return Some(Ok(self.project(b)));
        }
        match self.advance() {
            Ok(Some(b)) => Some(Ok(self.project(b))),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

impl Joined<'_> {
    /// `batch`'s `read` columns (one `NULL` column of its rows when none is read).
    pub(super) fn project(&self, batch: ResultBatch) -> ResultBatch {
        let n = batch.len();
        if self.out_pos.is_empty() {
            let mut c = Column::with_capacity(DataType::Bool, n);
            for _ in 0..n {
                c.push_null();
            }
            return ResultBatch::new(vec![c]);
        }
        let mut input = batch.into_columns();
        let mut cols = Vec::with_capacity(self.out_pos.len());
        for (i, &p) in self.out_pos.iter().enumerate() {
            cols.push(if self.out_pos[i + 1..].contains(&p) {
                input[p].clone()
            } else {
                std::mem::replace(&mut input[p], Column::empty(DataType::Bool))
            });
        }
        ResultBatch::new(cols)
    }

    /// The next joined batch: the deepest pending chunk is joined on one step at a time, so
    /// at most one bounded chunk a join is held besides the hashed sides.
    pub(super) fn advance(&mut self) -> Result<Option<ResultBatch>> {
        loop {
            let Some(top) = self.pending.last_mut() else {
                if !self.source_done {
                    let next_batch = match &mut self.source {
                        SourceRows::Rows(rows) => rows.next().transpose()?,
                        SourceRows::Batches(it) => it.next(),
                        SourceRows::Prefixed(first, rest) => match first.next() {
                            Some(b) => Some(b),
                            None => rest.next().transpose()?,
                        },
                        SourceRows::Empty => None,
                    };
                    if let Some(batch) = next_batch {
                        self.env.rc.check_cancel()?;
                        self.pending.push(Pending {
                            step: 0,
                            batch,
                            start: ProbeCursor::default(),
                        });
                        continue;
                    }
                    self.source_done = true;
                }
                loop {
                    if self.flush_step >= self.steps.len() {
                        return Ok(None);
                    }
                    let j = self.flush_step;
                    if !matches!(self.steps[j].kind, JoinKind::Right | JoinKind::Full) {
                        self.flush_step += 1;
                        self.flush_cursor = 0;
                        continue;
                    }
                    self.env.rc.check_cancel()?;
                    let Some(b) = unmatched_build_chunk(
                        self.env.rc,
                        &self.hashed[j],
                        &self.probe_types[j],
                        &mut self.flush_cursor,
                    )?
                    else {
                        self.flush_step += 1;
                        self.flush_cursor = 0;
                        continue;
                    };
                    let Some(b) = apply_after(&self.env, &self.steps[j], b)? else {
                        continue;
                    };
                    self.pending.push(Pending {
                        step: j + 1,
                        batch: b,
                        start: ProbeCursor::default(),
                    });
                    break;
                }
                continue;
            };
            let j = top.step;
            if j == self.steps.len() {
                let done = self.pending.pop().expect("a pending batch");
                return Ok(Some(done.batch));
            }
            if top.start.row >= top.batch.len() {
                self.pending.pop();
                continue;
            }
            let step = &self.steps[j];
            let Some(b) = probe_chunk(
                &self.env,
                step,
                &mut self.hashed[j],
                &top.batch,
                &mut top.start,
            )?
            else {
                continue;
            };
            let Some(b) = apply_after(&self.env, step, b)? else {
                continue;
            };
            self.pending.push(Pending {
                step: j + 1,
                batch: b,
                start: ProbeCursor::default(),
            });
        }
    }

    /// The window plan: the first table read in order a window at a time, each join reading
    /// its table by the window's keys, the window doubling until it yields the wanted rows
    /// or the table ends.
    pub(super) fn fill_window(&mut self) -> Result<()> {
        let Some((_, want)) = self.window else {
            return Ok(());
        };
        let (env, storage) = (self.env, self.storage);
        let leaves = &self.plan.leaves;
        let first = leaves[0]
            .ordered
            .as_ref()
            .expect("a window plan is ordered");
        let mut window = want.max(1);
        loop {
            let mut held = Reservation::new(env.rc);
            let mut read_batches = Vec::new();
            for rb in first.run_limited(env, storage, window)? {
                let rb = rb?;
                held.grow(columns_bytes(rb.columns(), rb.len()))?;
                read_batches.push(rb);
            }
            let read: usize = read_batches.iter().map(ResultBatch::len).sum();
            if read == 0 {
                return Ok(());
            }
            let (cols, _) = concat(read_batches, &leaves[0].carried_types());
            let mut batches = vec![ResultBatch::new(cols)];
            for (j, step) in self.steps.iter().enumerate() {
                let JoinKey::Slot(p0) = step.probe_keys[0] else {
                    unreachable!("window_keys requires slot probe key");
                };
                let BuildKey::Slot(b0) = step.build_keys[0] else {
                    unreachable!("window_keys requires slot build key");
                };
                let keys: Vec<&Column> = batches.iter().map(|b| &b.columns()[p0]).collect();
                let build_keys: Vec<JoinKey> = step
                    .build_keys
                    .iter()
                    .map(|k| k.to_join_key(&leaves[j + 1]))
                    .collect();
                let build = build_leaf(
                    env,
                    storage,
                    &leaves[j + 1],
                    &build_keys,
                    Some((b0, &keys)),
                    &mut held,
                )?;
                let mut h = Hashed::new(build, false, step.kind, &mut held)?;
                let mut next = Vec::new();
                for b in &batches {
                    probe(&env, step, &mut h, b, &mut |out| {
                        let out = match &step.after {
                            Some(f) => match filter_batch(out, f, &env)? {
                                Some(b) if !b.is_empty() => b,
                                _ => return Ok(()),
                            },
                            None => out,
                        };
                        held.grow(columns_bytes(out.columns(), out.len()))?;
                        next.push(out);
                        Ok(())
                    })?;
                }
                batches = next;
            }
            let rows: usize = batches.iter().map(ResultBatch::len).sum();
            if rows >= want || read < window {
                self.buf.extend(batches);
                self.held = held;
                return Ok(());
            }
            window = window.saturating_mul(2);
        }
    }
}

// ---------------------------------------------------------------------------
// Spilling Grace / partitioned hash join (`ADR-0080`)
// ---------------------------------------------------------------------------

pub(super) fn apply_after(
    env: &Env<'_>,
    step: &Step,
    b: ResultBatch,
) -> Result<Option<ResultBatch>> {
    match &step.after {
        Some(f) => match filter_batch(b, f, env)? {
            Some(b) if !b.is_empty() => Ok(Some(b)),
            _ => Ok(None),
        },
        None => Ok(Some(b)),
    }
}

pub(super) fn null_build_batch(probe: ResultBatch, build_types: &[DataType]) -> ResultBatch {
    let n = probe.len();
    let mut cols = probe.into_columns();
    cols.reserve(build_types.len());
    for &dt in build_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    ResultBatch::new(cols)
}

pub(super) fn null_probe_batch(probe_types: &[DataType], build: ResultBatch) -> ResultBatch {
    let n = build.len();
    let mut cols = Vec::with_capacity(probe_types.len() + build.columns().len());
    for &dt in probe_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    cols.extend(build.into_columns());
    ResultBatch::new(cols)
}

pub(super) use crate::spill::has_probe_headroom;

/// Emits up to [`CHUNK_PAIRS`] (and at most `OUT_BATCH_BYTES` estimated output) unmatched build
/// rows from `h` starting at `*cursor`, paired with NULL probe columns (`RIGHT` and `FULL` joins).
pub(super) fn unmatched_build_chunk(
    rc: &dyn rizzdb_core::ctx::Resources,
    h: &Hashed,
    probe_types: &[DataType],
    cursor: &mut usize,
) -> Result<Option<ResultBatch>> {
    let est_build_row = columns_bytes(&h.build.cols, h.build.len)
        .checked_div(h.build.len)
        .unwrap_or(0);
    let est_row_bytes = est_build_row
        .saturating_add(probe_types.len().saturating_mul(16))
        .max(16);
    let max_bytes = rc
        .remaining_bytes()
        .map_or(crate::spill::OUT_BATCH_BYTES, |rem| {
            crate::spill::OUT_BATCH_BYTES.min((rem / 2).max(est_row_bytes))
        });
    let row_cap = (max_bytes / est_row_bytes).clamp(1, CHUNK_PAIRS);
    let mut bi = Vec::new();
    let mut scanned = 0usize;
    while *cursor < h.build.len && bi.len() < row_cap {
        if (scanned & 0xff) == 0 {
            rc.check_cancel()?;
        }
        scanned += 1;
        let r = *cursor;
        *cursor += 1;
        if !bit_get(&h.matched, r) {
            bi.push(r);
        }
    }
    if bi.is_empty() {
        return Ok(None);
    }
    let n = bi.len();
    let mut held = Reservation::new(rc);
    let spine_bytes = n.saturating_mul(
        probe_types
            .len()
            .saturating_add(h.build.cols.len())
            .saturating_mul(16)
            .saturating_add(std::mem::size_of::<usize>()),
    );
    held.grow(spine_bytes)?;
    let mut cols = Vec::with_capacity(probe_types.len() + h.build.cols.len());
    for &dt in probe_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    for c in &h.build.cols {
        cols.push(c.gather(&bi));
    }
    Ok(Some(ResultBatch::new(cols)))
}

pub(super) fn extract_batch_key_non_null(
    key_cols: &[&Column],
    row: usize,
    out: &mut Vec<Value>,
) -> bool {
    out.clear();
    for col in key_cols {
        let v = col.get(row);
        if v == Value::Null {
            return false;
        }
        out.push(v);
    }
    true
}

pub(super) fn read_owned_spill_batch(
    reader: &mut rizzdb_txn::OwnedSpillReader,
    pending: &mut Option<Box<[Value]>>,
    types: &[DataType],
    rc: &dyn rizzdb_core::ctx::Resources,
) -> Result<Option<ResultBatch>> {
    let mut builder = crate::spill::MeteredBatchBuilder::new(types, rc);
    while !builder.is_full() {
        rc.check_cancel()?;
        let row = match pending.take() {
            Some(r) => r,
            None => match reader.next_row()? {
                Some(r) => r.into_boxed_slice(),
                None => break,
            },
        };
        if !builder.try_push_row(&row)? {
            *pending = Some(row);
            break;
        }
    }
    Ok(builder.finish())
}

pub(super) fn read_spill_batch(
    reader: &mut rizzdb_txn::SpillReader,
    pending: &mut Option<Box<[Value]>>,
    types: &[DataType],
    rc: &dyn rizzdb_core::ctx::Resources,
) -> Result<Option<ResultBatch>> {
    let mut builder = crate::spill::MeteredBatchBuilder::new(types, rc);
    while !builder.is_full() {
        rc.check_cancel()?;
        let row = match pending.take() {
            Some(r) => r,
            None => match reader.next_row()? {
                Some(r) => r.into_boxed_slice(),
                None => break,
            },
        };
        if !builder.try_push_row(&row)? {
            *pending = Some(row);
            break;
        }
    }
    Ok(builder.finish())
}

/// One join step in a spilling pipeline: runs in-memory if its build side fits, else runs
/// Grace / recursive hash-partitioned hash join with chunked block-nested-loop fallback for
/// skewed single-key or cross-join partitions (`ADR-0080`).
pub(super) enum GraceJoinStep<'a> {
    InMemory(Box<InMemoryJoinStep<'a>>),
    Spilled(Box<SpilledJoinState<'a>>),
}

// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(super) struct InMemoryJoinStep<'a> {
    pub(super) env: Env<'a>,
    pub(super) step: Step,
    pub(super) probe_types: Vec<DataType>,
    pub(super) hashed: Hashed,
    pub(super) _held: Reservation<'a>,
    pub(super) probe: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    pub(super) cur_batch: Option<(ResultBatch, ProbeCursor)>,
    pub(super) probe_done: bool,
    pub(super) unmatched_cursor: usize,
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(super) struct SpilledJoinState<'a> {
    pub(super) env: Env<'a>,
    pub(super) storage: &'a dyn Storage,
    pub(super) step: Step,
    pub(super) probe_types: Vec<DataType>,
    pub(super) build_types: Vec<DataType>,
    pub(super) build_key_pos: Vec<JoinKey>,
    /// `(build_sf, probe_sf, depth)`:
    /// - `(None, Some(psf), _)`: emit `psf` unmatched (`LEFT`/`FULL`/`ANTI`).
    /// - `(Some(bsf), None, _)`: emit `bsf` unmatched (`RIGHT`/`FULL`).
    /// - `(Some(bsf), Some(psf), depth)`: join both sides.
    pub(super) pending: Vec<(
        Option<rizzdb_txn::SpillFile>,
        Option<rizzdb_txn::SpillFile>,
        usize,
    )>,
    pub(super) active: Option<ActiveJoinPart<'a>>,
}

pub(super) struct HashedJoinPart<'a> {
    pub(super) hashed: Hashed,
    pub(super) _held: Reservation<'a>,
    pub(super) probe: rizzdb_txn::OwnedSpillReader,
    pub(super) pending_probe: Option<Box<[Value]>>,
    pub(super) cur_batch: Option<(ResultBatch, ProbeCursor)>,
    pub(super) probe_done: bool,
    pub(super) unmatched_cursor: usize,
}

pub(super) enum ActiveJoinPart<'a> {
    EmitUnmatched {
        probe: rizzdb_txn::OwnedSpillReader,
        pending: Option<Box<[Value]>>,
    },
    EmitUnmatchedBuild {
        build: rizzdb_txn::OwnedSpillReader,
        pending: Option<Box<[Value]>>,
    },
    Hashed(Box<HashedJoinPart<'a>>),
    ChunkedBnl(Box<ChunkedBnlPart<'a>>),
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(super) struct ChunkedBnlPart<'a> {
    /// Kept alive until `build_reader` finishes so Drop deletes the file only after reading.
    pub(super) _build_sf: rizzdb_txn::SpillFile,
    pub(super) build_reader: rizzdb_txn::SpillReader,
    pub(super) pending_build_rows: std::collections::VecDeque<Vec<Value>>,
    pub(super) probe_sf: rizzdb_txn::SpillFile,
    /// Current build chunk hashed in memory (`None` when loading next chunk or in unmatched pass).
    pub(super) chunk: Option<(Hashed, Reservation<'a>)>,
    /// While `Some(cursor)`, draining unmatched build rows of `chunk` (`RIGHT`/`FULL`).
    pub(super) chunk_unmatched_cursor: Option<usize>,
    pub(super) probe_reader: Option<rizzdb_txn::SpillReader>,
    pub(super) pending_probe: Option<Box<[Value]>>,
    pub(super) cur_batch: Option<(ResultBatch, ProbeCursor)>,
    /// 0-based probe row index of row 0 of `cur_batch` in `probe_sf`.
    pub(super) row_base: usize,
    /// Packed bitset of probe rows that matched at least one build row across chunks (used for
    /// `LEFT`, `FULL`, `SEMI`, and `ANTI`).
    pub(super) matched: Vec<u8>,
    pub(super) _matched_held: Reservation<'a>,
    /// True once all build chunks have been probed and we are emitting unmatched
    /// `LEFT`/`FULL`/`ANTI` rows.
    pub(super) unmatched_pass: bool,
    pub(super) done: bool,
}

#[inline]
pub(super) fn bit_get(bits: &[u8], idx: usize) -> bool {
    (bits[idx >> 3] & (1u8 << (idx & 7))) != 0
}

#[inline]
pub(super) fn bit_set(bits: &mut [u8], idx: usize) {
    bits[idx >> 3] |= 1u8 << (idx & 7);
}

// mem-bounded: metered explicitly through HashJoin build Reservation / spill
enum BuildAttempt<'a> {
    InMemory(Box<Hashed>),
    Spill {
        buffered: Vec<ResultBatch>,
        remaining: Box<crate::select::Rows<'a>>,
    },
    /// Non-volatile complex build child hit `MemoryBudgetExceeded` while buffered batches held RAM;
    /// caller drops all reservations and opens a fresh direct-to-spill scan.
    RestartSpill,
}

#[allow(clippy::too_many_arguments)]
fn try_build_in_memory_or_handoff<'a>(
    env: Env<'a>,
    storage: &'a dyn Storage,
    build_leaf_ref: &'a Leaf,
    build_types: &[DataType],
    build_key_pos: &[JoinKey],
    kind: JoinKind,
    build_volatile: bool,
    held: &mut Reservation<'a>,
) -> Result<BuildAttempt<'a>> {
    let initial_rem = env.rc.remaining_bytes();
    let mut rows = build_leaf_ref.plan().rows(env, storage)?;
    let mut buffered: Vec<ResultBatch> = Vec::new();
    let mut max_batch_bytes = 0usize;
    let mut need_spill = false;
    {
        let _spec = rizzdb_core::ctx::SpeculativeGuard::new(env.rc);
        loop {
            let next = match rows.next() {
                Some(Ok(rb)) => rb,
                Some(Err(Error::MemoryBudgetExceeded { .. })) if !build_volatile => {
                    return Ok(BuildAttempt::RestartSpill);
                }
                Some(Err(e)) => return Err(e),
                None => break,
            };
            if next.is_empty() {
                continue;
            }
            let bytes = columns_bytes(next.columns(), next.len());
            max_batch_bytes = max_batch_bytes.max(bytes);
            if !held.try_grow(bytes)? {
                buffered.push(next);
                need_spill = true;
                break;
            }
            buffered.push(next);
            let headroom = if build_volatile {
                max_batch_bytes
                    .saturating_mul(2)
                    .max(env.rc.scan_batch_headroom().saturating_mul(2))
                    .saturating_add(16 * 1024)
            } else {
                max_batch_bytes
                    .max(env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            };
            let volatile_half_cap =
                build_volatile && initial_rem.is_some_and(|init| held.bytes() > init / 2);
            if volatile_half_cap || env.rc.remaining_bytes().is_some_and(|rem| rem < headroom) {
                need_spill = true;
                break;
            }
        }
    }
    if need_spill {
        return Ok(BuildAttempt::Spill {
            buffered,
            remaining: Box::new(rows),
        });
    }
    let (cols, len) = concat(buffered, build_types);
    let build = match Build::try_new_or_cols(&env, cols, len, build_key_pos, held)? {
        std::result::Result::Ok(b) => b,
        std::result::Result::Err(cols) => {
            let buffered = if len > 0 {
                vec![ResultBatch::new(cols)]
            } else {
                Vec::new()
            };
            return Ok(BuildAttempt::Spill {
                buffered,
                remaining: Box::new(rows),
            });
        }
    };
    if build.len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi) {
        let hashed = Hashed::new(build, false, kind, held)?;
        return Ok(BuildAttempt::InMemory(Box::new(hashed)));
    }
    let hashed = match Hashed::try_new_or_build(build, false, kind, held)? {
        std::result::Result::Ok(h) => h,
        std::result::Result::Err(b) => {
            let buffered = if b.len > 0 {
                vec![ResultBatch::new(b.cols)]
            } else {
                Vec::new()
            };
            return Ok(BuildAttempt::Spill {
                buffered,
                remaining: Box::new(rows),
            });
        }
    };
    if has_probe_headroom(env.rc, crate::spill::ProbeSource::UpstreamScan) {
        return Ok(BuildAttempt::InMemory(Box::new(hashed)));
    }
    let len = hashed.build.len;
    let buffered = if len > 0 {
        vec![ResultBatch::new(hashed.build.cols)]
    } else {
        Vec::new()
    };
    Ok(BuildAttempt::Spill {
        buffered,
        remaining: Box::new(rows),
    })
}

fn append_batch_to_single_spill(
    sf: &mut rizzdb_txn::SpillFile,
    batch: &ResultBatch,
    rc: &dyn rizzdb_core::ctx::Resources,
) -> Result<()> {
    rc.check_cancel()?;
    for i in 0..batch.len() {
        let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
        sf.append_row(&row)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn partition_build_batch(
    batch: &ResultBatch,
    build_key_pos: &[JoinKey],
    env: &Env<'_>,
    keep_right: bool,
    null_build: &mut rizzdb_txn::SpillFile,
    build_parts: &mut [rizzdb_txn::SpillFile],
    key_buf: &mut Vec<Value>,
) -> Result<()> {
    env.rc.check_cancel()?;
    let pcount = build_parts.len();
    let key_cols = eval_join_keys(build_key_pos, batch, env)?;
    let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
    for i in 0..batch.len() {
        let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
        if !extract_batch_key_non_null(&key_refs, i, key_buf) {
            if keep_right {
                null_build.append_row(&row)?;
            }
            continue;
        }
        let p = crate::spill::partition_of(key_buf, 0, pcount);
        build_parts[p].append_row(&row)?;
    }
    Ok(())
}

impl<'a> GraceJoinStep<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        env: Env<'a>,
        storage: &'a dyn Storage,
        mut probe_iter: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        probe_types: Vec<DataType>,
        build_leaf_ref: &'a Leaf,
        build_types: Vec<DataType>,
        build_key_pos: Vec<JoinKey>,
        step: Step,
    ) -> Result<Self> {
        let build_volatile = build_leaf_ref.plan().calls(rizzdb_sql::VOLATILE_FUNC_NAMES);
        // Single-pass hybrid build (ADR-0080): try keeping this step's build side in memory using
        // one iterator; if memory or probe headroom runs out, flush the already-read batches to
        // spill partitions, free the reservation, and drain the exact same iterator without ever
        // re-executing volatile build leaves.
        let mut held = Reservation::new(env.rc);
        let (buffered_build, remaining_build): (Vec<ResultBatch>, Option<crate::select::Rows<'a>>) =
            match try_build_in_memory_or_handoff(
                env,
                storage,
                build_leaf_ref,
                &build_types,
                &build_key_pos,
                step.kind,
                build_volatile,
                &mut held,
            )? {
                BuildAttempt::InMemory(hashed) => {
                    let hashed = *hashed;
                    let empty_inner = hashed.build.len == 0
                        && matches!(step.kind, JoinKind::Inner | JoinKind::Semi);
                    return Ok(Self::InMemory(Box::new(InMemoryJoinStep {
                        env,
                        step,
                        probe_types,
                        hashed,
                        _held: held,
                        probe: if empty_inner {
                            Box::new(std::iter::empty())
                        } else {
                            probe_iter
                        },
                        cur_batch: None,
                        probe_done: empty_inner,
                        unmatched_cursor: 0,
                    })));
                }
                BuildAttempt::Spill {
                    buffered,
                    remaining,
                } => (buffered, Some(*remaining)),
                BuildAttempt::RestartSpill => {
                    drop(held);
                    held = Reservation::new(env.rc);
                    (Vec::new(), None)
                }
            };

        let keep_left = matches!(step.kind, JoinKind::Left | JoinKind::Full | JoinKind::Anti);
        let keep_right = matches!(step.kind, JoinKind::Right | JoinKind::Full);

        // Spill both build and probe sides.
        let mut pending = Vec::new();
        if build_key_pos.is_empty() {
            // Cross join or non-equijoin: single partition directly into chunked BNL.
            let mut bsf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            for batch in buffered_build {
                append_batch_to_single_spill(&mut bsf, &batch, env.rc)?;
            }
            // Free in-memory build reservation before draining remaining build batches.
            drop(held);
            let remaining = match remaining_build {
                Some(r) => r,
                None => build_leaf_ref.plan().rows(env, storage)?,
            };
            for batch in remaining {
                let batch = batch?;
                append_batch_to_single_spill(&mut bsf, &batch, env.rc)?;
            }
            bsf.finish_write()?;

            let mut psf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            for batch in &mut probe_iter {
                let batch = batch?;
                append_batch_to_single_spill(&mut psf, &batch, env.rc)?;
            }
            psf.finish_write()?;
            if !psf.is_empty() && !bsf.is_empty() {
                pending.push((Some(bsf), Some(psf), crate::spill::MAX_PARTITION_DEPTH));
            } else if !psf.is_empty() {
                if keep_left {
                    pending.push((None, Some(psf), crate::spill::MAX_PARTITION_DEPTH));
                }
            } else if !bsf.is_empty() && keep_right {
                pending.push((Some(bsf), None, crate::spill::MAX_PARTITION_DEPTH));
            }
        } else {
            let pcount = crate::spill::SPILL_PARTITIONS;
            let mut build_parts = crate::spill::create_partition_files(storage, pcount)
                .expect("spill support checked by caller");
            let mut probe_parts = crate::spill::create_partition_files(storage, pcount)
                .expect("spill support checked by caller");
            let mut null_probe = storage
                .create_spill_file()
                .expect("spill support checked by caller")
                .with_buffer_limit(crate::spill::PARTITION_WRITE_BUF);
            let mut null_build = storage
                .create_spill_file()
                .expect("spill support checked by caller")
                .with_buffer_limit(crate::spill::PARTITION_WRITE_BUF);
            let mut key_buf = Vec::with_capacity(build_key_pos.len());

            // 1. Flush already-read build batches, release memory reservation, then drain the
            //    remaining single-pass build iterator into partitions.
            for batch in buffered_build {
                partition_build_batch(
                    &batch,
                    &build_key_pos,
                    &env,
                    keep_right,
                    &mut null_build,
                    &mut build_parts,
                    &mut key_buf,
                )?;
            }
            drop(held);
            let remaining = match remaining_build {
                Some(r) => r,
                None => build_leaf_ref.plan().rows(env, storage)?,
            };
            for batch in remaining {
                let batch = batch?;
                partition_build_batch(
                    &batch,
                    &build_key_pos,
                    &env,
                    keep_right,
                    &mut null_build,
                    &mut build_parts,
                    &mut key_buf,
                )?;
            }
            null_build.finish_write()?;
            for bsf in &mut build_parts {
                bsf.finish_write()?;
            }

            // 2. Partition probe side (NULL-key probe rows emit unmatched for LEFT/FULL/ANTI only).
            for batch in &mut probe_iter {
                env.rc.check_cancel()?;
                let batch = batch?;
                let key_cols = eval_join_keys(&step.probe_keys, &batch, &env)?;
                let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                for i in 0..batch.len() {
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                    if !extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                        if keep_left {
                            null_probe.append_row(&row)?;
                        }
                        continue;
                    }
                    let p = crate::spill::partition_of(&key_buf, 0, pcount);
                    probe_parts[p].append_row(&row)?;
                }
            }

            null_probe.finish_write()?;
            if !null_probe.is_empty() {
                pending.push((None, Some(null_probe), 1));
            }
            if !null_build.is_empty() {
                pending.push((Some(null_build), None, 1));
            }
            for (bsf, mut psf) in build_parts.into_iter().zip(probe_parts) {
                psf.finish_write()?;
                if psf.is_empty() && bsf.is_empty() {
                    continue;
                }
                if psf.is_empty() {
                    if keep_right {
                        pending.push((Some(bsf), None, 1));
                    }
                    continue;
                }
                if bsf.is_empty() {
                    if keep_left {
                        pending.push((None, Some(psf), 1));
                    }
                    continue;
                }
                pending.push((Some(bsf), Some(psf), 1));
            }
            pending.reverse();
        }

        Ok(Self::Spilled(Box::new(SpilledJoinState {
            env,
            storage,
            step,
            probe_types,
            build_types,
            build_key_pos,
            pending,
            active: None,
        })))
    }
}

impl Iterator for GraceJoinStep<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::InMemory(mem) => {
                let InMemoryJoinStep {
                    env,
                    step,
                    probe_types,
                    hashed,
                    probe,
                    cur_batch,
                    probe_done,
                    unmatched_cursor,
                    ..
                } = mem.as_mut();
                loop {
                    if *probe_done {
                        if !matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                            return None;
                        }
                        if let Err(e) = env.rc.check_cancel() {
                            return Some(Err(e));
                        }
                        let b = match unmatched_build_chunk(
                            env.rc,
                            hashed,
                            probe_types,
                            unmatched_cursor,
                        ) {
                            Ok(Some(b)) => b,
                            Ok(None) => return None,
                            Err(e) => return Some(Err(e)),
                        };
                        match apply_after(env, step, b) {
                            Ok(Some(kept)) => return Some(Ok(kept)),
                            Ok(None) => continue,
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    if cur_batch.is_none() {
                        match probe.next() {
                            Some(Ok(b)) => *cur_batch = Some((b, ProbeCursor::default())),
                            Some(Err(e)) => return Some(Err(e)),
                            None => {
                                *probe_done = true;
                                continue;
                            }
                        }
                    }
                    let (b, start) = cur_batch.as_mut().expect("loaded above");
                    if start.row >= b.len() {
                        *cur_batch = None;
                        continue;
                    }
                    match probe_chunk(env, step, hashed, b, start) {
                        Ok(Some(out)) => match apply_after(env, step, out) {
                            Ok(Some(kept)) => return Some(Ok(kept)),
                            Ok(None) => {}
                            Err(e) => return Some(Err(e)),
                        },
                        Ok(None) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
            }
            Self::Spilled(st) => st.next_batch().transpose(),
        }
    }
}

impl<'a> SpilledJoinState<'a> {
    pub(super) fn try_load_build(
        &self,
        bsf: &rizzdb_txn::SpillFile,
    ) -> Result<Option<(Hashed, Reservation<'a>)>> {
        let initial_rem = self.env.rc.remaining_bytes();
        let mut held = Reservation::new(self.env.rc);
        let mut batches = Vec::new();
        let mut reader = bsf.reader()?;
        let mut pending = None;
        loop {
            let next = {
                let _spec = rizzdb_core::ctx::SpeculativeGuard::new(self.env.rc);
                read_spill_batch(&mut reader, &mut pending, &self.build_types, self.env.rc)
            };
            let rb = match next {
                Ok(Some(rb)) => rb,
                Ok(None) => break,
                Err(Error::MemoryBudgetExceeded { .. }) => return Ok(None),
                Err(e) => return Err(e),
            };
            self.env.rc.check_cancel()?;
            if !held.try_grow(columns_bytes(rb.columns(), rb.len()))? {
                return Ok(None);
            }
            batches.push(rb);
        }
        let (cols, len) = concat(batches, &self.build_types);
        let Some(build) = Build::try_new(&self.env, cols, len, &self.build_key_pos, &mut held)?
        else {
            return Ok(None);
        };
        let Some(hashed) = Hashed::try_new(build, false, self.step.kind, &mut held)? else {
            return Ok(None);
        };
        if !has_probe_headroom(
            self.env.rc,
            crate::spill::ProbeSource::SpillPartition { initial_rem },
        ) {
            return Ok(None);
        }
        Ok(Some((hashed, held)))
    }

    pub(super) fn open_next_partition(&mut self) -> Result<bool> {
        while let Some((build_opt, probe_opt, depth)) = self.pending.pop() {
            self.env.rc.check_cancel()?;
            let (bsf, psf) = match (build_opt, probe_opt) {
                (None, Some(psf)) => {
                    self.active = Some(ActiveJoinPart::EmitUnmatched {
                        probe: psf.into_reader()?,
                        pending: None,
                    });
                    return Ok(true);
                }
                (Some(bsf), None) => {
                    self.active = Some(ActiveJoinPart::EmitUnmatchedBuild {
                        build: bsf.into_reader()?,
                        pending: None,
                    });
                    return Ok(true);
                }
                (None, None) => continue,
                (Some(bsf), Some(psf)) => (bsf, psf),
            };
            if depth < crate::spill::MAX_PARTITION_DEPTH
                && let Some((hashed, held)) = self.try_load_build(&bsf)?
            {
                drop(bsf);
                self.active = Some(ActiveJoinPart::Hashed(Box::new(HashedJoinPart {
                    hashed,
                    _held: held,
                    probe: psf.into_reader()?,
                    pending_probe: None,
                    cur_batch: None,
                    probe_done: false,
                    unmatched_cursor: 0,
                })));
                return Ok(true);
            }
            if depth < crate::spill::MAX_PARTITION_DEPTH && !self.build_key_pos.is_empty() {
                // Re-partition both sides with the next hash seed.
                let seed = depth as u64;
                let pcount = crate::spill::SPILL_PARTITIONS;
                let mut bparts = crate::spill::create_partition_files(self.storage, pcount)
                    .expect("spill support checked");
                let mut pparts = crate::spill::create_partition_files(self.storage, pcount)
                    .expect("spill support checked");
                let mut key_buf = Vec::with_capacity(self.build_key_pos.len());
                {
                    let mut br = bsf.into_reader()?;
                    let mut pending = None;
                    while let Some(batch) = read_owned_spill_batch(
                        &mut br,
                        &mut pending,
                        &self.build_types,
                        self.env.rc,
                    )? {
                        self.env.rc.check_cancel()?;
                        let key_cols = eval_join_keys(&self.build_key_pos, &batch, &self.env)?;
                        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                        for i in 0..batch.len() {
                            if extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                                let row: Vec<Value> =
                                    batch.columns().iter().map(|c| c.get(i)).collect();
                                let p = crate::spill::partition_of(&key_buf, seed, pcount);
                                bparts[p].append_row(&row)?;
                            }
                        }
                    }
                }
                for bsub in &mut bparts {
                    bsub.finish_write()?;
                }
                {
                    let mut pr = psf.into_reader()?;
                    let mut pending = None;
                    while let Some(batch) = read_owned_spill_batch(
                        &mut pr,
                        &mut pending,
                        &self.probe_types,
                        self.env.rc,
                    )? {
                        self.env.rc.check_cancel()?;
                        let key_cols = eval_join_keys(&self.step.probe_keys, &batch, &self.env)?;
                        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                        for i in 0..batch.len() {
                            if extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                                let row: Vec<Value> =
                                    batch.columns().iter().map(|c| c.get(i)).collect();
                                let p = crate::spill::partition_of(&key_buf, seed, pcount);
                                pparts[p].append_row(&row)?;
                            }
                        }
                    }
                }
                let keep_left = matches!(
                    self.step.kind,
                    JoinKind::Left | JoinKind::Full | JoinKind::Anti
                );
                let keep_right = matches!(self.step.kind, JoinKind::Right | JoinKind::Full);
                let mut sub = Vec::new();
                let mut non_empty_builds = 0usize;
                for (bsub, mut psub) in bparts.into_iter().zip(pparts) {
                    psub.finish_write()?;
                    if !bsub.is_empty() {
                        non_empty_builds += 1;
                    }
                    if psub.is_empty() && bsub.is_empty() {
                        continue;
                    }
                    if psub.is_empty() {
                        if keep_right {
                            sub.push((Some(bsub), None, depth + 1));
                        }
                        continue;
                    }
                    if bsub.is_empty() {
                        if keep_left {
                            sub.push((None, Some(psub), depth + 1));
                        }
                        continue;
                    }
                    sub.push((Some(bsub), Some(psub), depth + 1));
                }
                if non_empty_builds == 1 {
                    for entry in &mut sub {
                        if entry.0.is_some() && entry.1.is_some() {
                            entry.2 = crate::spill::MAX_PARTITION_DEPTH;
                        }
                    }
                }
                sub.reverse();
                self.pending.extend(sub);
                continue;
            }
            // Skewed single-key or cross-join partition: run chunked block-nested-loop join.
            let build_reader = bsf.reader()?;
            let mut matched_held = Reservation::new(self.env.rc);
            let matched = if matches!(
                self.step.kind,
                JoinKind::Left | JoinKind::Full | JoinKind::Semi | JoinKind::Anti
            ) {
                let n_probe = usize::try_from(psf.row_count()).unwrap_or(usize::MAX);
                let byte_len = n_probe.div_ceil(8);
                matched_held.grow(byte_len)?;
                vec![0u8; byte_len]
            } else {
                Vec::new()
            };
            self.active = Some(ActiveJoinPart::ChunkedBnl(Box::new(ChunkedBnlPart {
                _build_sf: bsf,
                build_reader,
                pending_build_rows: std::collections::VecDeque::new(),
                probe_sf: psf,
                chunk: None,
                chunk_unmatched_cursor: None,
                probe_reader: None,
                pending_probe: None,
                cur_batch: None,
                row_base: 0,
                matched,
                _matched_held: matched_held,
                unmatched_pass: false,
                done: false,
            })));
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        loop {
            self.env.rc.check_cancel()?;
            if self.active.is_none() && !self.open_next_partition()? {
                return Ok(None);
            }
            let finished = match self.active.as_mut().expect("opened above") {
                ActiveJoinPart::EmitUnmatched { probe, pending } => {
                    match read_owned_spill_batch(probe, pending, &self.probe_types, self.env.rc)? {
                        Some(pb) => {
                            let joined = null_build_batch(pb, &self.build_types);
                            if let Some(kept) = apply_after(&self.env, &self.step, joined)? {
                                return Ok(Some(kept));
                            }
                            false
                        }
                        None => true,
                    }
                }
                ActiveJoinPart::EmitUnmatchedBuild { build, pending } => {
                    match read_owned_spill_batch(build, pending, &self.build_types, self.env.rc)? {
                        Some(bb) => {
                            let joined = null_probe_batch(&self.probe_types, bb);
                            if let Some(kept) = apply_after(&self.env, &self.step, joined)? {
                                return Ok(Some(kept));
                            }
                            false
                        }
                        None => true,
                    }
                }
                ActiveJoinPart::Hashed(part) => {
                    let HashedJoinPart {
                        hashed,
                        probe,
                        pending_probe,
                        cur_batch,
                        probe_done,
                        unmatched_cursor,
                        ..
                    } = part.as_mut();
                    if *probe_done {
                        if !matches!(self.step.kind, JoinKind::Right | JoinKind::Full) {
                            true
                        } else if let Some(out) = unmatched_build_chunk(
                            self.env.rc,
                            hashed,
                            &self.probe_types,
                            unmatched_cursor,
                        )? {
                            if let Some(kept) = apply_after(&self.env, &self.step, out)? {
                                return Ok(Some(kept));
                            }
                            false
                        } else {
                            true
                        }
                    } else {
                        if cur_batch.is_none() {
                            match read_owned_spill_batch(
                                probe,
                                pending_probe,
                                &self.probe_types,
                                self.env.rc,
                            )? {
                                Some(pb) => *cur_batch = Some((pb, ProbeCursor::default())),
                                None => {
                                    *probe_done = true;
                                    continue;
                                }
                            }
                        }
                        let (pb, start) = cur_batch.as_mut().expect("loaded above");
                        if start.row >= pb.len() {
                            *cur_batch = None;
                            false
                        } else if let Some(out) =
                            probe_chunk(&self.env, &self.step, hashed, pb, start)?
                        {
                            if let Some(kept) = apply_after(&self.env, &self.step, out)? {
                                return Ok(Some(kept));
                            }
                            false
                        } else {
                            false
                        }
                    }
                }
                ActiveJoinPart::ChunkedBnl(bnl) => {
                    match next_bnl_batch(
                        &self.env,
                        &self.step,
                        &self.probe_types,
                        &self.build_types,
                        &self.build_key_pos,
                        bnl,
                    )? {
                        Some(b) => return Ok(Some(b)),
                        None => bnl.done,
                    }
                }
            };
            if finished {
                self.active = None;
            }
        }
    }
}

/// Reads the next memory-bounded build chunk from `bnl.build_reader` into a `Build`, reserving
/// at most half of remaining budget (or at least 1 row) so `KeyTable` and probe buffers fit.
/// If exact `columns_bytes` + `Build` + `Hashed` still exceeds budget with multiple rows, halves
/// the chunk and pushes the tail back onto `bnl.pending_build_rows` in original order.
pub(super) fn load_next_bnl_chunk<'a>(
    env: &Env<'a>,
    kind: JoinKind,
    build_types: &[DataType],
    build_key_pos: &[JoinKey],
    bnl: &mut ChunkedBnlPart<'a>,
) -> Result<bool> {
    bnl.chunk = None;
    bnl.chunk_unmatched_cursor = None;
    let mut held = Reservation::new(env.rc);
    let mut rows = Vec::new();
    let target_cap = env
        .rc
        .remaining_bytes()
        .map_or(4 * 1024 * 1024, |rem| (rem / 2).max(1));
    let mut chunk_bytes = 0usize;
    loop {
        let next = match bnl.pending_build_rows.pop_front() {
            Some(r) => Some(r),
            None => bnl.build_reader.next_row()?,
        };
        let Some(row) = next else {
            break;
        };
        env.rc.check_cancel()?;
        // Reserve conservatively (2× row estimate) to leave headroom for `KeyTable` slots.
        let est = crate::spill::row_bytes(&row).saturating_mul(2);
        if !rows.is_empty()
            && (chunk_bytes.saturating_add(est) > target_cap || !held.try_grow(est)?)
        {
            bnl.pending_build_rows.push_front(row);
            break;
        }
        if rows.is_empty() {
            held.grow(crate::spill::row_bytes(&row))?;
        }
        chunk_bytes = chunk_bytes.saturating_add(est);
        rows.push(row);
        if chunk_bytes >= target_cap {
            break;
        }
    }
    if rows.is_empty() {
        return Ok(false);
    }
    let (hashed, held) = loop {
        held.clear();
        let batch = crate::spill::rows_to_batch(&rows, build_types);
        let len = batch.len();
        let cols = batch.into_columns();
        let col_bytes = columns_bytes(&cols, len);
        let can_halve = rows.len() > 1;
        let attempt: Result<Hashed> = if can_halve {
            let _spec = rizzdb_core::ctx::SpeculativeGuard::new(env.rc);
            (|| -> Result<Hashed> {
                held.grow(col_bytes)?;
                let build = Build::new(env, cols, len, build_key_pos, &mut held)?;
                Hashed::new(build, false, kind, &mut held)
            })()
        } else {
            held.grow(col_bytes)?;
            let build = Build::new(env, cols, len, build_key_pos, &mut held)?;
            Hashed::new(build, false, kind, &mut held)
        };
        match attempt {
            Ok(hashed) => break (hashed, held),
            Err(Error::MemoryBudgetExceeded { .. }) if can_halve => {
                held.clear();
                let mid = rows.len() / 2;
                for row in rows.drain(mid..).rev() {
                    bnl.pending_build_rows.push_front(row);
                }
            }
            Err(e) => return Err(e),
        }
    };
    bnl.chunk = Some((hashed, held));
    bnl.probe_reader = Some(bnl.probe_sf.reader()?);
    bnl.pending_probe = None;
    bnl.cur_batch = None;
    bnl.row_base = 0;
    Ok(true)
}

pub(super) fn next_bnl_batch<'a>(
    env: &Env<'a>,
    step: &Step,
    probe_types: &[DataType],
    build_types: &[DataType],
    build_key_pos: &[JoinKey],
    bnl: &mut ChunkedBnlPart<'a>,
) -> Result<Option<ResultBatch>> {
    loop {
        env.rc.check_cancel()?;
        if bnl.done {
            return Ok(None);
        }
        if let Some(cursor) = &mut bnl.chunk_unmatched_cursor {
            let (hashed, _) = bnl.chunk.as_ref().expect("chunk live while flushing");
            if let Some(out) = unmatched_build_chunk(env.rc, hashed, probe_types, cursor)? {
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
                continue;
            }
            bnl.chunk = None;
            bnl.chunk_unmatched_cursor = None;
            bnl.probe_reader = None;
            bnl.pending_probe = None;
            continue;
        }
        if bnl.unmatched_pass {
            let Some(pr) = bnl.probe_reader.as_mut() else {
                bnl.done = true;
                return Ok(None);
            };
            let Some(pb) = read_spill_batch(pr, &mut bnl.pending_probe, probe_types, env.rc)?
            else {
                bnl.done = true;
                return Ok(None);
            };
            let base = bnl.row_base;
            bnl.row_base += pb.len();
            let mut keep_pi = Vec::new();
            for i in 0..pb.len() {
                if !bit_get(&bnl.matched, base + i) {
                    keep_pi.push(i);
                }
            }
            if keep_pi.is_empty() {
                continue;
            }
            let unmatched_probe =
                ResultBatch::new(pb.columns().iter().map(|c| c.gather(&keep_pi)).collect());
            let out = null_build_batch(unmatched_probe, build_types);
            if let Some(kept) = apply_after(env, step, out)? {
                return Ok(Some(kept));
            }
            continue;
        }

        if bnl.chunk.is_none()
            && !load_next_bnl_chunk(env, step.kind, build_types, build_key_pos, bnl)?
        {
            if matches!(step.kind, JoinKind::Left | JoinKind::Full | JoinKind::Anti) {
                bnl.unmatched_pass = true;
                bnl.probe_reader = Some(bnl.probe_sf.reader()?);
                bnl.pending_probe = None;
                bnl.row_base = 0;
                continue;
            }
            bnl.done = true;
            return Ok(None);
        }

        if bnl.cur_batch.is_none() {
            let pr = bnl.probe_reader.as_mut().expect("opened with chunk");
            match read_spill_batch(pr, &mut bnl.pending_probe, probe_types, env.rc)? {
                Some(pb) => {
                    bnl.cur_batch = Some((pb, ProbeCursor::default()));
                }
                None => {
                    // Finished probing this build chunk: flush unmatched build rows if needed,
                    // then advance to next build chunk.
                    if matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                        bnl.chunk_unmatched_cursor = Some(0);
                    } else {
                        bnl.chunk = None;
                        bnl.probe_reader = None;
                        bnl.pending_probe = None;
                    }
                    continue;
                }
            }
        }

        let (hashed, _) = bnl.chunk.as_mut().expect("loaded above");
        let (pb, cursor) = bnl.cur_batch.as_mut().expect("loaded above");
        if cursor.row >= pb.len() {
            bnl.row_base += pb.len();
            bnl.cur_batch = None;
            continue;
        }

        if step.kind == JoinKind::Inner {
            if let Some(out) = probe_chunk(env, step, hashed, pb, cursor)?
                && let Some(kept) = apply_after(env, step, out)?
            {
                return Ok(Some(kept));
            }
            continue;
        }

        // `LEFT`, `RIGHT`, `FULL`, `SEMI`, `ANTI` across multiple build chunks: find bounded
        // matching pairs via `collect_probe_pairs`, filter by `step.residual`, update probe/build
        // `matched` bitsets, and emit matched pairs (`LEFT`/`RIGHT`/`FULL`) or first-time
        // matching probe rows (`SEMI`).
        let key_cols = eval_join_keys(&step.probe_keys, pb, env)?;
        let keys: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
        let mut prober = Prober::new(&hashed.build.table, keys);
        let pair_cap = effective_chunk_pairs(env, hashed, pb);
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let mut pi = Vec::new();
        let mut bi = Vec::new();
        let _ = collect_probe_pairs(
            env,
            &mut prober,
            pb.len(),
            cursor,
            pair_cap,
            &mut held,
            &mut pi,
            &mut bi,
        )?;
        env.rc.check_cancel()?;
        keep_residual(env, step, hashed, pb, &mut pi, &mut bi)?;
        if pi.is_empty() {
            continue;
        }
        match step.kind {
            JoinKind::Left => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if metered {
                    held.grow(columns_bytes(out.columns(), out.len()))?;
                }
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Right => {
                for &b_idx in &bi {
                    bit_set(&mut hashed.matched, b_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if metered {
                    held.grow(columns_bytes(out.columns(), out.len()))?;
                }
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Full => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
                for &b_idx in &bi {
                    bit_set(&mut hashed.matched, b_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if metered {
                    held.grow(columns_bytes(out.columns(), out.len()))?;
                }
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Semi => {
                let mut emit_pi = Vec::new();
                for &p_idx in &pi {
                    let g_idx = bnl.row_base + p_idx;
                    if !bit_get(&bnl.matched, g_idx) {
                        bit_set(&mut bnl.matched, g_idx);
                        emit_pi.push(p_idx);
                    }
                }
                if !emit_pi.is_empty() {
                    if metered {
                        held.grow(
                            emit_pi
                                .len()
                                .saturating_mul(2 * std::mem::size_of::<usize>()),
                        )?;
                    }
                    let none_bi = vec![NONE; emit_pi.len()];
                    let out = ResultBatch::new(pair_columns(hashed, pb, &emit_pi, &none_bi));
                    if metered {
                        held.grow(columns_bytes(out.columns(), out.len()))?;
                    }
                    if let Some(kept) = apply_after(env, step, out)? {
                        return Ok(Some(kept));
                    }
                }
            }
            JoinKind::Anti => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
            }
            JoinKind::Inner => unreachable!("handled above"),
        }
    }
}
