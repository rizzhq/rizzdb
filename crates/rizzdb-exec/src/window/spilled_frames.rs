//! General two-cursor streaming evaluator for spilled window frames (`ROWS`, `GROUPS`, `RANGE`)
//! over external [`SpillFile`] partitions (`docs/internals/query-execution.md`).
//!
//! Computes exact monotonic half-open frame bounds `[lo, hi)` in $O(1)$ RAM via sequential
//! [`SpillReader`] cursors, then drives:
//! - $O(1)$-RAM `FIRST_VALUE`, `LAST_VALUE`, and constant-index `NTH_VALUE`;
//! - $O(1)$-RAM invertible aggregates (`COUNT`, integer `SUM`/`AVG`);
//! - `Reservation`-bounded `MonotonicDeque` (`MIN`/`MAX`);
//! - `Reservation`-bounded ring-buffer folding for non-invertible aggregates (`Decimal`/`Float64`
//!   `SUM`/`AVG`, `STRING_AGG`, `ARRAY_AGG`, `BOOL_AND`, `BOOL_OR`).

use std::cmp::Ordering;
use std::collections::VecDeque;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::{Error, Result, Value};
use rizzdb_sql::{WindowFrame, WindowFrameBound, WindowFrameUnits, WindowFunc};
use rizzdb_txn::{SpillFile, SpillReader, SpillSegment};

use crate::agg::AggState;
use crate::expr::{self, Env};

use super::WindowCall;
use super::eval::eval_agg_arg;
use super::frame::{
    compare_cand_to_bound, const_nonneg_int_offset, const_range_offset, const_signed_int_offset,
    keys_equal, validate_range_key_offset,
};
use super::sliding::{InvertibleAgg, MonotonicDeque};

/// Constant integer offset bound for `ROWS` / `GROUPS` frames.
#[derive(Clone, Copy)]
pub(crate) enum IntBound {
    UnboundedPreceding,
    Preceding(usize),
    CurrentRow,
    Following(usize),
    UnboundedFollowing,
}

impl IntBound {
    fn from_frame_bound(b: &WindowFrameBound, env: &Env<'_>) -> Result<Option<Self>> {
        Ok(match b {
            WindowFrameBound::UnboundedPreceding => Some(Self::UnboundedPreceding),
            WindowFrameBound::CurrentRow => Some(Self::CurrentRow),
            WindowFrameBound::UnboundedFollowing => Some(Self::UnboundedFollowing),
            WindowFrameBound::Preceding(e) => const_nonneg_int_offset(e, env)?.map(Self::Preceding),
            WindowFrameBound::Following(e) => const_nonneg_int_offset(e, env)?.map(Self::Following),
        })
    }

    pub(crate) fn eval(self, cur: isize, last: isize) -> isize {
        match self {
            Self::UnboundedPreceding => 0,
            Self::CurrentRow => cur,
            Self::UnboundedFollowing => last,
            Self::Preceding(k) => cur.saturating_sub(isize::try_from(k).unwrap_or(isize::MAX / 2)),
            Self::Following(k) => cur.saturating_add(isize::try_from(k).unwrap_or(isize::MAX / 2)),
        }
    }
}

/// Constant value offset bound for `RANGE` frames.
#[derive(Clone)]
enum RangeBound {
    UnboundedPreceding,
    Preceding(Value),
    CurrentRow,
    Following(Value),
    UnboundedFollowing,
}

impl RangeBound {
    fn from_frame_bound(b: &WindowFrameBound, env: &Env<'_>) -> Result<Option<Self>> {
        Ok(match b {
            WindowFrameBound::UnboundedPreceding => Some(Self::UnboundedPreceding),
            WindowFrameBound::CurrentRow => Some(Self::CurrentRow),
            WindowFrameBound::UnboundedFollowing => Some(Self::UnboundedFollowing),
            WindowFrameBound::Preceding(e) => const_range_offset(e, env)?.map(Self::Preceding),
            WindowFrameBound::Following(e) => const_range_offset(e, env)?.map(Self::Following),
        })
    }
}

/// `(group_id, peer_start, peer_end_exclusive, order_key)` produced by [`PeerCursor`].
type PeerGroup = (usize, usize, usize, Box<[Value]>);

/// Sequential peer-group cursor over a sorted partition [`SpillFile`] ($O(1)$ RAM).
struct PeerCursor {
    reader: SpillReader,
    base_width: usize,
    has_order: bool,
    next_rec: Option<Box<[Value]>>,
    next_idx: usize,
    cur: Option<PeerGroup>,
}

impl PeerCursor {
    fn new(part_file: &SpillSegment, base_width: usize, has_order: bool) -> Result<Self> {
        let mut reader = part_file.reader()?;
        let next_rec = reader.next_row()?.map(Vec::into_boxed_slice);
        Ok(Self {
            reader,
            base_width,
            has_order,
            next_rec,
            next_idx: 0,
            cur: None,
        })
    }

    fn next_group(&mut self, env: &Env<'_>) -> Result<Option<PeerGroup>> {
        let Some(first) = self.next_rec.take() else {
            self.cur = None;
            return Ok(None);
        };
        let ps = self.next_idx;
        let okey: Box<[Value]> = first[self.base_width..].to_vec().into_boxed_slice();
        self.next_idx += 1;
        let mut pe = self.next_idx;
        while let Some(rec) = self.reader.next_row()? {
            if pe.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if !self.has_order || keys_equal(&okey, &rec[self.base_width..]) {
                self.next_idx += 1;
                pe = self.next_idx;
            } else {
                self.next_rec = Some(rec.into_boxed_slice());
                break;
            }
        }
        let gid = self.cur.as_ref().map_or(0, |(g, _, _, _)| g + 1);
        self.cur = Some((gid, ps, pe, okey.clone()));
        Ok(Some((gid, ps, pe, okey)))
    }

    /// Advances sequentially until group `target_g` (or EOF) and returns `Some((ps, pe))`.
    fn advance_to(&mut self, target_g: usize, env: &Env<'_>) -> Result<Option<(usize, usize)>> {
        loop {
            if let Some((gid, ps, pe, _)) = &self.cur {
                if *gid == target_g {
                    return Ok(Some((*ps, *pe)));
                }
                if *gid > target_g {
                    return Ok(None);
                }
            }
            if self.next_group(env)?.is_none() {
                return Ok(None);
            }
        }
    }
}

/// Sequential `ORDER BY` key cursor over `[non_null_lo..non_null_hi)` in a spilled partition.
struct RangeKeyCursor {
    reader: SpillReader,
    key_col: usize,
    pos: usize,
    limit: usize,
    cur_key: Option<Value>,
}

impl RangeKeyCursor {
    fn new(
        part_file: &SpillSegment,
        base_width: usize,
        non_null_lo: usize,
        non_null_hi: usize,
        env: &Env<'_>,
    ) -> Result<Self> {
        let mut reader = part_file.reader()?;
        let mut pos = 0usize;
        while pos < non_null_lo {
            if pos.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if reader.next_row()?.is_none() {
                break;
            }
            pos += 1;
        }
        let cur_key = if pos < non_null_hi {
            reader.next_row()?.map(|r| r[base_width].clone())
        } else {
            None
        };
        Ok(Self {
            reader,
            key_col: base_width,
            pos,
            limit: non_null_hi,
            cur_key,
        })
    }

    fn advance_while(
        &mut self,
        cur: &Value,
        off: &Value,
        preceding: bool,
        is_desc: bool,
        stop_on_ge: bool,
        env: &Env<'_>,
    ) -> Result<usize> {
        validate_range_key_offset(cur, off)?;
        while let Some(cand) = self.cur_key.as_ref() {
            if self.pos.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let cmp =
                compare_cand_to_bound(cand, cur, off, preceding, is_desc, env.rc.time_zone())?;
            let should_advance = if stop_on_ge {
                cmp == Ordering::Less
            } else {
                cmp != Ordering::Greater
            };
            if !should_advance {
                break;
            }
            self.pos += 1;
            self.cur_key = if self.pos < self.limit {
                self.reader.next_row()?.map(|r| r[self.key_col].clone())
            } else {
                None
            };
        }
        Ok(self.pos)
    }
}

/// Monotonic half-open `[lo, hi)` frame-bounds stream over a spilled partition ($O(1)$ RAM).
enum FrameBoundsStream {
    Rows {
        m: usize,
        idx: usize,
        start: IntBound,
        end: IntBound,
    },
    Groups {
        m: usize,
        ng: usize,
        cur_pc: PeerCursor,
        start_pc: PeerCursor,
        end_pc: PeerCursor,
        start: IntBound,
        end: IntBound,
        pending_frame: Option<(usize, usize)>,
        pending_rem: usize,
    },
    Range {
        m: usize,
        is_desc: bool,
        cur_pc: PeerCursor,
        lo_cur: Option<RangeKeyCursor>,
        hi_cur: Option<RangeKeyCursor>,
        start: RangeBound,
        end: RangeBound,
        pending_frame: Option<(usize, usize)>,
        pending_rem: usize,
    },
}

impl FrameBoundsStream {
    fn try_new(
        frame: &WindowFrame,
        part_file: &SpillSegment,
        base_width: usize,
        has_order: bool,
        is_desc: bool,
        env: &Env<'_>,
    ) -> Result<Option<Self>> {
        let m = part_file.row_count() as usize;
        match frame.units {
            WindowFrameUnits::Rows => {
                let (Some(start), Some(end)) = (
                    IntBound::from_frame_bound(&frame.start, env)?,
                    IntBound::from_frame_bound(&frame.end, env)?,
                ) else {
                    return Ok(None);
                };
                Ok(Some(Self::Rows {
                    m,
                    idx: 0,
                    start,
                    end,
                }))
            }
            WindowFrameUnits::Groups => {
                let (Some(start), Some(end)) = (
                    IntBound::from_frame_bound(&frame.start, env)?,
                    IntBound::from_frame_bound(&frame.end, env)?,
                ) else {
                    return Ok(None);
                };
                // Count total peer groups in one O(1)-RAM pass so `UNBOUNDED FOLLOWING` and
                // clamped `end_g` match `frame.rs::groups_bounds` exactly.
                let mut counter = PeerCursor::new(part_file, base_width, has_order)?;
                let mut ng = 0usize;
                while counter.next_group(env)?.is_some() {
                    ng += 1;
                }
                Ok(Some(Self::Groups {
                    m,
                    ng,
                    cur_pc: PeerCursor::new(part_file, base_width, has_order)?,
                    start_pc: PeerCursor::new(part_file, base_width, has_order)?,
                    end_pc: PeerCursor::new(part_file, base_width, has_order)?,
                    start,
                    end,
                    pending_frame: None,
                    pending_rem: 0,
                }))
            }
            WindowFrameUnits::Range => {
                let (Some(start), Some(end)) = (
                    RangeBound::from_frame_bound(&frame.start, env)?,
                    RangeBound::from_frame_bound(&frame.end, env)?,
                ) else {
                    return Ok(None);
                };
                let needs_lo = matches!(start, RangeBound::Preceding(_) | RangeBound::Following(_));
                let needs_hi = matches!(end, RangeBound::Preceding(_) | RangeBound::Following(_));
                let (lo_cur, hi_cur) = if needs_lo || needs_hi {
                    if !has_order {
                        return Ok(None);
                    }
                    let (nn_lo, nn_hi) = scan_non_null_range(part_file, base_width, env)?;
                    let lo = if needs_lo {
                        Some(RangeKeyCursor::new(
                            part_file, base_width, nn_lo, nn_hi, env,
                        )?)
                    } else {
                        None
                    };
                    let hi = if needs_hi {
                        Some(RangeKeyCursor::new(
                            part_file, base_width, nn_lo, nn_hi, env,
                        )?)
                    } else {
                        None
                    };
                    (lo, hi)
                } else {
                    (None, None)
                };
                Ok(Some(Self::Range {
                    m,
                    is_desc,
                    cur_pc: PeerCursor::new(part_file, base_width, has_order)?,
                    lo_cur,
                    hi_cur,
                    start,
                    end,
                    pending_frame: None,
                    pending_rem: 0,
                }))
            }
        }
    }

    /// Returns `Ok(Some(frame_range))` for the next row (`None` inside means empty frame), or
    /// `Ok(None)` after all `m` rows have been yielded.
    fn next_frame(&mut self, env: &Env<'_>) -> Result<Option<Option<(usize, usize)>>> {
        match self {
            Self::Rows { m, idx, start, end } => {
                if *idx >= *m {
                    return Ok(None);
                }
                let i = *idx;
                *idx += 1;
                let last = (*m as isize) - 1;
                let fs = start.eval(i as isize, last).max(0);
                let fe = end.eval(i as isize, last).min(last);
                if fs > fe {
                    Ok(Some(None))
                } else {
                    Ok(Some(Some((fs as usize, (fe as usize) + 1))))
                }
            }
            Self::Groups {
                m,
                ng,
                cur_pc,
                start_pc,
                end_pc,
                start,
                end,
                pending_frame,
                pending_rem,
            } => {
                if *pending_rem > 0 {
                    *pending_rem -= 1;
                    return Ok(Some(*pending_frame));
                }
                let Some((gid, ps, pe, _)) = cur_pc.next_group(env)? else {
                    return Ok(None);
                };
                let ng_i = *ng as isize;
                let sg = start.eval(gid as isize, ng_i - 1);
                let eg = end.eval(gid as isize, ng_i - 1);
                let frame = if *m == 0 || sg >= ng_i || eg < 0 || sg > eg {
                    None
                } else {
                    let sg_clamped = sg.max(0) as usize;
                    let eg_clamped = eg.min(ng_i - 1) as usize;
                    let lo = start_pc
                        .advance_to(sg_clamped, env)?
                        .map_or(*m, |(gps, _)| gps);
                    let hi = end_pc
                        .advance_to(eg_clamped, env)?
                        .map_or(0, |(_, gpe)| gpe);
                    (lo < hi).then_some((lo, hi))
                };
                *pending_frame = frame;
                *pending_rem = pe - ps - 1;
                Ok(Some(frame))
            }
            Self::Range {
                m,
                is_desc,
                cur_pc,
                lo_cur,
                hi_cur,
                start,
                end,
                pending_frame,
                pending_rem,
            } => {
                if *pending_rem > 0 {
                    *pending_rem -= 1;
                    return Ok(Some(*pending_frame));
                }
                let Some((_, ps, pe, okey)) = cur_pc.next_group(env)? else {
                    return Ok(None);
                };
                let cur_val = okey.first();
                let is_null = cur_val.is_none_or(|v| *v == Value::Null);
                let lo = match start {
                    RangeBound::UnboundedPreceding => 0,
                    RangeBound::CurrentRow => ps,
                    RangeBound::UnboundedFollowing => m.saturating_sub(1),
                    RangeBound::Preceding(off) => {
                        if is_null {
                            ps
                        } else {
                            lo_cur
                                .as_mut()
                                .expect("lo_cur initialized for RANGE offset")
                                .advance_while(
                                    cur_val.expect("non-null"),
                                    off,
                                    true,
                                    *is_desc,
                                    true,
                                    env,
                                )?
                        }
                    }
                    RangeBound::Following(off) => {
                        if is_null {
                            ps
                        } else {
                            lo_cur
                                .as_mut()
                                .expect("lo_cur initialized for RANGE offset")
                                .advance_while(
                                    cur_val.expect("non-null"),
                                    off,
                                    false,
                                    *is_desc,
                                    true,
                                    env,
                                )?
                        }
                    }
                };
                let hi = match end {
                    RangeBound::UnboundedPreceding => usize::from(*m > 0),
                    RangeBound::CurrentRow => pe,
                    RangeBound::UnboundedFollowing => *m,
                    RangeBound::Preceding(off) => {
                        if is_null {
                            pe
                        } else {
                            hi_cur
                                .as_mut()
                                .expect("hi_cur initialized for RANGE offset")
                                .advance_while(
                                    cur_val.expect("non-null"),
                                    off,
                                    true,
                                    *is_desc,
                                    false,
                                    env,
                                )?
                        }
                    }
                    RangeBound::Following(off) => {
                        if is_null {
                            pe
                        } else {
                            hi_cur
                                .as_mut()
                                .expect("hi_cur initialized for RANGE offset")
                                .advance_while(
                                    cur_val.expect("non-null"),
                                    off,
                                    false,
                                    *is_desc,
                                    false,
                                    env,
                                )?
                        }
                    }
                };
                let frame = (lo < hi).then_some((lo, hi));
                *pending_frame = frame;
                *pending_rem = pe - ps - 1;
                Ok(Some(frame))
            }
        }
    }
}

fn scan_non_null_range(
    part_file: &SpillSegment,
    base_width: usize,
    env: &Env<'_>,
) -> Result<(usize, usize)> {
    let mut reader = part_file.reader()?;
    let mut lo: Option<usize> = None;
    let mut hi = 0usize;
    let mut idx = 0usize;
    while let Some(rec) = reader.next_row()? {
        if idx.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if rec.get(base_width).is_some_and(|v| *v != Value::Null) {
            if lo.is_none() {
                lo = Some(idx);
            }
            hi = idx + 1;
        }
        idx += 1;
    }
    Ok((lo.unwrap_or(idx), if lo.is_some() { hi } else { idx }))
}

/// Sequential indexed row reader with single-row caching for monotonic $O(1)$-RAM random reads
/// (`FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`).
struct MonotonicRowReader {
    reader: SpillReader,
    next_idx: usize,
    cached: Option<(usize, Box<[Value]>)>,
}

impl MonotonicRowReader {
    fn new(part_file: &SpillSegment) -> Result<Self> {
        Ok(Self {
            reader: part_file.reader()?,
            next_idx: 0,
            cached: None,
        })
    }

    fn get(&mut self, target: usize, env: &Env<'_>) -> Result<Option<&[Value]>> {
        if let Some((idx, _)) = &self.cached
            && *idx == target
        {
            return Ok(self.cached.as_ref().map(|(_, r)| r.as_ref()));
        }
        while self.next_idx <= target {
            if self.next_idx.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let Some(rec) = self.reader.next_row()? else {
                self.cached = None;
                return Ok(None);
            };
            let idx = self.next_idx;
            self.next_idx += 1;
            if idx == target {
                self.cached = Some((idx, rec.into_boxed_slice()));
                return Ok(self.cached.as_ref().map(|(_, r)| r.as_ref()));
            }
        }
        Ok(None)
    }
}

/// Evaluates `FIRST_VALUE`, `LAST_VALUE`, or constant-index `NTH_VALUE` over any monotonic
/// constant-offset `ROWS`/`GROUPS`/`RANGE` frame in $O(1)$ RAM. Returns `Ok(true)` if handled.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_eval_spilled_value_nav_general(
    call: &WindowCall,
    frame: &WindowFrame,
    part_file: &SpillSegment,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<bool> {
    let is_desc = call
        .over
        .order_by
        .first()
        .is_some_and(|o| o.order.is_desc());
    let nth_offset: Option<Option<usize>> = if call.func == WindowFunc::NthValue {
        let Some(const_n) =
            const_signed_int_offset(&call.args[1], env, "NTH_VALUE argument must be an integer")?
        else {
            return Ok(false);
        };
        match const_n {
            None => Some(None),
            Some(n) if n <= 0 => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "argument of NTH_VALUE must be greater than zero".to_owned(),
                });
            }
            Some(n) => Some(Some((n as usize) - 1)),
        }
    } else {
        None
    };

    let Some(mut bounds) =
        FrameBoundsStream::try_new(frame, part_file, base_width, has_order, is_desc, env)?
    else {
        return Ok(false);
    };
    let mut rows = MonotonicRowReader::new(part_file)?;
    let mut cached_eval: Option<(usize, Value)> = None;
    let mut row_i = 0usize;
    while let Some(frame_opt) = bounds.next_frame(env)? {
        if row_i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let target = match (call.func, frame_opt) {
            (_, None) => None,
            (WindowFunc::FirstValue, Some((lo, _))) => Some(lo),
            (WindowFunc::LastValue, Some((_, hi))) => Some(hi - 1),
            (WindowFunc::NthValue, Some((lo, hi))) => match nth_offset.flatten() {
                Some(off) if lo.saturating_add(off) < hi => Some(lo + off),
                _ => None,
            },
            _ => unreachable!(),
        };
        let val = match target {
            None => Value::Null,
            Some(idx) => {
                if !call.args[0].is_volatile()
                    && let Some((c_idx, c_val)) = &cached_eval
                    && *c_idx == idx
                {
                    c_val.clone()
                } else if let Some(rec) = rows.get(idx, env)? {
                    let v = expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?;
                    if !call.args[0].is_volatile() {
                        cached_eval = Some((idx, v.clone()));
                    }
                    v
                } else {
                    Value::Null
                }
            }
        };
        out.append_row(&[val])?;
        row_i += 1;
    }
    Ok(true)
}

/// Evaluates any windowed aggregate over any monotonic constant-offset `ROWS`/`GROUPS`/`RANGE`
/// frame using two-cursor `SpillReader` streaming. Returns `Ok(true)` if handled.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_eval_spilled_agg_general(
    call: &WindowCall,
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    frame: &WindowFrame,
    part_file: &SpillSegment,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<bool> {
    let is_desc = call
        .over
        .order_by
        .first()
        .is_some_and(|o| o.order.is_desc());
    let Some(mut bounds) =
        FrameBoundsStream::try_new(frame, part_file, base_width, has_order, is_desc, env)?
    else {
        return Ok(false);
    };
    let is_volatile = call.args.iter().any(rizzdb_sql::TypedExpr::is_volatile)
        || call
            .filter
            .as_ref()
            .is_some_and(rizzdb_sql::TypedExpr::is_volatile);

    if !is_volatile && let Some(mut inv) = InvertibleAgg::try_new(agg_func, is_star, input_ty) {
        let mut head = part_file.reader()?;
        let mut tail = part_file.reader()?;
        let mut head_idx = 0usize;
        let mut tail_idx = 0usize;
        let mut row_i = 0usize;
        while let Some(frame_opt) = bounds.next_frame(env)? {
            if row_i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let res = match frame_opt {
                None => inv.empty_value(),
                Some((lo, hi)) => {
                    if lo >= head_idx {
                        inv.reset();
                        while head_idx < lo {
                            if head_idx.is_multiple_of(256) {
                                env.rc.check_cancel()?;
                            }
                            let _ = head.next_row()?;
                            head_idx += 1;
                        }
                        while tail_idx < lo {
                            if tail_idx.is_multiple_of(256) {
                                env.rc.check_cancel()?;
                            }
                            let _ = tail.next_row()?;
                            tail_idx += 1;
                        }
                    } else {
                        while tail_idx < lo {
                            if tail_idx.is_multiple_of(256) {
                                env.rc.check_cancel()?;
                            }
                            if let Some(rec) = tail.next_row()? {
                                let v = eval_agg_arg(call, &rec[..base_width], env)?;
                                inv.retract(v.as_ref());
                            }
                            tail_idx += 1;
                        }
                    }
                    while head_idx < hi {
                        if head_idx.is_multiple_of(256) {
                            env.rc.check_cancel()?;
                        }
                        if let Some(rec) = head.next_row()? {
                            let v = eval_agg_arg(call, &rec[..base_width], env)?;
                            inv.push(v.as_ref());
                        }
                        head_idx += 1;
                    }
                    inv.finish()?
                }
            };
            out.append_row(&[res])?;
            row_i += 1;
        }
        return Ok(true);
    }

    if matches!(agg_func, AggFunc::Min | AggFunc::Max) {
        let mut dq = MonotonicDeque::new(agg_func == AggFunc::Max, env.rc);
        let mut head = part_file.reader()?;
        let mut head_idx = 0usize;
        let mut row_i = 0usize;
        while let Some(frame_opt) = bounds.next_frame(env)? {
            if row_i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let res = match frame_opt {
                None => Value::Null,
                Some((lo, hi)) => {
                    while head_idx < hi {
                        if head_idx.is_multiple_of(256) {
                            env.rc.check_cancel()?;
                        }
                        let Some(rec) = head.next_row()? else {
                            break;
                        };
                        if head_idx < lo {
                            head_idx += 1;
                            continue;
                        }
                        let v = eval_agg_arg(call, &rec[..base_width], env)?;
                        dq.push(head_idx, v.as_ref())?;
                        head_idx += 1;
                    }
                    dq.evict_before(lo);
                    dq.current()
                }
            };
            out.append_row(&[res])?;
            row_i += 1;
        }
        return Ok(true);
    }

    // General non-invertible aggregate over any monotonic frame via a `Reservation`-bounded ring.
    let mut head = part_file.reader()?;
    let mut head_idx = 0usize;
    let mut ring: VecDeque<(usize, Option<Value>)> = VecDeque::new();
    let mut held = Reservation::new(env.rc);
    let mut row_i = 0usize;
    while let Some(frame_opt) = bounds.next_frame(env)? {
        if row_i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let res = match frame_opt {
            None => {
                let mut empty_mem = Reservation::new(env.rc);
                AggState::new_with_seed(agg_func, env.rc.hash_seed())
                    .with_input(input_ty)
                    .finish(&mut empty_mem)?
            }
            Some((lo, hi)) => {
                while head_idx < hi {
                    if head_idx.is_multiple_of(256) {
                        env.rc.check_cancel()?;
                    }
                    let Some(rec) = head.next_row()? else {
                        break;
                    };
                    if head_idx < lo {
                        head_idx += 1;
                        continue;
                    }
                    let val = eval_agg_arg(call, &rec[..base_width], env)?;
                    let b = val
                        .as_ref()
                        .map_or(0, rizzdb_core::query_memory::value_bytes)
                        .saturating_add(24);
                    held.grow(b)?;
                    ring.push_back((head_idx, val));
                    head_idx += 1;
                }
                while ring.front().is_some_and(|(idx, _)| *idx < lo) {
                    if let Some((_, old)) = ring.pop_front() {
                        let b = old
                            .as_ref()
                            .map_or(0, rizzdb_core::query_memory::value_bytes)
                            .saturating_add(24);
                        held.shrink(b);
                    }
                }
                fold_ring_agg(agg_func, input_ty, is_star, &ring, env)?
            }
        };
        out.append_row(&[res])?;
        row_i += 1;
    }
    Ok(true)
}

pub(super) fn fold_ring_agg(
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    ring: &VecDeque<(usize, Option<Value>)>,
    env: &Env<'_>,
) -> Result<Value> {
    let mut agg_mem = Reservation::new(env.rc);
    let mut state = AggState::new_with_seed(agg_func, env.rc.hash_seed()).with_input(input_ty);
    for (k, (_, v)) in ring.iter().enumerate() {
        if k.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if let Some(val) = v {
            if is_star {
                state.push_star();
            } else {
                state.push(val.clone(), &mut agg_mem)?;
            }
        }
    }
    let freed = state.prepare_finish();
    agg_mem.shrink(freed);
    state.finish(&mut agg_mem)
}
