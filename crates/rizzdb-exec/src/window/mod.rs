//! Modular, streaming, and spillable window function execution (`ROW_NUMBER`, `RANK`,
//! `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`,
//! `LAST_VALUE`, `NTH_VALUE`, and windowed aggregates `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` with
//! `ROWS`/`RANGE`/`GROUPS` frames and `FILTER (WHERE ...)`).
//!
//! Follows PostgreSQL's `nodeWindowAgg.c` pipeline model: each distinct `(PARTITION BY, ORDER BY)`
//! specification is a streaming [`WindowSpecStream`] stage backed by external [`crate::spill::RunSorter`]
//! and a spillable per-partition spool.

mod eval;
pub(crate) mod frame;
mod sliding;
mod spilled;
pub(crate) mod spilled_frames;
mod spool;

use rizzdb_core::{DataType, Result, ResultBatch, TableId};
use rizzdb_sql::{
    BoundOrderTarget, BoundSelect, BoundWindowSpec, ColumnBinding, ScopeId, SlotId, TypedExpr,
    WindowFrameBound, WindowFunc, contains_window,
};

use crate::expr::Env;
use crate::post_proj::{build_order_sort, plan_base_and_outputs};
use crate::select::{self, SelectPlan, Source, covered};
use crate::storage::Storage;

use self::spool::WindowSpecStream;

/// One deduplicated window function call extracted from a `SELECT` target list or `ORDER BY`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowCall {
    pub(crate) func: WindowFunc,
    pub(crate) args: Vec<TypedExpr>,
    pub(crate) filter: Option<TypedExpr>,
    pub(crate) over: BoundWindowSpec,
    pub(crate) out_type: DataType,
}

/// Physical `Window` operator streaming partitions through one [`WindowSpecStream`] per unique
/// `(PARTITION BY, ORDER BY)` specification.
#[derive(Clone, Debug)]
pub(crate) struct Window {
    input: SelectPlan,
    base_types: Vec<DataType>,
    calls: Vec<WindowCall>,
    output_types: Vec<DataType>,
}

/// Returns `true` if `s` contains any window function in its `SELECT` list or `ORDER BY`.
pub(crate) fn has_windows(s: &BoundSelect) -> bool {
    s.projections.iter().any(|p| contains_window(&p.expr))
        || s.distinct_on.iter().any(|t| match t {
            BoundOrderTarget::Expr(e) => contains_window(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
        || s.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => contains_window(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}

/// Plans a `SELECT` containing one or more window functions (optionally on top of aggregation).
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    let (base_plan, base_types, mut outputs) = plan_base_and_outputs(s)?;

    let base_width = base_types.len();
    let scope_id = s.input_scope.scope_id;
    let mut calls: Vec<WindowCall> = Vec::new();
    for out in &mut outputs {
        extract_windows(out, base_width, scope_id, &mut calls);
    }
    if calls.is_empty() || !all_covered(s, &outputs, &calls) {
        return None;
    }

    let mut output_types = base_types.clone();
    output_types.extend(calls.iter().map(|c| c.out_type));
    let sort = build_order_sort(s, columns.len());

    select::finish(
        Source::Window(Box::new(Window {
            input: base_plan,
            base_types,
            calls,
            output_types,
        })),
        s,
        columns,
        None,
        outputs,
        sort,
        None,
    )
}

fn all_covered(s: &BoundSelect, outputs: &[TypedExpr], calls: &[WindowCall]) -> bool {
    let top_ok = outputs
        .iter()
        .chain(s.limit_expr.iter())
        .chain(s.offset_expr.iter())
        .all(covered);
    if !top_ok {
        return false;
    }
    calls.iter().all(call_covered)
}

fn call_covered(call: &WindowCall) -> bool {
    let exprs_ok = call
        .args
        .iter()
        .chain(call.filter.iter())
        .chain(call.over.partition_by.iter())
        .chain(call.over.order_by.iter().map(|o| &o.expr))
        .all(covered);
    if !exprs_ok {
        return false;
    }
    let Some(frame) = &call.over.frame else {
        return true;
    };
    [&frame.start, &frame.end].into_iter().all(|b| match b {
        WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => covered(e),
        _ => true,
    })
}

fn extract_windows(
    expr: &mut TypedExpr,
    base_width: usize,
    scope: ScopeId,
    calls: &mut Vec<WindowCall>,
) {
    if let TypedExpr::Window {
        func,
        args,
        filter,
        over,
        ty,
    } = expr
    {
        let out_type = ty.as_data_type().unwrap_or(DataType::Int64);
        let call = WindowCall {
            func: *func,
            args: args.clone(),
            filter: filter.as_deref().cloned(),
            over: (**over).clone(),
            out_type,
        };
        let volatile = call.args.iter().any(TypedExpr::is_volatile)
            || call.filter.as_ref().is_some_and(TypedExpr::is_volatile)
            || call.over.partition_by.iter().any(TypedExpr::is_volatile)
            || call.over.order_by.iter().any(|o| o.expr.is_volatile())
            || call
                .over
                .frame
                .as_ref()
                .is_some_and(|f| f.start.is_volatile() || f.end.is_volatile());
        let idx = if volatile {
            calls.push(call);
            calls.len() - 1
        } else {
            match calls.iter().position(|c| *c == call) {
                Some(p) => p,
                None => {
                    calls.push(call);
                    calls.len() - 1
                }
            }
        };
        *expr = TypedExpr::Column(ColumnBinding {
            scope,
            slot: SlotId(base_width + idx),
            depth: 0,
            data_type: out_type,
        });
        return;
    }
    expr.for_each_child_mut(|c| extract_windows(c, base_width, scope, calls));
}

impl Window {
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let names: Vec<String> = self
            .calls
            .iter()
            .map(|c| c.func.display_name().to_uppercase())
            .collect();
        out.push(format!("WindowAgg funcs=[{}]", names.join(", ")));
        self.input.explain_input(env, storage, None, out)
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.input.tables()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        if self.input.calls(names) {
            return true;
        }
        let bound_calls = |b: &rizzdb_sql::WindowFrameBound| match b {
            rizzdb_sql::WindowFrameBound::Preceding(e)
            | rizzdb_sql::WindowFrameBound::Following(e) => crate::select::calls_expr(e, names),
            rizzdb_sql::WindowFrameBound::UnboundedPreceding
            | rizzdb_sql::WindowFrameBound::CurrentRow
            | rizzdb_sql::WindowFrameBound::UnboundedFollowing => false,
        };
        self.calls.iter().any(|c| {
            c.args
                .iter()
                .chain(c.filter.iter())
                .chain(c.over.partition_by.iter())
                .chain(c.over.order_by.iter().map(|o| &o.expr))
                .any(|e| crate::select::calls_expr(e, names))
                || c.over
                    .frame
                    .as_ref()
                    .is_some_and(|f| bound_calls(&f.start) || bound_calls(&f.end))
        })
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.input.number_scans(next);
    }

    /// Executes the window operator as a pipeline of streaming, spillable [`WindowSpecStream`]
    /// stages (one per unique `(PARTITION BY, ORDER BY)` specification).
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let groups = group_by_spec(&self.calls);
        let mut stream: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> =
            self.input.run(env.clone(), storage)?;
        let mut cur_types = self.base_types.clone();
        let mut emitted_order: Vec<usize> = Vec::with_capacity(self.calls.len());

        for group in groups {
            let stage_base_width = cur_types.len();
            let stage_calls: Vec<WindowCall> =
                group.iter().map(|&idx| self.calls[idx].clone()).collect();
            for &idx in &group {
                cur_types.push(self.calls[idx].out_type);
                emitted_order.push(idx);
            }
            let stage = WindowSpecStream::open(
                stream,
                stage_base_width,
                stage_calls,
                cur_types.clone(),
                env.clone(),
                storage,
            )?;
            stream = Box::new(stage);
        }

        let needs_reorder = emitted_order
            .iter()
            .enumerate()
            .any(|(pos, &idx)| pos != idx);
        if !needs_reorder {
            return Ok(stream);
        }

        // Zero-copy column permutation restoring `[base_cols..., call_0, call_1, ...]`.
        let base_width = self.base_types.len();
        let mut perm = Vec::with_capacity(self.output_types.len());
        perm.extend(0..base_width);
        let mut call_pos = vec![0usize; self.calls.len()];
        for (stage_pos, &call_idx) in emitted_order.iter().enumerate() {
            call_pos[call_idx] = base_width + stage_pos;
        }
        perm.extend(call_pos);

        Ok(Box::new(stream.map(move |batch_res| {
            let batch = batch_res?;
            let cols = batch.into_columns();
            let reordered = perm.iter().map(|&i| cols[i].clone()).collect();
            Ok(ResultBatch::new(reordered))
        })))
    }
}

fn spec_is_volatile(over: &BoundWindowSpec) -> bool {
    over.partition_by.iter().any(TypedExpr::is_volatile)
        || over.order_by.iter().any(|o| o.expr.is_volatile())
}

fn group_by_spec(calls: &[WindowCall]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, call) in calls.iter().enumerate() {
        if spec_is_volatile(&call.over) {
            groups.push(vec![idx]);
            continue;
        }
        if let Some(g) = groups.iter_mut().find(|g| {
            let first = &calls[g[0]];
            !spec_is_volatile(&first.over)
                && first.over.partition_by == call.over.partition_by
                && first.over.order_by == call.over.order_by
        }) {
            g.push(idx);
        } else {
            groups.push(vec![idx]);
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use rizzdb_core::Value;
    use rizzdb_core::ast::{AggFunc, Order};
    use rizzdb_core::ctx::{Reservation, Resources};
    use rizzdb_sql::{BoundWindowOrder, ExprType, WindowFrame, WindowFrameUnits};
    use std::sync::Arc;

    struct SeedSpyResources {
        seed: (u64, u64),
        seed_calls: AtomicUsize,
    }

    impl Resources for SeedSpyResources {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, _bytes: usize) -> Result<()> {
            Ok(())
        }
        fn try_reserve(&self, _bytes: usize) -> Result<bool> {
            Ok(true)
        }
        fn release(&self, _bytes: usize) {}
        fn statement_micros(&self) -> i64 {
            0
        }
        fn hash_seed(&self) -> (u64, u64) {
            self.seed_calls.fetch_add(1, Ordering::Relaxed);
            self.seed
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
    }

    fn distinct_call(frame: WindowFrame, ordered: bool) -> WindowCall {
        let col_expr = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(0),
            depth: 0,
            data_type: DataType::Int64,
        });
        let order_by = if ordered {
            vec![BoundWindowOrder {
                expr: col_expr.clone(),
                order: Order::Asc,
            }]
        } else {
            Vec::new()
        };
        WindowCall {
            func: WindowFunc::Agg(AggFunc::CountDistinct),
            args: vec![col_expr],
            filter: None,
            over: BoundWindowSpec {
                partition_by: Vec::new(),
                order_by,
                frame: Some(frame),
            },
            out_type: DataType::Int64,
        }
    }

    #[test]
    fn window_distinct_agg_requests_statement_hash_seed() {
        let spy = SeedSpyResources {
            seed: (0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321),
            seed_calls: AtomicUsize::new(0),
        };
        let env = Env {
            params: crate::expr::EnvRef::Borrowed(&[]),
            rc: &spy,
            catalog_funcs: None,
            scans: crate::expr::EnvRef::Borrowed(&[]),
            cte_tables: None,
            init_plans: None,
        };
        let rows = vec![
            vec![Value::Int64(10)],
            vec![Value::Int64(10)],
            vec![Value::Int64(20)],
            vec![Value::Int64(30)],
        ];
        let o_keys = rows.clone();
        let int_lit = |n: i64| {
            Box::new(TypedExpr::Literal(
                Value::Int64(n),
                ExprType::Known(DataType::Int64),
            ))
        };

        let cases = [
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::UnboundedPreceding,
                    end: WindowFrameBound::UnboundedFollowing,
                },
                false,
                vec![Value::Int64(3); 4],
            ),
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::UnboundedPreceding,
                    end: WindowFrameBound::CurrentRow,
                },
                true,
                vec![
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::Int64(2),
                    Value::Int64(3),
                ],
            ),
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::Preceding(int_lit(1)),
                    end: WindowFrameBound::Following(int_lit(1)),
                },
                true,
                vec![
                    Value::Int64(1),
                    Value::Int64(2),
                    Value::Int64(3),
                    Value::Int64(2),
                ],
            ),
        ];
        for (frame, ordered, expected) in cases {
            let before = spy.seed_calls.load(Ordering::Relaxed);
            let call = distinct_call(frame, ordered);
            let mut held = Reservation::new(env.rc);
            let out = eval::eval_partition_in_mem(&call, &rows, &o_keys, &env, &mut held).unwrap();
            assert_eq!(out, expected);
            assert!(
                spy.seed_calls.load(Ordering::Relaxed) > before,
                "in-memory window DISTINCT aggregate must read env.rc.hash_seed()"
            );
        }

        // Also cover all spilled paths (`eval_spilled_agg_whole`, `eval_spilled_agg_running`,
        // `eval_spilled_sliding_rows_ring`, and `spilled_frames` empty/non-empty branches).
        let engine = rizzdb_txn::Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(42)),
            rizzdb_txn::EngineConfig::default(),
        )
        .unwrap();
        let txn = engine.begin_read_only();
        let mut part_file = txn.create_spill_file();
        for row in &rows {
            part_file
                .append_row(&[row[0].clone(), row[0].clone()])
                .unwrap();
        }
        let part = part_file.finish_segment().unwrap();
        let read_seg = |seg: &rizzdb_txn::SpillSegment| {
            let mut reader = seg.reader().unwrap();
            let mut got = Vec::new();
            while let Some(r) = reader.next_row().unwrap() {
                got.push(r[0].clone());
            }
            got
        };
        let spilled_cases = [
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::UnboundedPreceding,
                    end: WindowFrameBound::UnboundedFollowing,
                },
                false,
                vec![Value::Int64(3); 4],
            ),
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::UnboundedPreceding,
                    end: WindowFrameBound::CurrentRow,
                },
                true,
                vec![
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::Int64(2),
                    Value::Int64(3),
                ],
            ),
            (
                WindowFrame {
                    units: WindowFrameUnits::Rows,
                    start: WindowFrameBound::Preceding(int_lit(1)),
                    end: WindowFrameBound::Following(int_lit(1)),
                },
                true,
                vec![
                    Value::Int64(1),
                    Value::Int64(2),
                    Value::Int64(3),
                    Value::Int64(2),
                ],
            ),
        ];
        for (frame, ordered, expected) in spilled_cases {
            let before = spy.seed_calls.load(Ordering::Relaxed);
            let call = distinct_call(frame, ordered);
            let out_seg =
                spilled::eval_partition_spilled(&call, &part, 1, &env, &mut part_file).unwrap();
            assert_eq!(read_seg(&out_seg), expected);
            assert!(
                spy.seed_calls.load(Ordering::Relaxed) > before,
                "spilled window DISTINCT aggregate must read env.rc.hash_seed()"
            );
        }

        let spilled_frame = WindowFrame {
            units: WindowFrameUnits::Groups,
            start: WindowFrameBound::Preceding(int_lit(5)),
            end: WindowFrameBound::Preceding(int_lit(2)),
        };
        let call = distinct_call(spilled_frame, true);
        let before = spy.seed_calls.load(Ordering::Relaxed);
        let handled = spilled_frames::try_eval_spilled_agg_general(
            &call,
            AggFunc::CountDistinct,
            Some(DataType::Int64),
            false,
            &call.over.frame.clone().unwrap(),
            &part,
            1,
            true,
            &env,
            &mut part_file,
        )
        .unwrap();
        assert!(handled);
        let out_seg = part_file.finish_segment().unwrap();
        // 4 rows across 3 peer groups: 3 empty frames (rows 0, 1, 2) and 1 non-empty (row 3).
        assert_eq!(spy.seed_calls.load(Ordering::Relaxed) - before, 4);
        assert_eq!(
            read_seg(&out_seg),
            vec![
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(1),
            ]
        );
    }
}
