//! Joins built from the bound plan: a left-deep chain of hash joins over the `FROM` clause's
//! slots (`ADR-0068`), whose `ON` is equality keys plus a residual bound expression.
//!
//! Each right side is read once, hashed on its keys and charged to the query pool; the first
//! table streams batch by batch through every join, so memory is the build sides plus one
//! batch. Output columns are the namespace's slots (a `SEMI` / `ANTI` right side is not part of
//! it), then the statement's `WHERE` and items run over them.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};
use rizzdb_sql::{BindMode, BoundFrom, BoundSelect, ColumnBinding, SlotId, TypedExpr};

use super::parser::{SelectItem, SelectStmt, TableRef};
use super::vec_expr::{CompiledExpr, compile_typed_expr, eval_column, filter_batch};
use crate::kernels::FxHasher;
use crate::reader::Reader;
use crate::{CmpOp, JoinKind};

type KeyMap = HashMap<Vec<rizzdb_core::SqlSetKey>, Vec<usize>, BuildHasherDefault<FxHasher>>;

/// One join of the chain, with its right side read and hashed.
struct Step {
    kind: JoinKind,
    /// `(left position, right position)` of each equality key.
    keys: Vec<(usize, usize)>,
    /// The rest of `ON`, over `[left..., right...]`.
    residual: Option<CompiledExpr>,
    right: Vec<Column>,
    right_len: usize,
    /// Right rows by key (every row under the empty key when there is none).
    map: KeyMap,
}

/// A planned join of the statement's `FROM` clause.
pub(super) struct JoinTree {
    first: super::PlainPlan,
    steps: Vec<Step>,
    filter: Option<CompiledExpr>,
    items: Vec<CompiledExpr>,
    schema: Vec<(String, DataType)>,
    _guard: crate::budget::BudgetGuard,
}

fn table_scan(reader: &impl Reader, tr: &TableRef) -> Result<super::PlainPlan> {
    let stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Wildcard],
        from: Some(tr.clone()),
        joins: Vec::new(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    super::PlainPlan::prepare(reader, &stmt)
}

fn from_width(f: &BoundFrom) -> Option<usize> {
    match f {
        BoundFrom::Table { def, .. } => Some(def.live_columns().count()),
        _ => None,
    }
}

fn column(slot: usize, data_type: DataType) -> TypedExpr {
    TypedExpr::Column(ColumnBinding {
        scope: rizzdb_sql::ScopeId(0),
        slot: SlotId(slot),
        depth: 0,
        data_type,
    })
}

/// Splits `on` into equality keys between the two sides (same type) and the rest.
fn split_on(
    on: TypedExpr,
    left_len: usize,
    keys: &mut Vec<(usize, usize)>,
    rest: &mut Vec<TypedExpr>,
) {
    match on {
        TypedExpr::And(a, b) => {
            split_on(*a, left_len, keys, rest);
            split_on(*b, left_len, keys, rest);
        }
        TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs,
            rhs,
        } if matches!((&*lhs, &*rhs), (TypedExpr::Column(a), TypedExpr::Column(b))
            if a.depth == 0 && b.depth == 0 && a.data_type == b.data_type
                && ((a.slot.0 < left_len) != (b.slot.0 < left_len))) =>
        {
            let (TypedExpr::Column(a), TypedExpr::Column(b)) = (&*lhs, &*rhs) else {
                unreachable!("matched above");
            };
            let (l, r) = if a.slot.0 < left_len { (a, b) } else { (b, a) };
            keys.push((l.slot.0, r.slot.0 - left_len));
        }
        other => rest.push(other),
    }
}

fn and_all(mut parts: Vec<TypedExpr>) -> Option<TypedExpr> {
    let mut acc = parts.pop()?;
    while let Some(p) = parts.pop() {
        acc = TypedExpr::And(Box::new(p), Box::new(acc));
    }
    Some(acc)
}

impl JoinTree {
    /// Plans `select`'s `FROM` / `JOIN` clause, `WHERE` and plain items. `Ok(None)` when a
    /// side is not a table or an expression reads outside the joined row.
    pub(super) fn prepare(reader: &impl Reader, select: &SelectStmt) -> Result<Option<Self>> {
        let bound: BoundSelect = rizzdb_sql::bind_and_coerce_select(
            &super::ReaderCatalog(reader),
            select,
            BindMode::Strict,
            &mut [],
        )?;
        let (Some(from), Some(tr)) = (&bound.from, &select.from) else {
            return Ok(None);
        };
        let Some(mut width) = from_width(from) else {
            return Ok(None);
        };
        let first = table_scan(reader, tr)?;
        let mut guard = crate::budget::BudgetGuard::new();
        let mut steps = Vec::with_capacity(bound.joins.len());
        let mut types: Vec<DataType> = first.schema().iter().map(|(_, dt)| *dt).collect();
        // The namespace as each join sees it, for the `NATURAL` pairs.
        let mut ns = rizzdb_sql::BindScope::new(rizzdb_sql::ScopeId(0));
        ns.push_item(Some(tr.qualifier()), &first.schema())?;
        for (bj, jc) in bound.joins.iter().zip(&select.joins) {
            let Some(right_width) = from_width(&bj.right) else {
                return Ok(None);
            };
            let scan = table_scan(reader, &jc.table)?;
            let right_types: Vec<DataType> = scan.schema().iter().map(|(_, dt)| *dt).collect();
            let mut keys = Vec::new();
            let mut rest = Vec::new();
            let joined = ns.push_join(Some(jc.table.qualifier()), &scan.schema(), bj.natural)?;
            for &(l, r) in &joined.natural_pairs {
                let (lt, rt) = (types[l], right_types[r - width]);
                if lt == rt {
                    keys.push((l, r - width));
                } else {
                    rest.push(rizzdb_sql::TypeCoercer::coerce_expr(TypedExpr::Cmp {
                        op: CmpOp::Eq,
                        lhs: Box::new(column(l, lt)),
                        rhs: Box::new(column(r, rt)),
                    }));
                }
            }
            ns.close_join(bj.kind, &joined);
            if let Some(on) = &bj.on {
                split_on(on.clone(), width, &mut keys, &mut rest);
            }
            let residual = match and_all(rest) {
                Some(e) => match compile_typed_expr(&e) {
                    Some(c) => Some(c),
                    None => return Ok(None),
                },
                None => None,
            };
            let rs = {
                let mut batches = Vec::new();
                scan.stream(reader, |b| {
                    crate::budget::check_cancel()?;
                    batches.push(b);
                    Ok(())
                })?;
                crate::ResultSet::new(
                    right_types.iter().map(|dt| (String::new(), *dt)).collect(),
                    batches,
                )
            };
            guard.reserve(crate::budget::result_rows_bytes(&rs))?;
            let right_len = rs.row_count();
            let right = consolidate(&rs, &right_types);
            let mut map = KeyMap::default();
            'rows: for i in 0..right_len {
                let mut key = Vec::with_capacity(keys.len());
                for &(_, r) in &keys {
                    let v = right[r].get(i);
                    if v == Value::Null {
                        continue 'rows;
                    }
                    key.push(rizzdb_core::SqlSetKey(v));
                }
                map.entry(key).or_default().push(i);
            }
            if !matches!(bj.kind, JoinKind::Semi | JoinKind::Anti) {
                types.extend(&right_types);
                width += right_width;
            }
            steps.push(Step {
                kind: bj.kind,
                keys,
                residual,
                right,
                right_len,
                map,
            });
        }
        let filter = match &bound.filter {
            Some(f) => match compile_typed_expr(f) {
                Some(c) => Some(c),
                None => return Ok(None),
            },
            None => None,
        };
        let Some(items) = bound
            .projections
            .iter()
            .map(|p| compile_typed_expr(&p.expr))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let schema = bound
            .projections
            .iter()
            .zip(&items)
            .map(|(p, c)| (p.name.clone(), c.data_type()))
            .collect();
        Ok(Some(Self {
            first,
            steps,
            filter,
            items,
            schema,
            _guard: guard,
        }))
    }

    pub(super) fn schema(&self) -> Vec<(String, DataType)> {
        self.schema.clone()
    }

    /// Streams the joined, filtered and projected rows a batch at a time.
    pub(super) fn stream(
        self,
        reader: &impl Reader,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        let Self {
            first,
            steps,
            filter,
            items,
            ..
        } = self;
        first.stream(reader, |batch| {
            crate::budget::check_cancel()?;
            let mut batch = batch;
            for step in &steps {
                batch = probe(step, &batch)?;
                if batch.is_empty() {
                    return Ok(());
                }
            }
            let batch = match &filter {
                Some(f) => match filter_batch(batch, f)? {
                    Some(b) if !b.is_empty() => b,
                    _ => return Ok(()),
                },
                None => batch,
            };
            let cols = items
                .iter()
                .map(|e| eval_column(e, &batch))
                .collect::<Result<Vec<_>>>()?;
            sink(ResultBatch::new(cols))
        })
    }
}

fn consolidate(rs: &crate::ResultSet, types: &[DataType]) -> Vec<Column> {
    let mut cols: Vec<Column> = types
        .iter()
        .map(|dt| Column::with_capacity(*dt, rs.row_count()))
        .collect();
    for b in rs.batches() {
        for (c, src) in cols.iter_mut().zip(b.columns()) {
            for i in 0..b.len() {
                c.push_from(src, i);
            }
        }
    }
    cols
}

fn gather(col: &Column, rows: &[Option<usize>]) -> Column {
    let mut out = Column::with_capacity(col.data_type(), rows.len());
    for r in rows {
        match r {
            Some(i) => out.push_from(col, *i),
            None => out.push(&Value::Null),
        }
    }
    out
}

/// Joins one probe batch with `step`'s right side.
fn probe(step: &Step, left: &ResultBatch) -> Result<ResultBatch> {
    let n = left.len();
    let empty: Vec<usize> = Vec::new();
    let all: Vec<usize> = (0..step.right_len).collect();
    // Candidate pairs in probe order.
    let mut li: Vec<usize> = Vec::new();
    let mut ri: Vec<usize> = Vec::new();
    let mut charged = 0usize;
    for l in 0..n {
        let matches = if step.keys.is_empty() {
            &all
        } else {
            let mut key = Vec::with_capacity(step.keys.len());
            let mut null = false;
            for &(lp, _) in &step.keys {
                let v = left.columns()[lp].get(l);
                null |= v == Value::Null;
                key.push(rizzdb_core::SqlSetKey(v));
            }
            if null {
                &empty
            } else {
                step.map.get(&key).unwrap_or(&empty)
            }
        };
        for &r in matches {
            li.push(l);
            ri.push(r);
        }
        if li.len() - charged >= 4096 {
            crate::budget::charge_checked((li.len() - charged) * 16)?;
            crate::budget::check_cancel()?;
            charged = li.len();
        }
    }
    let mut keep = vec![true; li.len()];
    if let Some(res) = &step.residual
        && !li.is_empty()
    {
        let lrows: Vec<Option<usize>> = li.iter().map(|&l| Some(l)).collect();
        let rrows: Vec<Option<usize>> = ri.iter().map(|&r| Some(r)).collect();
        let mut cols: Vec<Column> = left.columns().iter().map(|c| gather(c, &lrows)).collect();
        cols.extend(step.right.iter().map(|c| gather(c, &rrows)));
        let cand = ResultBatch::new(cols);
        let mask = eval_column(res, &cand)?;
        for (i, k) in keep.iter_mut().enumerate() {
            *k = match mask.get(i) {
                Value::Bool(b) => b,
                Value::Null => false,
                other => {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "JOIN ON condition must be boolean, found {:?}",
                            super::expr_eval::value_data_type(&other)
                        ),
                    });
                }
            };
        }
    }
    let mut matched = vec![false; n];
    for (i, &l) in li.iter().enumerate() {
        if keep[i] {
            matched[l] = true;
        }
    }
    let (lrows, rrows): (Vec<Option<usize>>, Vec<Option<usize>>) = match step.kind {
        JoinKind::Semi => (
            (0..n).filter(|&l| matched[l]).map(Some).collect(),
            Vec::new(),
        ),
        JoinKind::Anti => (
            (0..n).filter(|&l| !matched[l]).map(Some).collect(),
            Vec::new(),
        ),
        JoinKind::Inner | JoinKind::Left => {
            let mut lo = Vec::new();
            let mut ro = Vec::new();
            let mut p = 0;
            for (l, &hit) in matched.iter().enumerate() {
                while p < li.len() && li[p] == l {
                    if keep[p] {
                        lo.push(Some(l));
                        ro.push(Some(ri[p]));
                    }
                    p += 1;
                }
                if step.kind == JoinKind::Left && !hit {
                    lo.push(Some(l));
                    ro.push(None);
                }
            }
            (lo, ro)
        }
    };
    let mut cols: Vec<Column> = left.columns().iter().map(|c| gather(c, &lrows)).collect();
    if matches!(step.kind, JoinKind::Inner | JoinKind::Left) {
        cols.extend(step.right.iter().map(|c| gather(c, &rrows)));
    }
    Ok(ResultBatch::new(cols))
}
